//! Work that runs beside the loop, and what the loop does when a piece of it is done.

use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Instant;

use futures_util::stream::FuturesUnordered;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::EmoteSetView;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::VodView;
use siphon_shared::riffle::quic;
use siphon_shared::store::StoreError;
use tracing::info;
use tracing::warn;

use super::App;
use super::Op;
use super::conns::Conns;
use super::lanes::LaneFound;
use super::requests::Asker;
use crate::chat::image::ImageKey;
use crate::chat::outbox::Paid;
use crate::chat::outbox::Unsent;
use crate::cheers::CheerList;
use crate::gql;
use crate::gql::ChannelDetail;
use crate::hermes::BaselineOutcome;
use crate::hermes::SubState;
use crate::hermes::Topic;
use crate::http::ws::WsStream;
use crate::identity::Identity;
use crate::link::Peer;
use crate::login::CredentialChange;
use crate::media::part::Part;
use crate::query::GqlError;
use crate::registry::Job;
use crate::riffle;
use crate::update;
use crate::utils::Generation;
use crate::utils::NanoId;

/// One message for the loop's queue.
pub enum JobDone {
    AddResolved(String, Box<Result<gql::FetchedChannel, GqlError>>),
    /// Why chat is not being saved.
    ChatNotSaved(String),
    /// The channel a [`Request::VisitChannel`] named.
    VisitFound {
        conn: usize,
        request: u64,
        channel: ChannelRef,
        result: Box<Result<gql::FetchedChannel, GqlError>>,
    },
    /// The channel a [`Request::AddChannel`] named.
    ChannelFound(u64, Result<gql::FetchedChannels, GqlError>),
    LiveRefreshed(u64, Result<gql::FetchedChannels, GqlError>),
    /// A login turned out to be out of date: the channel as it is now.
    Renamed(Box<ChannelDetail>),
    /// A delayed re-ask for a broadcast `stream-up` announced but GQL had
    /// not caught up with yet; the generation is the scheduling token.
    LiveRefreshRetry(u64, Generation),
    /// A device-code request finished (the login flow's first step).
    LoginDeviceFinished(Generation, Result<crate::auth::DeviceCodeGrant, String>),
    /// A poll timer woke; the handler polls once if still current.
    LoginPollDue(Generation),
    /// One device-token poll answered.
    LoginPollFinished(
        Generation,
        Result<crate::auth::TokenGrant, crate::auth::LoginPollError>,
    ),
    /// The enrollment exchange (validate + avatar) finished.
    LoginExchangeFinished(Generation, Result<crate::login::Enrollment, String>),
    /// A TV refresh-token exchange finished.
    TvRefreshed(
        Generation,
        Result<crate::auth::TokenGrant, crate::auth::TokenError>,
    ),
    /// The startup validation of the stored TV access token finished:
    /// the token it validated and the account it reports, or the failure.
    TvAccessValidated(
        Generation,
        String,
        Result<crate::auth::Validation, crate::auth::TokenError>,
    ),
    /// The startup account-avatar backfill finished: the user id it was
    /// for and the picture's content id, if one resolved.
    AccountAvatarResolved(u64, Option<u128>),
    /// A streak-list read finished.
    StreaksFetched(Generation, Result<crate::watchpoints::StreaksData, String>),
    /// A points-context catch-up for one channel finished.
    PointsContextFetched(
        Generation,
        u64,
        Result<crate::watchpoints::PointsContext, String>,
    ),
    /// A bonus claim finished; the id rides along for the claimed set.
    ClaimFinished(
        Generation,
        u64,
        String,
        Result<crate::watchpoints::ClaimOutcome, String>,
    ),
    /// The account's drops were read.
    DropsRead(Generation, Result<Vec<crate::drops::AccountDrop>, String>),
    /// A claim of one drop finished.
    DropClaimed(Generation, u128, Result<(), String>),
    /// The account's Bits were read.
    BitsRead(Generation, Result<Option<u64>, String>),
    /// One channel's rewards were read.
    RewardsRead(Generation, u64, Result<crate::rewards::RewardsRead, String>),
    /// Twitch answered to a redemption, or did not.
    RewardRedeemed(
        Generation,
        u64,
        RewardId,
        u128,
        Result<crate::rewards::Redeemed, String>,
    ),
    /// How the account looks in one channel was read.
    IdentityRead(Generation, u64, Result<Identity, String>),
    /// Twitch answered to a change of how the account looks, and to the read
    /// after it.
    IdentityChanged(
        Generation,
        u64,
        Result<(), String>,
        Result<Identity, String>,
    ),
    /// Whether the account follows a channel was read, as things were at the
    /// second generation.
    FollowRead(Generation, Generation, u64, Result<Option<bool>, String>),
    /// Twitch answered to a follow (`true`) or an unfollow, or did not.
    FollowChanged(Generation, u64, bool, Result<(), String>),
    /// One channel's cheermotes were read.
    CheersRead(Generation, u64, Result<CheerList, String>),
    /// Twitch answered to a chat message (its channel and nonce) that was paid
    /// for, with this reward or as a cheer.
    MessagePaid(
        Generation,
        u64,
        u128,
        Option<RewardId>,
        Result<Paid, Unsent>,
    ),
    /// The emotes the account can use in one channel were read.
    OwnEmotesRead(Generation, u64, Result<Vec<EmoteSetView>, String>),
    OwnEmotesReread(Generation, u64, Result<Vec<EmoteSetView>, String>),
    BlocksRead(Generation, Result<HashSet<NonZeroU64>, String>),
    /// The list of blocked people is due to be asked for again.
    BlocksDue(Generation),
    /// The chat of a channel at a moment was read: what Siphon saved of it, and
    /// what Twitch has.
    PastChat(
        Asker,
        u64,
        i64,
        Option<Box<ChatRoomSnapshot>>,
        Option<Vec<crate::chat::ChatMsg>>,
    ),
    /// Who somebody in a chat is, for the window that asked.
    UserCardRead(Asker, Result<crate::user_card::Card, RpcError>),
    /// A channel's VODs were listed, and the pictures they name.
    VodsListed(Asker, Result<(Vec<VodView>, Vec<ImageKey>), GqlError>),
    /// A part of a recording to read on from, if there is more of it, and the
    /// answer to the request it was opened or read for.
    Part(Asker, Option<Box<Part>>, Result<Response, RpcError>),
    /// A recording was deleted for this request.
    RecordingDeleted(Asker, io::Result<()>),
    /// The folders being recorded to whose disk is nearly full.
    ShortOfSpace(Vec<PathBuf>),
    SaveFinished(Result<(), StoreError>),
    CredentialsStored(CredentialChange, Result<(), crate::auth::StoreError>),
    /// A QUIC connection was checked against `peers.json`, and whether it may be
    /// served.
    PeerChecked(Box<riffle::AdminStream>, bool),
    /// A pairing attempt of this connection was looked at: the client's key if it
    /// is allowed from now on.
    Paired(usize, Option<quic::Pin>),
    /// The trust files were read again, and whether they had changed.
    TrustRefreshed(Result<bool, quic::Error>),
    UpdateCheckFinished(Result<update::Release, update::UpdateError>),
    /// How much of the installer is here, in percent.
    UpdateProgress(u8),
    UpdateDownloadFinished(Result<PathBuf, update::UpdateError>),
    /// The installer ended and this process still runs, so it did not install.
    UpdateInstallerEnded(Result<Option<i32>, update::UpdateError>),
    /// The last run started an update to this version, and this is an older one.
    UpdateUnfinished(semver::Version),
    SubscribeCheckDue(Topic, NanoId, Generation),
    /// A websocket attempt finished, or failed (`None`).
    Connected(Peer, Generation, Option<Box<WsStream>>),
    /// The GQL baseline finished. Unlike the socket, it is retried on a minute
    /// clock until it succeeds.
    BaselineRefreshed(Box<BaselineOutcome>),
    /// A picture was downloaded into the cache, or could not be.
    PictureLoaded(PictureId, bool),
    /// Work the registry queued for the loop: it owns no reactor handle, so an
    /// activation or a recorder that ended comes back here to be performed.
    Registry(Job),
    /// The answer to a request that needed the network and nothing of the app.
    Answer {
        conn: usize,
        request: u64,
        result: Result<Response, RpcError>,
    },
    /// What a lane request of one connection waited for.
    Lane {
        conn: usize,
        /// The request's id, which tells this answer from one for work that was
        /// cancelled.
        request: u64,
        key: StreamKey,
        found: LaneFound,
    },
    /// One third-party emote set load finished.
    ChatEmoteSet(crate::chat::SetKey, crate::chat::SetAnswer),
    ChatGlobalArtLoaded(Option<Box<crate::chat::twitch_art::TwitchArt>>),
    /// `None` when the request failed.
    ChatCosmetics(Option<Vec<(u64, Option<crate::chat::cosmetics::Cosmetic>)>>),
    /// Whether the account follows a channel or subscribes to it.
    ChatJoined(u64, Result<Box<crate::chat::Joined>, String>),
    /// A pin mutation finished; the error rides along for the composer notice.
    ChatPinActionDone(u64, u128, Result<(), String>),
    /// The other channels in a room's shared chat, `None` if asking failed.
    ChatSharers(Vec<crate::chat::Sharer>),
    /// Twitch answered joining or leaving this channel's raid.
    RaidAnswered(u64, Result<(), String>),
    /// Twitch answered a vote in this channel's poll.
    PollVoted(
        Generation,
        u64,
        String,
        u128,
        Result<Vec<siphon_shared::riffle::PollVote>, crate::chat::poll::VoteRefused>,
    ),
    /// A `makePrediction` bet finished.
    ChatPredictionBetDone(u64, u128, Result<(), String>),
    /// Our own account's 7TV personal set ids lookup finished.
    ChatSevenTvOwnSetsDiscovered(u64, Option<Vec<String>>),
}

