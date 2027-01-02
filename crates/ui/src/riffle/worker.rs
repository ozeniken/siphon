//! The RPC worker: one connection to a daemon at a time, and another one when it
//! ends.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;

use siphon_shared::build::version_with_commit;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::Client;
use siphon_shared::riffle::ClientEvent;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::Pairing;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::Snapshot;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::UpdateStep;
use siphon_shared::settings::Connection;

use crate::media::LaneConfig;
use crate::part;
use crate::part::Cut;
use crate::part::Saving;
use crate::riffle::DaemonStep;
use crate::riffle::Intent;
use crate::riffle::UiEvent;
use crate::riffle::Wake;
use crate::riffle::answers::Reply;
use crate::riffle::answers::error_line;
use crate::riffle::answers::refuse;

/// Which chat messages are mentions the worker has not told of yet. It has no
/// other view of the state.
#[derive(Default)]
struct Mentions {
    /// The channels' names, by id.
    names: HashMap<u64, crate::notify::Room>,
    /// When the last one in each channel was sent: a message comes again when
    /// how it is drawn changes.
    told: HashMap<u64, i64>,
}

impl Mentions {
    fn name(&mut self, channel: &ChannelView) {
        self.names.insert(
            channel.id,
            crate::notify::Room {
                login: channel.login.clone(),
                display_name: channel.display_name.clone(),
            },
        );
    }

    fn new_mention(&mut self, message: &ChatMessageView) -> Option<crate::notify::Room> {
        if !message.mention || self.told.get(&message.channel) >= Some(&message.sent_at_ms) {
            return None;
        }
        self.told.insert(message.channel, message.sent_at_ms);
        self.names.get(&message.channel).cloned()
    }
}

/// How many lane configurations may queue for the media task. One per lane
/// per (re)configuration; this is headroom, not a buffer.
const CONFIG_CAP: usize = 64;
/// How many decoded events the worker buffers before dropping the oldest.
const IN_FLIGHT_CAP: usize = 1024;

/// Why one connection ended.
enum End {
    /// The UI dropped its receiver; the thread is shutting down.
    UiGone,
    /// The backend went away; reconnect to the same connection.
    Lost(String),
    /// The person chose another daemon: it is this client's connection now.
    Switch(Target),
}

/// Where the worker connects.
///
/// Resolved once from the client document — the settings file is not polled:
/// a [`DaemonStep`] is the one thing that changes it while the window runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// This install's pipe, or its socket on Unix.
    Local(String),
    /// A daemon this client paired with: where it is, and the key it must
    /// present before a byte is trusted.
    Remote {
        endpoint: String,
        pin: siphon_shared::riffle::quic::Pin,
    },
}

impl Target {
    /// The connection a client document names as active.
    fn of(connection: &Connection, app_id: &str) -> Self {
        match connection {
            Connection::Local { .. } => Self::Local(siphon_shared::riffle::admin_endpoint(app_id)),
            Connection::Remote {
                endpoint,
                fingerprint,
                ..
            } => Self::Remote {
                endpoint: endpoint.clone(),
                pin: *fingerprint,
            },
        }
    }

    /// What to log: the pipe's name, or the daemon's address.
    fn describe(&self) -> &str {
        match self {
            Self::Local(endpoint) | Self::Remote { endpoint, .. } => endpoint,
        }
    }
}

/// How long the daemon may take to answer the confirmation.
///
/// The operator's approval happens in the daemon's terminal before the click,
/// so this covers one frame exchange on a connection that already exists, not a
/// handshake or a person at a keyboard.
const PAIR_CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);

/// The name this client is enrolled under in the daemon's `peers.json`.
const PAIRING_NAME: &str = "Siphon UI";

/// Runs forever, reconnecting with backoff. One connection at a time.
pub async fn run(
    intents: kanal::Receiver<Intent>,
    wake: Arc<Wake>,
    events: kanal::Sender<UiEvent>,
    notify: Option<kanal::Sender<crate::notify::NotifyEvent>>,
) {
    let settings = siphon_shared::settings::load(crate::service::APP_ID);
    let target = Target::of(settings.active(), crate::service::APP_ID);
    // The per-stream feed registry the media task routes through: created
    // once for the window's life (players register/unregister against it),
    // announced before the first connect so a watch start can use it.
    let feed_sinks: crate::media::FeedSinks = Arc::new(Mutex::new(FewMap::new()));
    if !send_event(&events, UiEvent::FeedSinks(Arc::clone(&feed_sinks))).await {
        return;
    }
    let worker = Worker {
        intents,
        wake,
        events,
        notify,
        feed_sinks,
        provisional: Rc::new(RefCell::new(None)),
    };
    worker.run(target).await;
}

