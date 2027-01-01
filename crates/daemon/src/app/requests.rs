//! What the windows ask for. A lane has its own, in `lanes.rs`.

use std::future::Future;
use std::io;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::rc::Rc;

use futures_util::FutureExt as _;
use siphon_shared::riffle::MAX_PART;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::StreamKey;

use super::App;
use super::jobs::JobDone;
use super::lanes::LaneSource;
use crate::cheers::CheerList;
use crate::disk::library;
use crate::identity::Identity;
use crate::media::part::Part;
use crate::query::Auth;
use crate::riffle;
use crate::riffle::LaneRequest;
use crate::storage::blocking;
use crate::vods;

/// The request a lane's work belongs to: the connection and the request's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asker {
    pub conn: usize,
    pub request: u64,
}

impl App {
    /// Answers one request. `None` when the answer follows later, from
    /// [`Self::complete_lane_work`] or a [`JobDone::Answer`].
    pub(super) fn handle_request(
        &mut self,
        request: Request,
        conn: &mut riffle::Conn,
        asker: Asker,
    ) -> Result<Option<Response>, RpcError> {
        match request {
            Request::AddLogin { login } => {
                self.request_add_login(&login);
                Ok(Response::Ack)
            }
            Request::AddChannel(channel) => {
                self.request_add_channel(channel);
                Ok(Response::Ack)
            }
            Request::RemoveChannel(channel) => self.apply_remove_channel(channel),
            Request::VisitChannel(channel) => {
                return Ok(self.visit_channel(asker.conn, asker.request, channel));
            }
            Request::LeaveChannel(channel) => {
                self.leave_channel(asker.conn, channel);
                Ok(Response::Ack)
            }
            Request::KeepChannel(channel) => self.apply_keep_channel(channel),
            Request::SetRecordDir(dir) => {
                // An empty path is how a settings field clears itself.
                let dir = dir.filter(|dir| !dir.trim().is_empty());
                self.config.record_dir.clone_from(&dir);
                let enabled = dir.is_some();
                self.registry.set_output(dir.map(PathBuf::from));
                self.publish_config();
                self.queue_save();
                if enabled {
                    // Channels that were set to record while there was nowhere
                    // to record to.
                    self.monitor_live_channels();
                }
                Ok(Response::Ack)
            }
            Request::SetRecordDualFormat(value) => {
                self.config.record_dual_format = value;
                self.registry.set_dual_format(value);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetRecordingRules(rules) => {
                self.config.recording = rules;
                self.registry.set_quality(rules.quality);
                self.rules_changed();
                Ok(Response::Ack)
            }
            Request::SetChannelRules { channel, rules } => self.apply_channel_rules(channel, rules),
            Request::SetPriorities(priorities) => {
                self.set_priorities(priorities);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetRecord { channel, record } => self.apply_set_record(channel, record),
            Request::LoginStart => {
                self.start_login();
                Ok(Response::Ack)
            }
            Request::LoginCancel => {
                self.cancel_login();
                Ok(Response::Ack)
            }
            Request::Logout => {
                self.logout();
                Ok(Response::Ack)
            }
            Request::ClaimPoints { channel } => {
                self.claim_asked(channel);
                Ok(Response::Ack)
            }
            Request::ClaimDrop { id } => self.claim_drop(id).map(|()| Response::Ack),
            Request::GetRewards { channel } => {
                self.read_rewards(channel);
                Ok(Response::Ack)
            }
            Request::RedeemReward {
                channel,
                reward,
                cost,
                emote,
            } => {
                self.redeem_reward(channel, reward, cost, emote);
                Ok(Response::Ack)
            }
            Request::GetIdentity { channel } => {
                self.start_read::<Identity>(channel);
                Ok(Response::Ack)
            }
            Request::ChangeIdentity { channel, change } => {
                self.change_identity(channel, change);
                Ok(Response::Ack)
            }
            Request::GetFollow { channel } => {
                self.read_follow(channel);
                Ok(Response::Ack)
            }
            Request::SetFollow { channel, follow } => {
                self.set_follow(channel, follow);
                Ok(Response::Ack)
            }
            Request::GetCheers { channel } => {
                self.start_read::<CheerList>(channel);
                Ok(Response::Ack)
            }
            Request::GetOwnEmotes { channel } => {
                self.read_own_emotes(channel);
                Ok(Response::Ack)
            }
            Request::ClearError => {
                self.clear_error();
                Ok(Response::Ack)
            }
            Request::ApplyUpdate => {
                self.handle_apply_update();
                Ok(Response::Ack)
            }
            Request::PipelineStop { key, force } => {
                self.registry.stop_pipeline(&key, force);
                Ok(Response::Ack)
            }
            Request::RecordOnce { channel, quality } => {
                self.apply_record_once(asker, channel, quality)?;
                return Ok(None);
            }
            Request::StreamOpen { key, playback } => {
                return self.lane_request(conn, asker, key, LaneRequest::Open(playback));
            }
            Request::StreamUpdate { key, playback } => {
                return self.lane_request(conn, asker, key, LaneRequest::Update(playback));
            }
            Request::StreamClose { key } => self.stream_close(conn, key),
            Request::StreamQuality { key, quality } => {
                return self.lane_request(conn, asker, key, LaneRequest::Quality(quality));
            }
            Request::StreamSeek { key, target } => {
                return self.lane_request(conn, asker, key, LaneRequest::Seek(target));
            }
            Request::GetRecordings => {
                self.get_recordings(asker);
                return Ok(None);
            }
            Request::DeleteRecording { key } => {
                let written = self.registry.written_broadcasts();
                if key.stream_id.is_some_and(|id| written.contains(&id.get())) {
                    return Err(RpcError::BadRequest(
                        "This broadcast is still being recorded.".to_owned(),
                    ));
                }
                let folders = self.recording_folders();
                self.delete_recording(asker, move || library::delete(&folders, &key));
                return Ok(None);
            }
            Request::CutPart {
                key,
                from_ms,
                to_ms,
            } => {
                conn.part = None;
                self.cut_part(conn, asker, key, from_ms, to_ms)?;
                return Ok(None);
            }
            Request::ReadPart => {
                let part = conn.part.take().ok_or(RpcError::NotFound)?;
                self.read_part(asker, part);
                return Ok(None);
            }
            Request::DropPart => {
                conn.part = None;
                Ok(Response::Ack)
            }
            Request::GetVods { channel } => {
                self.get_vods(asker, channel)?;
                return Ok(None);
            }
            Request::OpenVod { channel, stream_id } => {
                self.open_vod(asker, channel, stream_id)?;
                return Ok(None);
            }
            Request::GetSilentParts {
                channel,
                stream_id,
                from_ms,
                to_ms,
            } => {
                self.get_silent_parts(asker, channel, stream_id, (from_ms, to_ms))?;
                return Ok(None);
            }
            Request::GetPastChat {
                channel,
                stream_id,
                position_ms,
                at_ms,
            } => {
                self.get_past_chat(asker, channel, stream_id, position_ms, at_ms)?;
                return Ok(None);
            }
            Request::GetUserCard { channel, login } => {
                self.get_user_card(asker, channel, &login);
                return Ok(None);
            }
            Request::GetSnapshot => Ok(Response::Snapshot(Box::new(self.snapshot(&conn.lanes)))),
            Request::GetPicture { id } => {
                self.get_picture(asker, id);
                return Ok(None);
            }
            Request::GetPreview { channel } => return self.get_preview(asker, channel),
            Request::ChatSetRooms(channels) => {
                self.handle_chat_set_rooms(asker.conn, &channels);
                Ok(Response::Ack)
            }
            Request::ChatSend {
                channel,
                nonce,
                text,
                how,
            } => self.handle_chat_send(channel, nonce, &text, &how),
            Request::ChatPin {
                channel,
                message_id,
                duration_secs,
            } => self.handle_chat_pin(channel, &message_id, duration_secs),
            Request::ChatPinSetDuration {
                channel,
                duration_secs,
            } => self.handle_chat_pin_set_duration(channel, duration_secs),
            Request::ChatUnpin { channel } => self.handle_chat_unpin(channel),
            Request::GetChatEmotes { channel } => self.get_chat_emotes(channel),
            Request::ChatFollowThread {
                channel,
                root,
                follow,
            } => self.handle_chat_follow_thread(channel, root, follow),
            Request::PredictionPlaceBet {
                channel,
                prediction_id,
                outcome_id,
                points,
            } => self.handle_prediction_bet(channel, &prediction_id, &outcome_id, points),
            Request::PollVote {
                channel,
                poll_id,
                choice_id,
                points,
            } => self.vote_in_poll(channel, &poll_id, &choice_id, points),
            Request::RaidJoin {
                channel,
                raid_id,
                join,
            } => self.join_raid(channel, &raid_id, join),
            Request::SetThirdPartyEmotes(on) => {
                self.config.chat_third_party_emotes = on;
                self.publish_config();
                self.queue_save();
                self.chat_third_party_toggled(on);
                Ok(Response::Ack)
            }
            Request::SetSaveChat(on) => {
                self.config.save_chat = on;
                self.publish_config();
                self.queue_save();
                self.sync_chat_history();
                Ok(Response::Ack)
            }
            Request::GetChatAt { channel, at_ms } => {
                let room = self.chat_at(channel, at_ms)?;
                self.answer_later(asker, room);
                return Ok(None);
            }
            Request::SearchChat(query) => {
                let found = self.search_chat(query)?;
                self.answer_later(asker, found);
                return Ok(None);
            }
            Request::SetWatchpointsActive(on) => {
                self.set_watchpoints_active(on);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetClaimDrops(on) => {
                self.config.claim_drops = on;
                self.publish_config();
                self.queue_save();
                if self.claim_finished_drops() {
                    self.publish_drops();
                }
                Ok(Response::Ack)
            }
        }
        .map(Some)
    }

    /// Fetches the preview of a live channel in its own task. It goes by the name
    /// Twitch last gave for the channel's id, so a rename is followed.
    fn get_preview(&self, asker: Asker, channel: u64) -> Result<Option<Response>, RpcError> {
        let login = self
            .channels_state
            .by_id
            .get(&channel)
            .filter(|channel| channel.live)
            .map(|channel| channel.login.clone())
            .ok_or(RpcError::NotFound)?;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: crate::preview::fetch(&client, &login)
                    .await
                    .map(Response::Preview)
                    .ok_or(RpcError::NotFound),
            }
        });
        Ok(None)
    }

