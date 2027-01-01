//! The channels that are followed: adding and removing them, and their settings.

use std::rc::Rc;

use siphon_shared::few::Few as _;
use siphon_shared::riffle::ChannelRules;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::Presence;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::StreamEvent;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::Update;

use super::App;
use super::jobs::JobDone;
use crate::gql;
use crate::gql::ChannelDetail;
use crate::query::GqlError;
use crate::time::now_ms;

impl App {
    /// The row of a followed channel, also before Twitch has described it.
    pub(crate) fn channel_view(&self, channel: &siphon_shared::riffle::Channel) -> ChannelView {
        if let Some(detail) = self.channels_state.by_id.get(&channel.id) {
            return detail.view(Some(channel));
        }
        ChannelView {
            id: channel.id,
            followed: true,
            login: channel.login.clone(),
            display_name: channel
                .display_name
                .clone()
                .unwrap_or_else(|| channel.login.clone()),
            chat_color: gql::fallback_color(channel.id),
            avatar: None,
            live: false,
            title: None,
            game: None,
            viewers: None,
            collaboration_viewers: None,
            stream_start_ms: None,
            last_live_ms: None,
            stream_id: None,
            error: None,
            missing: channel.presence == Presence::Missing,
            record: channel.record,
            points: None,
        }
    }

    /// Publishes one transition, with the row as it stands.
    ///
    /// A notification is an edge, and `ChannelUpsert` is coalesced per channel,
    /// so the event carries the whole view rather than relying on the update
    /// that accompanies it. The client applies its own switches and word filter.
    pub(crate) fn publish_event(
        &self,
        kind: StreamEventKind,
        previous: Option<String>,
        view: ChannelView,
    ) {
        // Nobody asked to hear about a channel that is only open.
        if !view.followed {
            return;
        }
        self.bus.publish(Update::StreamEvent(Box::new(StreamEvent {
            kind,
            at_ms: now_ms(),
            previous,
            view: Box::new(view),
        })));
    }