/// Delivers an event that must not be lost, waiting for room. `false` means the
/// window is gone.
///
/// The window drains its queue once per frame, and one hidden in the tray may
/// not draw any, so only what nothing else repairs is worth the wait.
async fn send_event(events: &kanal::Sender<UiEvent>, event: UiEvent) -> bool {
    events.as_async().send(event).await.is_ok()
}

/// The RPC thread's side of the window's channels, for the window's life.
struct Worker {
    intents: kanal::Receiver<Intent>,
    wake: Arc<Wake>,
    events: kanal::Sender<UiEvent>,
    notify: Option<kanal::Sender<crate::notify::NotifyEvent>>,
    feed_sinks: crate::media::FeedSinks,
    /// The provisional connection, if the window is between the two steps of a
    /// pairing. It lives across intents because the handshake has to finish
    /// before the code exists, and the code comes back in a later one; and
    /// across connections, because the reason to pair can be that the current
    /// daemon is gone.
    provisional: Rc<RefCell<Option<Provisional>>>,
}

impl Worker {
    async fn run(&self, mut target: Target) {
        const MAX_BACKOFF: Duration = Duration::from_secs(2);

        let mut backoff = Duration::from_secs(1);
        loop {
            tracing::info!(target: "riffle", endpoint = target.describe(), "backend");
            let end = match self.while_offline(connect(&target)).await {
                Ok(Ok((client, snapshot))) => {
                    backoff = Duration::from_secs(1);
                    // This snapshot is the whole reconnect resync: old rows
                    // would keep rendering as if nothing happened without it.
                    let connected = UiEvent::Connected {
                        state: Box::new(snapshot),
                        daemon_version: client.server_version().to_owned(),
                    };
                    if !send_event(&self.events, connected).await {
                        return;
                    }
                    let client = Rc::new(client);
                    let end = Serving::start(self, &client).run().await;
                    // Tasks of this connection still hold it. Without this its
                    // lanes would go on feeding the players of the next one.
                    client.close();
                    end
                }
                Ok(Err(error)) => End::Lost(format!("backend: {error}")),
                Err(next) => End::Switch(next),
            };
            // Every end is published, a switch as well: what the window keeps in
            // step per connection (its chat rooms) is keyed on this change.
            let connecting = Update::Conn(ConnHealth::Connecting);
            if !send_event(&self.events, UiEvent::Update(Box::new(connecting))).await {
                return;
            }
            let failure = match end {
                End::UiGone => return,
                End::Switch(next) => {
                    target = next;
                    backoff = Duration::from_secs(1);
                    continue;
                }
                End::Lost(failure) => failure,
            };
            self.report(failure);
            if let Err(next) = self.while_offline(compio::time::sleep(backoff)).await {
                target = next;
                backoff = Duration::from_secs(1);
                continue;
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Shows one failure in the window's error line.
    fn report(&self, message: String) {
        let _ = self.events.try_send(error_line(message));
    }

    /// Runs `future` while there is no connection, answering what the window
    /// asks for meanwhile. `Err` is the daemon it asked to use instead.
    async fn while_offline<T>(&self, future: impl Future<Output = T>) -> Result<T, Target> {
        let mut future = std::pin::pin!(future);
        loop {
            let done = poll_fn(|context| {
                if let Poll::Ready(done) = future.as_mut().poll(context) {
                    return Poll::Ready(Some(done));
                }
                let asked = || !self.intents.is_empty();
                if !asked() {
                    self.wake.park(context);
                    if !asked() {
                        return Poll::Pending;
                    }
                }
                Poll::Ready(None)
            })
            .await;
            if let Some(done) = done {
                return Ok(done);
            }
            while let Ok(Some(intent)) = self.intents.try_recv() {
                match intent {
                    Intent::Rpc(request) => {
                        if let Some(event) = refuse(&request) {
                            let _ = self.events.try_send(event);
                        }
                    }
                    // A picture is asked for again once there is a connection, and
                    // saving a part ended with it.
                    Intent::Picture(_) | Intent::StopSaving => {}
                    Intent::SavePart(_) => {
                        let reason = Some("There is no connection to the daemon.".to_owned());
                        let saving = Saving::Failed(reason);
                        let _ = self.events.try_send(UiEvent::Saving(saving));
                    }
                    Intent::Daemon(step) => {
                        if let Some(next) = self.choose_daemon(step).await {
                            return Err(next);
                        }
                    }
                }
            }
        }
    }

    /// One step towards another daemon. Returns it once this client can use it.
    ///
    /// These are the worker's own business, with or without a connection: they
    /// are the way out when the current daemon is not coming back.
    async fn choose_daemon(&self, step: DaemonStep) -> Option<Target> {
        match step {
            DaemonStep::UseLocal => {
                crate::service::ensure_running();
                Some(Target::of(&Connection::default(), crate::service::APP_ID))
            }
            DaemonStep::PairBegin { endpoint, pin } => {
                // A second attempt replaces the first: the daemon has room
                // for one provisional connection at a time, and dropping it
                // here is what tears the old one down.
                let previous = self.provisional.borrow_mut().take();
                drop(previous);
                let slot = Rc::clone(&self.provisional);
                let events = self.events.clone();
                compio::runtime::spawn(async move {
                    let event = match begin_pairing(endpoint.clone(), pin).await {
                        Ok(hold) => {
                            let sas = *hold.pairing.sas();
                            // Stored before the event: the confirm that
                            // follows the code has to find it.
                            *slot.borrow_mut() = Some(hold);
                            UiEvent::PairCode { sas }
                        }
                        Err(error) => UiEvent::PairFailed(format!("{endpoint}: {error}")),
                    };
                    send_event(&events, event).await;
                })
                .detach();
                None
            }
            DaemonStep::PairConfirm { code } => {
                let taken = self.provisional.borrow_mut().take();
                let (event, next) = match confirm_pairing(taken, code).await {
                    Ok((endpoint, pin)) => (
                        UiEvent::Paired {
                            label: endpoint.clone(),
                            endpoint: endpoint.clone(),
                            fingerprint: pin,
                        },
                        Some(Target::Remote { endpoint, pin }),
                    ),
                    Err(error) => (UiEvent::PairFailed(error), None),
                };
                send_event(&self.events, event).await;
                next
            }
        }
    }
}

/// What the daemon sent that the worker has not handed on yet.
#[derive(Default)]
struct Inbox {
    queue: RefCell<VecDeque<ClientEvent>>,
    closed: Cell<bool>,
    /// Set whenever an event had to be dropped. The next event that does fit
    /// then asks for a snapshot, which supersedes everything that was lost.
    lost: Cell<bool>,
}

impl Inbox {
    /// Fills it until the connection ends. This owns the async receive: a select
    /// in the worker between it and the intents would drop a completed one.
    async fn fill(&self, events: kanal::AsyncReceiver<ClientEvent>, wake: &Wake) {
        while let Ok(event) = events.recv().await {
            if self.queue.borrow().len() >= IN_FLIGHT_CAP {
                // Bound the buffer even while the window is in the tray: the
                // oldest events go, and the snapshot repairs the state.
                self.queue.borrow_mut().pop_front();
                self.lost.set(true);
            }
            self.queue.borrow_mut().push_back(event);
            wake.wake();
        }
        self.closed.set(true);
        wake.wake();
    }

    fn next(&self) -> Option<ClientEvent> {
        self.queue.borrow_mut().pop_front()
    }

    fn is_empty(&self) -> bool {
        self.queue.borrow().is_empty()
    }
}

/// The worker on one connection.
struct Serving<'a> {
    worker: &'a Worker,
    client: &'a Rc<Client>,
    inbox: Rc<Inbox>,
    /// The lanes' configurations, for the media task.
    configs: kanal::Sender<LaneConfig>,
    mentions: Mentions,
    /// Set to give up the part that is being saved.
    stop_saving: Rc<Cell<bool>>,
}

impl<'a> Serving<'a> {
    /// Starts the tasks that read the connection.
    fn start(worker: &'a Worker, client: &'a Rc<Client>) -> Self {
        // Media rides the same connection as the control plane on both carriers: a
        // QUIC datagram channel, or class-1 frames on the pipe. The receiver is its
        // own task, so a media burst never holds up the control-plane events, and it
        // ends when the carrier closes.
        let source = client.datagrams().map_or_else(
            || client.frames().cloned().map(crate::media::Source::Frames),
            |datagrams| Some(crate::media::Source::Datagrams(datagrams)),
        );
        // Players register in `feed_sinks` as they start (see
        // `UiState::register_feed`), so the media task routes into whichever exist.
        // Without a media source there is nothing to feed.
        let (configs, config_rx) = kanal::bounded(CONFIG_CAP);
        if let Some(source) = source {
            let sinks = Arc::clone(&worker.feed_sinks);
            compio::runtime::spawn(crate::media::run(source, sinks, config_rx)).detach();
        }
        let inbox = Rc::new(Inbox::default());
        let filled = Rc::clone(&inbox);
        let events = client.events().clone();
        let wake = Arc::clone(&worker.wake);
        compio::runtime::spawn(async move { filled.fill(events, &wake).await }).detach();
        Self {
            worker,
            client,
            inbox,
            configs,
            mentions: Mentions::default(),
            stop_saving: Rc::default(),
        }
    }

    /// Goes on until the backend or the UI goes away.
    async fn run(mut self) -> End {
        let Worker {
            intents,
            wake,
            events,
            ..
        } = self.worker;
        loop {
            wait(wake, || {
                self.inbox.closed.get() || !self.inbox.is_empty() || !intents.is_empty()
            })
            .await;
            let disconnected = self.inbox.closed.get() && self.inbox.is_empty();

            while let Ok(Some(intent)) = intents.try_recv() {
                match intent {
                    Intent::Rpc(request) => self.ask(request),
                    Intent::Picture(id) => self.fetch_picture(id),
                    Intent::SavePart(cut) => self.save_part(cut),
                    Intent::StopSaving => self.stop_saving.set(true),
                    Intent::Daemon(step) => {
                        if let Some(next) = self.worker.choose_daemon(step).await {
                            return End::Switch(next);
                        }
                    }
                }
            }
            while let Some(event) = self.inbox.next() {
                self.forward(event);
            }

            if disconnected {
                return End::Lost("backend disconnected".to_owned());
            }
            if (intents.is_closed() && intents.is_empty()) || events.is_closed() {
                return End::UiGone;
            }
        }
    }

    /// Runs what waits for the daemon on a task of its own: the updates keep
    /// flowing meanwhile.
    fn spawn<F: Future<Output = ()> + 'static>(
        &self,
        task: impl FnOnce(Rc<Client>, kanal::Sender<UiEvent>) -> F,
    ) {
        let task = task(Rc::clone(self.client), self.worker.events.clone());
        compio::runtime::spawn(task).detach();
    }

    /// Sends a request, and tells the window what came of it when that matters.
    fn ask(&self, request: Request) {
        let tell = match Reply::to(&request) {
            Reply::Event(tell) => tell,
            Reply::Unread => {
                if let Err(error) = self.client.send(request) {
                    self.worker.report(error.to_string());
                }
                return;
            }
        };
        self.spawn(|client, events| async move {
            let Some(event) = tell(client.request(request).await) else {
                return;
            };
            let images: Vec<PictureId> = match &event {
                UiEvent::ChatEmotes { groups, .. } => groups
                    .iter()
                    .flat_map(|group| &group.emotes)
                    .map(|emote| emote.image)
                    .collect(),
                _ => Vec::new(),
            };
            send_event(&events, event).await;
            // Into this client's cache before anybody opens the picker. One after
            // another: a chat picture that is needed now goes in between.
            for image in images {
                crate::pictures::fetch(&client, image).await;
            }
        });
    }

    fn fetch_picture(&self, id: PictureId) {
        self.spawn(|client, events| async move {
            let picture = crate::pictures::fetch(&client, id).await;
            send_event(&events, UiEvent::Picture { id, picture }).await;
        });
    }

    /// Ends the part before: the daemon has one at a time for a connection.
    fn save_part(&mut self, cut: Cut) {
        self.stop_saving.set(true);
        self.stop_saving = Rc::default();
        let stop = Rc::clone(&self.stop_saving);
        self.spawn(|client, events| async move {
            let progress = |percent| {
                let _ = events.try_send(UiEvent::Saving(Saving::Percent(percent)));
            };
            let saving = match part::save(&client, &cut, &stop, progress).await {
                Ok(Some(path)) => Saving::Saved(path),
                Ok(None) => Saving::Failed(None),
                Err(reason) => Saving::Failed(Some(reason)),
            };
            send_event(&events, UiEvent::Saving(saving)).await;
        });
    }

    /// Hands one event of the daemon to everybody it concerns.
    fn forward(&mut self, event: ClientEvent) {
        // Before the window's queue, which a window hidden in the tray may stop
        // draining for as long as it stays hidden.
        self.notify(&event);
        let event = match event {
            ClientEvent::Snapshot(snapshot) => UiEvent::Snapshot(snapshot),
            ClientEvent::Update(update) => {
                self.configure_lane(&update);
                UiEvent::Update(update)
            }
        };
        match self.worker.events.try_send(event) {
            // Room again: replace whatever was dropped with one snapshot.
            Ok(true) => {
                if self.inbox.lost.replace(false) {
                    self.repair();
                }
            }
            Ok(false) => self.inbox.lost.set(true),
            // The UI is gone; `run` reports it.
            Err(_) => {}
        }
    }

    /// Feeds the thread that raises the OS toasts. Its queue drops the newest when
    /// full, because a toast is best-effort.
    fn notify(&mut self, event: &ClientEvent) {
        use crate::notify::NotifyEvent;

        let update = match event {
            ClientEvent::Snapshot(snapshot) => {
                for channel in &snapshot.channels {
                    self.mentions.name(channel);
                }
                if let (Some(tx), Some(offer)) = (&self.worker.notify, &snapshot.update) {
                    let _ = tx.try_send(NotifyEvent::Update(offer.clone()));
                }
                return;
            }
            ClientEvent::Update(update) => &**update,
        };
        let Some(tx) = &self.worker.notify else {
            return;
        };
        let toast = match update {
            Update::StreamEvent(stream) => NotifyEvent::Stream((**stream).clone()),
            // An impossible reaches the log panel as an entry; the toast is its
            // interruption.
            Update::Log(entry) if crate::notify::is_impossible(entry) => {
                NotifyEvent::Impossible(entry.clone())
            }
            Update::Update(Some(offer)) if offer.step == UpdateStep::Offered => {
                NotifyEvent::Update(offer.clone())
            }
            Update::ChatRow(row) => {
                let ChatRow::Message(message) = &**row else {
                    return;
                };
                let Some(room) = self.mentions.new_mention(message) else {
                    return;
                };
                NotifyEvent::Mention {
                    message: Box::new(message.clone()),
                    room,
                }
            }
            Update::ChannelUpsert(channel) => {
                self.mentions.name(channel);
                return;
            }
            _ => return,
        };
        let _ = tx.try_send(toast);
    }

    /// On QUIC a lane configuration goes to the media task as well as to the
    /// window: it can land after the lane's datagrams, and the reassembler holds
    /// those behind it. The key rides along: packets name only the lane number. The
    /// pipe's never get here, they arrive with its frames.
    fn configure_lane(&self, update: &Update) {
        if let Update::StreamConfig {
            key,
            lane,
            config,
            seamless,
        } = update
        {
            let _ = self.configs.try_send(LaneConfig {
                lane: *lane,
                key: key.clone(),
                config: config.clone(),
                seamless: *seamless,
            });
        }
    }

    /// Asks for the whole state after events were dropped.
    fn repair(&self) {
        let inbox = Rc::clone(&self.inbox);
        let wake = Arc::clone(&self.worker.wake);
        self.spawn(|client, events| async move {
            match client.request(Request::GetSnapshot).await {
                Ok(Response::Snapshot(snapshot)) => {
                    send_event(&events, UiEvent::Snapshot(snapshot)).await;
                }
                Ok(_) => return,
                Err(error) => {
                    // Still unrepaired: the next event that fits asks again.
                    inbox.lost.set(true);
                    let _ = events.try_send(error_line(error.to_string()));
                }
            }
            wake.wake();
        });
    }
}

/// Opens one connection: the pipe, or a pinned QUIC session with this client's
/// key.
async fn connect(target: &Target) -> Result<(Client, Snapshot), String> {
    match target {
        Target::Local(endpoint) => Client::connect(endpoint, &version_with_commit())
            .await
            .map_err(|error| error.to_string()),
        Target::Remote { endpoint, pin } => {
            // Only a remote connection needs this client's key, so a window on
            // the pipe never generates a certificate nobody asked for.
            let identity = crate::service::identity().map_err(|error| error.to_string())?;
            Client::connect_quic(endpoint, pin, &identity, &version_with_commit())
                .await
                .map_err(|error| error.to_string())
        }
    }
}

/// A provisional connection between the handshake and the typed code.
struct Provisional {
    pairing: Pairing,
    endpoint: String,
    /// The daemon's key as the handshake presented it: what `ui.json` keeps,
    /// rather than the text a person typed.
    pin: siphon_shared::riffle::quic::Pin,
}

/// Completes a provisional handshake with a daemon whose window is open.
///
/// Nothing is sent yet, so the daemon is holding a connection that has said
/// nothing until the code comes back.
async fn begin_pairing(
    endpoint: String,
    pin: siphon_shared::riffle::quic::Pin,
) -> Result<Provisional, String> {
    let identity = crate::service::identity().map_err(|error| error.to_string())?;
    let pairing = Pairing::begin(&endpoint, &pin, &identity)
        .await
        .map_err(|error| error.to_string())?;
    let pin = *pairing.pin();
    Ok(Provisional {
        pairing,
        endpoint,
        pin,
    })
}

/// Sends the typed code back, and returns the daemon that accepted it.
///
/// Awaited by the worker rather than on a task of its own: the answer is the
/// worker's next connection. The timeout is what keeps a daemon that never
/// answers from parking it for good.
async fn confirm_pairing(
    provisional: Option<Provisional>,
    code: siphon_shared::riffle::quic::Sas,
) -> Result<(String, siphon_shared::riffle::quic::Pin), String> {
    let Provisional {
        pairing,
        endpoint,
        pin,
    } = provisional.ok_or("no pairing is in progress")?;
    // Nothing is sent on a code that does not match: the provisional connection
    // is dropped instead, and the daemon never hears a confirmation for this
    // attempt.
    if code != *pairing.sas() {
        return Err("that is not the code this handshake derived".to_owned());
    }
    match compio::time::timeout(PAIR_CONFIRM_TIMEOUT, pairing.confirm(PAIRING_NAME)).await {
        Ok(Ok(_)) => Ok((endpoint, pin)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the daemon did not answer the confirmation".to_owned()),
    }
}

async fn wait(wake: &Wake, ready: impl Fn() -> bool) {
    poll_fn(|context| {
        if ready() {
            return Poll::Ready(());
        }
        wake.park(context);
        if ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::SendAs;
    use siphon_shared::settings::ClientSettings;

    use super::*;
    use crate::riffle::EVENT_QUEUE_CAP;
    use crate::riffle::IntentSender;
    use crate::riffle::intent_channel;

    /// The worker connects where the document says. A local document is this
    /// machine's pipe; a remembered daemon is its address and the key it must
    /// present, not the pipe.
    #[test]
    fn the_worker_follows_the_active_connection() {
        let app_id = crate::service::APP_ID;
        let local = ClientSettings::default();
        assert_eq!(
            Target::of(local.active(), app_id),
            Target::Local(siphon_shared::riffle::admin_endpoint(app_id))
        );

        let mut document = ClientSettings::default();
        let pin = siphon_shared::riffle::quic::Pin::parse(&"ab".repeat(32)).expect("pin");
        document.remember_remote("home.example.net:7418", &pin, "media box");
        assert_eq!(
            Target::of(document.active(), app_id),
            Target::Remote {
                endpoint: "home.example.net:7418".to_owned(),
                pin,
            }
        );

        // And back: the local connection is still a row, and choosing it again
        // is what a window that never paired starts with.
        document.active_connection = *Connection::default().id();
        assert_eq!(
            Target::of(document.active(), app_id),
            Target::Local(siphon_shared::riffle::admin_endpoint(app_id))
        );
    }

    /// A worker with no window behind it, and both ends of its queues.
    fn worker() -> (Worker, IntentSender, kanal::Receiver<UiEvent>) {
        let (sender, intents, wake) = intent_channel();
        let (events, event_rx) = kanal::bounded(EVENT_QUEUE_CAP);
        let worker = Worker {
            intents,
            wake,
            events,
            notify: None,
            feed_sinks: Arc::default(),
            provisional: Rc::default(),
        };
        (worker, sender, event_rx)
    }

    /// With no connection, a pairing step is answered and a message is refused,
    /// not kept for whichever daemon comes next.
    #[test]
    fn nothing_waits_for_a_connection_that_is_gone() {
        let (worker, intents, events) = worker();
        intents.send(Request::ChatSend {
            channel: 7,
            nonce: 5,
            text: "hello".to_owned(),
            how: SendAs::Chat { reply_to: None },
        });
        intents.pair_confirm(siphon_shared::riffle::quic::Sas::parse("7K4Q-2M").expect("code"));
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let offline = worker.while_offline(compio::time::sleep(Duration::from_millis(50)));
                assert!(offline.await.is_ok(), "still the same daemon");
            });
        assert!(worker.intents.is_empty());
        assert!(matches!(
            events.try_recv(),
            Ok(Some(UiEvent::ChatUnsent {
                channel: 7,
                nonce: 5,
                ..
            }))
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(Some(UiEvent::PairFailed(_)))
        ));
    }
}