    pub(super) fn recording_folders(&self) -> Vec<PathBuf> {
        crate::storage::folders(&self.config, self.registry.default_output())
    }

    /// Whose VODs are asked for: the channel's login now, and the sign-in.
    pub(crate) fn vod_channel(&mut self, channel: u64) -> Result<(String, Option<Auth>), RpcError> {
        let login = self
            .channels_state
            .by_id
            .get(&channel)
            .map(|channel| channel.login.clone())
            .ok_or(RpcError::NotFound)?;
        Ok((login, self.auth()))
    }

    fn answer_later(
        &self,
        asker: Asker,
        work: impl Future<Output = Result<Response, RpcError>> + 'static,
    ) {
        self.spawn_job(async move {
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: work.await,
            }
        });
    }

    fn get_vods(&mut self, asker: Asker, channel: u64) -> Result<(), RpcError> {
        let (login, auth) = self.vod_channel(channel)?;
        let live = self.channels_state.by_id.get(&channel);
        let live = live.and_then(|channel| channel.stream_id);
        let vods = Rc::clone(&self.vods);
        self.spawn_job(async move {
            let listed = vods.list(channel, &login, auth.as_ref(), live).await;
            vods.save();
            JobDone::VodsListed(asker, listed)
        });
        Ok(())
    }

    fn open_vod(
        &mut self,
        asker: Asker,
        channel: u64,
        stream_id: NonZeroU64,
    ) -> Result<(), RpcError> {
        let (login, auth) = self.vod_channel(channel)?;
        let vods = Rc::clone(&self.vods);
        self.answer_later(asker, async move {
            let opened = vods.open(channel, &login, auth.as_ref(), stream_id).await;
            opened
                .map(Response::Vod)
                .map_err(|error| RpcError::Failed(vods::refusal(&error)))
        });
        Ok(())
    }

    fn get_silent_parts(
        &mut self,
        asker: Asker,
        channel: u64,
        stream_id: NonZeroU64,
        stretch: (u64, u64),
    ) -> Result<(), RpcError> {
        let (login, auth) = self.vod_channel(channel)?;
        let vods = Rc::clone(&self.vods);
        self.answer_later(asker, async move {
            let silent = vods.silent_parts(channel, &login, auth.as_ref(), stream_id, stretch);
            silent
                .await
                .map(Response::SilentParts)
                .map_err(|error| RpcError::Failed(vods::refusal(&error)))
        });
        Ok(())
    }

    /// Begins to cut a part out of a past broadcast, or out of what a live stream
    /// that `conn` plays has aired, in the quality it has now.
    fn cut_part(
        &mut self,
        conn: &riffle::Conn,
        asker: Asker,
        key: StreamKey,
        from_ms: u64,
        to_ms: u64,
    ) -> Result<(), RpcError> {
        let nothing = |error: io::Error| {
            if error.kind() == io::ErrorKind::NotFound {
                "There is nothing to save there.".to_owned()
            } else {
                error.to_string()
            }
        };
        let open = if key.is_past() {
            self.open_past(key)?.left_future()
        } else {
            let Some(LaneSource::Pipeline(stream)) = self.lane_source(conn, &key) else {
                return Err(RpcError::NotFound);
            };
            let aired = stream.aired(from_ms, to_ms);
            async move { aired.await.map_err(nothing) }.right_future()
        };
        self.spawn_job(async move {
            let part = open
                .await
                .and_then(|past| Part::new(past, from_ms, to_ms).map_err(nothing));
            let answer = part.as_ref().map(|_| Response::Ack);
            let answer = answer.map_err(|error| RpcError::Failed(error.clone()));
            JobDone::Part(asker, part.ok().map(Box::new), answer)
        });
        Ok(())
    }

    fn read_part(&self, asker: Asker, mut part: Box<Part>) {
        self.spawn_job(async move {
            let answer = part.read(MAX_PART).await.map(|bytes| Response::Part {
                bytes,
                at_ms: part.position_ms(),
            });
            let answer = answer.map_err(|error| RpcError::Failed(error.to_string()));
            let more = matches!(&answer, Ok(Response::Part { bytes, .. }) if !bytes.is_empty());
            JobDone::Part(asker, more.then_some(part), answer)
        });
    }

    /// Looks through the recordings on a thread of its own.
    fn get_recordings(&self, asker: Asker) {
        let folders = self.recording_folders();
        let writing = self.registry.written_broadcasts();
        self.spawn_job(async move {
            let listed = blocking(move || library::list(&folders, &writing)).await;
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: Ok(Response::Recordings(listed)),
            }
        });
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::time::Instant;

    #[cfg(unix)]
    use futures_util::stream::FuturesUnordered;

    use super::*;
    #[cfg(unix)]
    use crate::app::conns::Conns;
    use crate::app::tests::app;
    use crate::app::tests::playback;
    #[cfg(unix)]
    use crate::disk::tests::TempDir;
    use crate::lane::Lanes;

    /// Lanes are per connection, so the snapshot is built from the asking
    /// connection's set and never from a daemon-wide one.
    #[test]
    fn a_snapshot_carries_only_the_asking_connections_lanes() {
        let app = app();
        let mut mine = Lanes::default();
        mine.open(
            StreamKey::new(1, None),
            playback(),
            1_000,
            None,
            Instant::now(),
        );
        let mut theirs = Lanes::default();
        theirs.open(
            StreamKey::new(2, None),
            playback(),
            1_000,
            None,
            Instant::now(),
        );

        let mine_view = app.snapshot(&mine).lanes;
        assert_eq!(mine_view.len(), 1);
        assert_eq!(mine_view[0].key.channel, 1);

        let theirs_view = app.snapshot(&theirs).lanes;
        assert_eq!(theirs_view.len(), 1);
        assert_eq!(theirs_view[0].key.channel, 2);

        assert_eq!(app.snapshot(&Lanes::default()).lanes.len(), 0);
    }

    /// Asks for one thing, as the only connection, and waits for its answer.
    #[cfg(unix)]
    async fn ask(app: &mut App, conns: &mut Conns, request: Request) -> Result<Response, RpcError> {
        let asker = Asker {
            conn: 1,
            request: 1,
        };
        let conn = conns.get_mut(&1).expect("connected");
        if let Some(answer) = app.handle_request(request, conn, asker)? {
            return Ok(answer);
        }
        let done = *app.jobs.recv().await.expect("a job");
        let answer = match &done {
            JobDone::Part(_, _, answer) => answer.clone(),
            JobDone::RecordingDeleted(_, deleted) => {
                assert!(deleted.is_ok(), "{deleted:?}");
                Ok(Response::Ack)
            }
            _ => panic!("another job"),
        };
        app.handle_job(done, conns, &FuturesUnordered::new());
        answer
    }

    /// A part is read to its end once, and then the recording is deleted.
    #[cfg(unix)]
    #[test]
    fn a_part_is_saved_and_its_recording_deleted() {
        crate::testing::run(async {
            let temp = TempDir::new();
            let broadcast = temp.path().join("7/42");
            library::tests::playable(&broadcast.join("source"));
            let key = library::tests::key(42, "source");
            let mut app = app();
            let mut channel = siphon_shared::riffle::Channel::default();
            channel.rules.folder = Some(temp.path().display().to_string());
            app.config.channels.push(channel);
            let (server, _client) = std::os::unix::net::UnixStream::pair().expect("pair");
            let server = compio::net::UnixStream::from_std(server).expect("socket");
            let mut conns = Conns::new();
            conns.insert(1, riffle::Conn::new(riffle::AdminStream::pipe(server)));

            let cut = Request::CutPart {
                key: key.clone(),
                from_ms: 5_000,
                to_ms: 7_000,
            };
            ask(&mut app, &mut conns, cut).await.expect("a part");
            let mut file = Vec::new();
            loop {
                let answer = ask(&mut app, &mut conns, Request::ReadPart).await;
                let Ok(Response::Part { bytes, .. }) = answer else {
                    panic!("{answer:?}");
                };
                if bytes.is_empty() {
                    break;
                }
                file.extend(bytes);
            }
            assert_eq!(&file[4..8], b"ftyp");
            assert!(file.windows(4).any(|name| name == b"moov"));
            let after = ask(&mut app, &mut conns, Request::ReadPart).await;
            assert!(matches!(after, Err(RpcError::NotFound)), "{after:?}");

            let delete = Request::DeleteRecording { key };
            ask(&mut app, &mut conns, delete).await.expect("deleted");
            assert!(!broadcast.exists());
        });
    }
}