    /// Validates an add request and queues the single resolve. Duplicates,
    /// in-flight resolves and empty input are ignored without touching disk.
    pub fn request_add_login(&mut self, login: &str) {
        let login = login.trim().to_lowercase();
        if login.chars().count() > 25 {
            self.set_error("a Twitch login is at most 25 characters");
            return;
        }
        if login.is_empty()
            || self
                .config
                .channels
                .iter()
                .any(|channel| channel.login.eq_ignore_ascii_case(&login))
            || self
                .channels_state
                .pending
                .iter()
                .any(|pending| pending.eq_ignore_ascii_case(&login))
        {
            return;
        }
        self.channels_state.pending.push(login.clone());
        self.clear_error();
        self.publish_pending();
        let client = Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channel(&client, client_id.as_deref(), &login).await;
            JobDone::AddResolved(login, Box::new(result))
        });
    }

    /// Follows a channel by its id, under whatever login it has now.
    pub(super) fn request_add_channel(&mut self, id: u64) {
        self.clear_error();
        if let Some(open) = self.channels_state.by_id.get(&id).cloned() {
            self.follow(open);
            return;
        }
        if let Some(removed) = self.channels_state.removed.remove(&id) {
            // Its broadcast was announced before.
            self.channels_state.by_id.insert(id, removed.clone());
            self.follow(removed);
            // Nothing was heard of it in between.
            self.start_baseline_refresh();
            return;
        }
        let client = Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channels(&client, client_id.as_deref(), &[id]).await;
            JobDone::ChannelFound(id, result)
        });
    }

    pub(super) fn complete_add_channel(
        &mut self,
        id: u64,
        result: Result<gql::FetchedChannels, GqlError>,
    ) {
        match result {
            Ok(fetched) => {
                self.report_impossibles(fetched.impossibles);
                match fetched.users.into_iter().find(|user| user.id == id) {
                    Some(user) => self.follow(user),
                    None => self.set_error(format!("Twitch no longer returns channel {id}")),
                }
            }
            Err(error) => {
                tracing::info!(target: "config", "channel resolution failed: {error}");
                self.set_error(format!("failed to add channel {id} again: {error}"));
            }
        }
    }

    pub(crate) fn complete_add_login(
        &mut self,
        login: &str,
        result: Result<gql::FetchedChannel, GqlError>,
    ) {
        if !self
            .channels_state
            .pending
            .iter()
            .any(|pending| pending.eq_ignore_ascii_case(login))
        {
            return;
        }
        self.channels_state
            .pending
            .retain(|pending| !pending.eq_ignore_ascii_case(login));
        self.publish_pending();
        match result {
            Ok(fetched) => {
                let gql::FetchedChannel { user, impossibles } = fetched;
                self.report_impossibles(impossibles);
                if let Some(user) = user {
                    tracing::info!(
                        target: "config",
                        "resolved {} to id {} ({})",
                        login,
                        user.id,
                        user.display_name
                    );
                    self.follow(user);
                } else {
                    tracing::info!(
                        target: "config",
                        "gql returned no channel named {login}, is it a typo?"
                    );
                    self.set_error(format!("channel {login} not found"));
                }
            }
            Err(error) => {
                tracing::info!(target: "config", "channel resolution failed: {error}");
                self.set_error(format!("failed to resolve {login}: {error}"));
            }
        }
    }

    /// Adds a channel to the followed ones, unless it is there.
    fn follow(&mut self, user: ChannelDetail) {
        if self
            .config
            .channels
            .iter()
            .any(|existing| existing.id == user.id)
        {
            return;
        }
        let id = user.id;
        self.bus.log(
            LogLevel::Info,
            LogSource::Channel,
            format!("added {} ({})", user.login, id),
        );
        self.config.channels.push(siphon_shared::riffle::Channel {
            rules: ChannelRules::default(),
            login: user.login.clone(),
            id,
            display_name: Some(user.display_name.clone()),
            record: false,
            presence: Presence::Found,
        });
        self.publish_config();
        self.track_channel(user);
        self.queue_save();
        self.ensure_subs(id);
        self.sync_channels();
        if self.hermes_state.socket.welcomed() {
            self.subscribe_channel(id);
        }
    }

    pub(super) fn apply_remove_channel(&mut self, channel: u64) -> Result<Response, RpcError> {
        let Some(index) = self
            .config
            .channels
            .iter()
            .position(|candidate| candidate.id == channel)
        else {
            return Err(RpcError::NotFound);
        };
        let removed = self.config.channels.remove(index);
        self.registry.set_record(removed.id, false);
        self.visits.forget(channel);
        self.sync_channels();
        self.bus.log(
            LogLevel::Info,
            LogSource::Channel,
            format!("removed {} ({})", removed.login, removed.id),
        );
        self.channels_state.unseen.drop_item(&channel);
        if let Some(row) = self.channels_state.by_id.get(&channel) {
            self.channels_state.removed.insert(channel, row.clone());
        }
        let removed = self.drop_channel(channel);
        self.hermes_state.pending_unsubscribes.extend(removed);
        self.publish_config();
        self.bus.publish(Update::ChannelRemove(channel));
        self.queue_save();
        Ok(Response::Ack)
    }

    /// The user keeps a channel Twitch no longer returns.
    pub(super) fn apply_keep_channel(&mut self, channel: u64) -> Result<Response, RpcError> {
        if self.set_presence(channel, Presence::Kept) {
            Ok(Response::Ack)
        } else {
            Err(RpcError::NotFound)
        }
    }

    /// Stores whether Twitch knows a followed channel and publishes its row.
    /// `false` when the channel is not followed.
    pub(crate) fn set_presence(&mut self, id: u64, presence: Presence) -> bool {
        let Some(channel) = self.config.channels.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        if channel.presence != presence {
            channel.presence = presence;
            let channel = channel.clone();
            let view = self.channel_view(&channel);
            self.publish_config();
            self.bus.publish(Update::ChannelUpsert(Box::new(view)));
            self.queue_save();
        }
        true
    }

    pub(super) fn apply_record_once(
        &self,
        asker: super::Asker,
        channel: u64,
        quality: Option<siphon_shared::riffle::QualityRef>,
    ) -> Result<(), RpcError> {
        if !self.config.channels.iter().any(|known| known.id == channel) {
            return Err(RpcError::NotFound);
        }
        if !self.registry.can_record(channel) {
            return Err(RpcError::Failed(
                "recording needs an output directory".to_owned(),
            ));
        }
        self.registry
            .record_once(asker, StreamKey::new(channel, quality));
        Ok(())
    }

    /// Mirrors the followed and the visited channels onto the registry's table.
    pub(crate) fn sync_channels(&self) {
        let mut channels = self.config.channels.clone();
        channels.extend(self.visited().map(|detail| siphon_shared::riffle::Channel {
            login: detail.login.clone(),
            id: detail.id,
            display_name: Some(detail.display_name.clone()),
            ..Default::default()
        }));
        self.registry.sync_channels(&channels);
    }

    pub(super) fn apply_set_record(
        &mut self,
        channel: u64,
        record: bool,
    ) -> Result<Response, RpcError> {
        let Some(entry) = self
            .config
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
        else {
            return Err(RpcError::NotFound);
        };
        entry.record = record;
        let flags = entry.clone();
        let login = flags.login.clone();
        self.publish_config();
        self.publish_channel_flags(&flags);
        self.queue_save();
        self.bus.log(
            LogLevel::Info,
            LogSource::Channel,
            format!(
                "recording {} for {login}",
                if record { "enabled" } else { "disabled" }
            ),
        );
        if record && !self.registry.can_record(channel) {
            // The preference is kept, and choosing a directory starts it.
            self.sync_channels();
            self.set_error("recording needs an output directory");
        } else {
            self.registry.set_record(channel, record);
        }
        Ok(Response::Ack)
    }

    pub(super) fn apply_channel_rules(
        &mut self,
        channel: u64,
        mut rules: ChannelRules,
    ) -> Result<Response, RpcError> {
        // An empty path is how a settings field clears itself.
        rules.folder = rules.folder.filter(|folder| !folder.trim().is_empty());
        let Some(entry) = self.config.channels.iter_mut().find(|c| c.id == channel) else {
            return Err(RpcError::NotFound);
        };
        entry.rules.clone_from(&rules);
        let could_record = self.registry.can_record(channel);
        self.registry.set_rules(channel, rules);
        self.rules_changed();
        if !could_record && self.registry.can_record(channel) {
            // It was set to record while there was nowhere to record to.
            self.monitor_live_channels();
        }
        Ok(Response::Ack)
    }

    pub(super) fn rules_changed(&mut self) {
        self.publish_config();
        self.queue_save();
    }

    /// Re-sends one channel row after a switch moved, so a controlled toggle
    /// in the UI follows the backend rather than snapping back.
    fn publish_channel_flags(&self, flags: &siphon_shared::riffle::Channel) {
        if let Some(detail) = self.channels_state.by_id.get(&flags.id) {
            self.bus
                .publish(Update::ChannelUpsert(Box::new(detail.view(Some(flags)))));
        }
    }
}