/// Jobs that run one after the other, in the order they were started. For files
/// that more than one thing writes.
#[derive(Default)]
pub struct InOrder(Option<compio::runtime::JoinHandle<()>>);

impl InOrder {
    pub(crate) fn spawn(
        &mut self,
        jobs: &kanal::Sender<Box<JobDone>>,
        job: impl Future<Output = JobDone> + 'static,
    ) {
        let before = self.0.take();
        let jobs = jobs.clone();
        self.0 = Some(compio::runtime::spawn(async move {
            if let Some(before) = before {
                let _ = before.await;
            }
            let _ = jobs.send(Box::new(job.await));
        }));
    }

    pub(super) fn busy(&self) -> bool {
        self.0.as_ref().is_some_and(|last| !last.is_finished())
    }
}

impl App {
    /// Runs one background future and delivers its result through the app
    /// queue, so no select ever polls a job future and drops a completed one.
    pub fn spawn_job<F: Future<Output = JobDone> + 'static>(&self, future: F) {
        let tx = self.jobs_tx.clone();
        compio::runtime::spawn(async move {
            let done = future.await;
            let _ = tx.send(Box::new(done));
        })
        .detach();
    }

    pub(super) fn handle_job(
        &mut self,
        done: JobDone,
        conns: &mut Conns,
        ops: &FuturesUnordered<Op>,
    ) {
        match done {
            JobDone::PeerChecked(stream, true) => self.admit(*stream, conns, ops),
            JobDone::PeerChecked(stream, false) => riffle::Conn::new(*stream).hang_up(),
            JobDone::Paired(id, paired) => {
                if !self.complete_pairing(conns, id, paired) {
                    self.close_conn(conns, id);
                }
            }
            JobDone::TrustRefreshed(result) => {
                self.trust_state.refresh_at =
                    Some(Instant::now() + crate::constants::TRUST_REFRESH);
                match result {
                    Ok(true) => info!(target: "rpc", "quic: the trust snapshot changed"),
                    Ok(false) => {}
                    Err(error) => warn!(
                        target: "rpc",
                        %error,
                        "quic: keeping the last trust snapshot, the files did not parse"
                    ),
                }
                self.drop_revoked(conns);
            }
            JobDone::Lane {
                conn,
                request,
                key,
                found,
            } => self.complete_lane_work(conns, Asker { conn, request }, &key, found),
            JobDone::Answer {
                conn,
                request,
                result,
            } => self.answer(conns, Asker { conn, request }, result),
            JobDone::UserCardRead(asker, card) => {
                let result = self.user_card_answer(card);
                self.answer(conns, asker, result);
            }
            JobDone::VodsListed(asker, listed) => {
                let result = listed.map(|(vods, pictures)| {
                    for picture in &pictures {
                        self.know_picture(picture);
                    }
                    Response::Vods(vods)
                });
                let result = result.map_err(|error| {
                    RpcError::Failed(format!("Couldn't get the VODs from Twitch: {error}"))
                });
                self.answer(conns, asker, result);
            }
            JobDone::ChatNotSaved(problem) => self.set_error(problem),
            JobDone::AddResolved(login, result) => {
                self.complete_add_login(&login, *result);
            }
            JobDone::ChannelFound(id, result) => {
                self.complete_add_channel(id, result);
            }
            JobDone::VisitFound {
                conn,
                request,
                channel,
                result,
            } => {
                // Nobody is left to open it for.
                if !conns.contains_key(&conn) {
                    return;
                }
                let answer = ServerMessage::Response {
                    id: request,
                    result: self.complete_visit(conn, &channel, *result),
                };
                if conns.get_mut(&conn).is_some_and(|conn| !conn.push(&answer)) {
                    self.close_conn(conns, conn);
                }
            }
            JobDone::LiveRefreshed(id, result) => {
                self.complete_live_refresh(id, result);
            }
            JobDone::Renamed(user) => self.on_renamed(&user),
            JobDone::LiveRefreshRetry(id, epoch) => {
                self.on_live_refresh_retry(id, epoch);
            }
            JobDone::LoginDeviceFinished(epoch, result) => {
                self.on_login_device_finished(epoch, result);
            }
            JobDone::LoginPollDue(epoch) => {
                self.on_login_poll_due(epoch);
            }
            JobDone::LoginPollFinished(epoch, result) => {
                self.on_login_poll_finished(epoch, result);
            }
            JobDone::LoginExchangeFinished(epoch, result) => {
                self.on_login_exchange_finished(epoch, result);
            }
            JobDone::TvRefreshed(credential, result) => {
                self.on_tv_refreshed(credential, result);
            }
            JobDone::TvAccessValidated(credential, access, result) => {
                self.on_tv_access_validated(credential, access, result);
            }
            JobDone::AccountAvatarResolved(user_id, avatar) => {
                self.on_account_avatar_resolved(user_id, avatar);
            }
            JobDone::StreaksFetched(epoch, result) => {
                self.on_streaks_fetched(epoch, result);
            }
            JobDone::PointsContextFetched(epoch, channel_id, result) => {
                self.on_points_context_fetched(epoch, channel_id, result);
            }
            JobDone::ClaimFinished(epoch, channel_id, claim_id, result) => {
                self.on_claim_finished(epoch, channel_id, claim_id, result);
            }
            JobDone::DropsRead(epoch, result) => self.on_drops_read(epoch, result),
            JobDone::DropClaimed(epoch, id, result) => self.on_drop_claimed(epoch, id, result),
            JobDone::BitsRead(epoch, result) => self.on_bits_read(epoch, result),
            JobDone::RewardsRead(epoch, channel, result) => {
                self.on_rewards_read(epoch, channel, result);
            }
            JobDone::RewardRedeemed(epoch, channel, reward, transaction, result) => {
                self.on_reward_redeemed(epoch, channel, reward, transaction, result);
            }
            JobDone::IdentityRead(epoch, channel, result) => {
                self.on_identity_read(epoch, channel, result);
            }
            JobDone::IdentityChanged(epoch, channel, result, identity) => {
                self.on_identity_changed(epoch, channel, result, identity);
            }
            JobDone::FollowRead(epoch, changes, channel, result) => {
                self.on_follow_read(epoch, changes, channel, result);
            }
            JobDone::FollowChanged(epoch, channel, follow, result) => {
                self.on_follow_changed(epoch, channel, follow, result);
            }
            JobDone::CheersRead(epoch, channel, result) => {
                self.finish_read(epoch, channel, result);
            }
            JobDone::MessagePaid(epoch, channel, nonce, reward, result) => {
                self.on_message_paid(epoch, channel, nonce, reward, result);
            }
            JobDone::OwnEmotesRead(epoch, channel, result) => {
                self.on_own_emotes_read(epoch, channel, result);
            }
            JobDone::OwnEmotesReread(epoch, channel, result) => {
                self.on_own_emotes_reread(epoch, channel, result);
            }
            JobDone::BlocksRead(read, result) => self.on_blocks_read(read, result),
            JobDone::BlocksDue(read) => self.on_blocks_due(read),
            JobDone::PastChat(asker, channel, at_ms, saved, comments) => {
                let result = Ok(self.past_chat(channel, at_ms, saved, comments));
                self.answer(conns, asker, result);
            }
            JobDone::Part(asker, part, answer) => {
                if let Some(conn) = conns.get_mut(&asker.conn) {
                    conn.part = part;
                }
                self.answer(conns, asker, answer);
            }
            JobDone::RecordingDeleted(asker, deleted) => {
                // Also after a failure: some of it may be gone.
                self.bus.publish(Update::RecordingsChanged);
                let answer = deleted.map(|()| Response::Ack).map_err(|error| {
                    RpcError::Failed(if error.kind() == io::ErrorKind::NotFound {
                        "This recording's files are gone.".to_owned()
                    } else {
                        format!("Couldn't delete this recording: {error}")
                    })
                });
                self.answer(conns, asker, answer);
            }
            JobDone::ShortOfSpace(folders) => self.on_short_of_space(folders),
            JobDone::SaveFinished(result) => {
                let owed = self.save.finished();
                if let Err(error) = result {
                    self.set_error(format!("config save failed: {error}"));
                }
                if owed {
                    self.queue_save();
                }
                self.launch_ready_installer();
            }
            JobDone::CredentialsStored(change, result) => {
                if let Err(error) = result {
                    self.on_credentials_not_stored(change, &error);
                }
                self.launch_ready_installer();
            }
            JobDone::UpdateCheckFinished(result) => self.on_update_check_finished(result),
            JobDone::UpdateProgress(percent) => self.on_update_progress(percent),
            JobDone::UpdateInstallerEnded(result) => self.on_update_installer_ended(result),
            JobDone::UpdateUnfinished(version) => self.on_update_unfinished(&version),
            JobDone::UpdateDownloadFinished(result) => self.finish_update_download(result),
            JobDone::SubscribeCheckDue(topic, sub_id, attempt) => {
                let unconfirmed = matches!(
                    self.hermes_state.sub_ids.get(&topic),
                    Some(entry)
                        if entry.sub_id == sub_id
                            && entry.attempt == attempt
                            && entry.state == SubState::Pending
                );
                if unconfirmed {
                    // A live socket with a dead topic never heals on its own,
                    // and resuming its session would bring the topic back as
                    // dead: start a fresh one.
                    tracing::info!(
                        target: "hermes",
                        "subscription to {topic} not confirmed, reconnecting"
                    );
                    self.end_session("subscription-unconfirmed");
                }
            }
            JobDone::Connected(peer, generation, socket) => match peer {
                Peer::Hermes => self.complete_connect(generation, socket),
                Peer::Irc => self.complete_chat_connect(generation, socket),
                Peer::SevenTv => self.complete_chat_events_connect(generation, socket),
                Peer::Bttv => self.complete_chat_bttv_connect(generation, socket),
            },
            JobDone::BaselineRefreshed(outcome) => {
                self.complete_baseline(*outcome);
            }
            JobDone::Registry(job) => self.registry.apply(job),
            JobDone::PictureLoaded(id, cached) => self.on_picture_loaded(id, cached),
            JobDone::ChatEmoteSet(key, answer) => self.on_emote_set(key, answer),
            JobDone::ChatGlobalArtLoaded(art) => self.on_global_art_loaded(art),
            JobDone::ChatCosmetics(landed) => self.on_chat_cosmetics(landed),
            JobDone::ChatJoined(channel, joined) => self.on_chat_joined(channel, joined),
            JobDone::ChatSharers(sharers) => self.learn_sharers(sharers),
            JobDone::RaidAnswered(channel, result) => {
                if let Err(error) = result {
                    self.chat_notice(channel, "raid", error);
                }
            }
            JobDone::PollVoted(epoch, channel, poll_id, id, result) => {
                self.on_poll_voted(epoch, channel, &poll_id, id, result);
            }
            JobDone::ChatPredictionBetDone(channel, transaction, result) => {
                match result {
                    Ok(()) => self.spent(transaction, None),
                    Err(error) => {
                        self.not_spent(transaction);
                        self.chat_notice(channel, "bet", error);
                        // The answer may be lost and the bet placed.
                        self.spawn_points_context(channel);
                        self.start_join_query(channel);
                    }
                }
            }
            JobDone::ChatPinActionDone(channel, id, result) => {
                self.on_pin_action_done(channel, id, result);
            }
            JobDone::ChatSevenTvOwnSetsDiscovered(owner, ids) => {
                self.on_seven_tv_own_sets_discovered(owner, ids);
            }
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::time::Duration;

    use futures_util::StreamExt as _;

    use super::super::Event;
    use super::super::job_op;
    use super::*;

    /// A job that finishes in the same pass as another event must survive that
    /// event winning: a startup baseline lost to a client connecting left the
    /// daemon following no channels until it was restarted.
    #[test]
    fn a_job_finishing_beside_another_event_is_kept() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (tx, rx) = kanal::unbounded();
            let rx = rx.to_async();
            let (wake, woken) = futures_util::future::abortable(std::future::pending::<()>());
            let mut ops: FuturesUnordered<Op> = FuturesUnordered::new();
            ops.push(Box::pin(async move {
                let _ = wake.await;
                Event::Bus
            }));
            ops.push(job_op(&rx));
            assert!(
                futures_util::future::poll_immediate(ops.next())
                    .await
                    .is_none(),
                "nothing is ready, so both ops are armed"
            );

            woken.abort();
            tx.send(Box::new(JobDone::SaveFinished(Ok(()))))
                .expect("send");

            let mut jobs = 0;
            let mut others = 0;
            for _ in 0..2 {
                // A fresh `next` each time, as every loop pass makes one.
                match futures_util::future::poll_immediate(ops.next()).await {
                    Some(Some(Event::Job(Some(_)))) => jobs += 1,
                    Some(Some(Event::Bus)) => others += 1,
                    _ => panic!("both events are ready"),
                }
            }
            assert_eq!((jobs, others), (1, 1));
        });
    }

    /// A sign-out right after a sign-in must not lose to the slower write of it.
    #[test]
    fn jobs_in_order_wait_for_the_one_before() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (tx, rx) = kanal::unbounded();
            let rx = rx.to_async();
            let mut files = InOrder::default();
            assert!(!files.busy());
            files.spawn(&tx, async {
                compio::time::sleep(Duration::from_millis(20)).await;
                JobDone::CredentialsStored(CredentialChange::SignedIn, Ok(()))
            });
            files.spawn(&tx, async {
                JobDone::CredentialsStored(CredentialChange::SignedOut, Ok(()))
            });
            assert!(files.busy());
            let first = rx.recv().await.expect("first");
            assert!(matches!(
                *first,
                JobDone::CredentialsStored(CredentialChange::SignedIn, _)
            ));
            let second = rx.recv().await.expect("second");
            assert!(matches!(
                *second,
                JobDone::CredentialsStored(CredentialChange::SignedOut, _)
            ));
            assert!(!files.busy());
        });
    }
}