#[cfg(all(test, unix, not(miri)))]
mod tests {
    use siphon_shared::riffle::Request;

    use super::super::requests::Asker;
    use crate::app::tests::broadcast;
    use crate::app::tests::following;
    use crate::app::tests::run;
    use crate::riffle;

    /// The switch was saved but never reached the registry, so nothing recorded
    /// until the next restart.
    #[test]
    fn recording_enabled_without_a_directory_starts_once_one_is_chosen() {
        run(async {
            let mut app = following("one", false);
            app.channels_state.by_id.get_mut(&1).unwrap().live = true;
            let variants = vec![crate::variant::debug_variant("mock")];
            app.registry
                .seed_channel("one", 1, false, variants, broadcast(7).unwrap());
            app.apply_set_record(1, true).unwrap();
            assert!(app.error.is_some());
            assert!(app.registry.views().is_empty(), "nowhere to record");

            let output = std::env::temp_dir().join(format!("siphon-dir-{}", std::process::id()));
            let (server, _client) = std::os::unix::net::UnixStream::pair().unwrap();
            let server = compio::net::UnixStream::from_std(server).unwrap();
            let mut conn = riffle::Conn::new(riffle::AdminStream::pipe(server));
            app.handle_request(
                Request::SetRecordDir(Some(output.to_string_lossy().into_owned())),
                &mut conn,
                Asker {
                    conn: 0,
                    request: 0,
                },
            )
            .unwrap();
            assert!(app.registry.views()[0].recording);
            std::fs::remove_dir_all(&output).ok();
        });
    }
}
