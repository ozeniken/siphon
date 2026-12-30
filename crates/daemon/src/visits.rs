//! Channels that are open in a window without being followed.
//!
//! One is tracked like a followed channel (its row, its two Hermes topics, a
//! registry entry) for as long as a connection has it open. It is never written
//! to the config, and its transitions are no notifications.

use std::collections::HashMap;
use std::collections::HashSet;

use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;

use crate::app::App;
use crate::app::JobDone;
use crate::gql;
use crate::gql::ChannelDetail;
use crate::query::GqlError;

/// What each connection has open, by channel id.
#[derive(Default)]
pub struct Visits(HashMap<usize, HashSet<u64>>);

impl Visits {
    pub fn contains(&self, channel: u64) -> bool {
        self.0.values().any(|open| open.contains(&channel))
    }

    /// Every open channel. One that two connections have open comes twice.
    pub fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.values().flatten().copied()
    }

    /// The user removed the channel, so it closes everywhere.
    pub fn forget(&mut self, channel: u64) {
        for open in self.0.values_mut() {
            open.remove(&channel);
        }
    }
}

impl App {
    /// The details of the channels that are open but not followed.
    pub(crate) fn visited(&self) -> impl Iterator<Item = &ChannelDetail> {
        self.channels_state
            .by_id
            .values()
            .filter(|detail| self.visits.contains(detail.id) && !self.follows(detail.id))
    }

    fn follows(&self, channel: u64) -> bool {
        self.config.channels.iter().any(|known| known.id == channel)
    }

    /// Opens a channel for one connection. `None` when Twitch has to be asked
    /// about it first; [`Self::complete_visit`] answers then.
    pub(crate) fn visit_channel(
        &mut self,
        conn: usize,
        request: u64,
        channel: ChannelRef,
    ) -> Option<Response> {
        let known = match &channel {
            ChannelRef::Id(id) => Some(*id),
            ChannelRef::Login(login) => self.id_of(login),
        };
        if let Some(opened) = known.and_then(|id| self.open_known(conn, id)) {
            return Some(opened);
        }
        let client = std::rc::Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let client_id = client_id.as_deref();
            let result =
                match &channel {
                    ChannelRef::Id(id) => gql::fetch_channels(&client, client_id, &[*id])
                        .await
                        .map(|fetched| gql::FetchedChannel {
                            user: fetched.users.into_iter().find(|user| user.id == *id),
                            impossibles: fetched.impossibles,
                        }),
                    ChannelRef::Login(login) => gql::fetch_channel(&client, client_id, login).await,
                };
            JobDone::VisitFound {
                conn,
                request,
                channel,
                result: Box::new(result),
            }
        });
        None
    }

    fn id_of(&self, login: &str) -> Option<u64> {
        let followed = self.config.channels.iter().map(|c| (c.id, &c.login));
        let tracked = self.channels_state.by_id.values().map(|c| (c.id, &c.login));
        followed
            .chain(tracked)
            .find_map(|(id, known)| known.eq_ignore_ascii_case(login).then_some(id))
    }

    /// Opens a channel that is followed, or open on another connection.
    fn open_known(&mut self, conn: usize, id: u64) -> Option<Response> {
        let view = if let Some(channel) = self.channel_config(id) {
            self.channel_view(&channel)
        } else {
            let view = self.channels_state.by_id.get(&id)?.view(None);
            self.visits.0.entry(conn).or_default().insert(id);
            view
        };
        Some(Response::Channel(Box::new(view)))
    }

    /// Goes on with a visit once Twitch has answered. Meanwhile the channel may
    /// have been followed, or opened by another connection.
    pub(crate) async fn complete_visit(
        &mut self,
        conn: usize,
        channel: &ChannelRef,
        result: Result<gql::FetchedChannel, GqlError>,
    ) -> Result<Response, RpcError> {
        let fetched = result
            .map_err(|error| RpcError::Failed(format!("Twitch could not be asked: {error}")))?;
        self.report_impossibles(fetched.impossibles);
        let user = fetched.user.ok_or_else(|| {
            RpcError::Failed(match channel {
                ChannelRef::Id(_) => "Twitch no longer has this channel".to_owned(),
                ChannelRef::Login(login) => format!("There is no channel named {login}"),
            })
        })?;
        let id = user.id;
        if let Some(opened) = self.open_known(conn, id) {
            return Ok(opened);
        }
        self.visits.0.entry(conn).or_default().insert(id);
        self.track_channel(user);
        self.sync_channels();
        self.ensure_subs(id);
        if self.hermes_state.socket.welcomed() {
            self.subscribe_channel(id).await;
        }
        self.open_known(conn, id).ok_or(RpcError::NotFound)
    }

    pub(crate) fn leave_channel(&mut self, conn: usize, channel: u64) {
        let left = self
            .visits
            .0
            .get_mut(&conn)
            .is_some_and(|open| open.remove(&channel));
        if left {
            self.drop_unvisited(channel);
        }
    }

    /// Closes what one connection had open (its slot is going away).
    pub(crate) fn visits_closed(&mut self, conn: usize) {
        for channel in self.visits.0.remove(&conn).unwrap_or_default() {
            self.drop_unvisited(channel);
        }
    }

    fn drop_unvisited(&mut self, channel: u64) {
        if self.follows(channel) || self.visits.contains(channel) {
            return;
        }
        let topics = self.drop_channel(channel);
        self.hermes_state.pending_unsubscribes.extend(topics);
        self.sync_channels();
        self.bus.publish(Update::ChannelRemove(channel));
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::app::tests::channel;
    use crate::app::tests::following;

    async fn visit(app: &mut App, conn: usize, id: u64, login: &str) {
        let answer = app
            .complete_visit(
                conn,
                &ChannelRef::Login(login.to_owned()),
                Ok(gql::FetchedChannel {
                    user: Some(channel(id, login)),
                    impossibles: Vec::new(),
                }),
            )
            .await;
        let Ok(Response::Channel(view)) = answer else {
            panic!("the channel opens");
        };
        assert_eq!((view.id, view.followed), (id, false));
    }

    fn rows(app: &App) -> Vec<(u64, bool)> {
        let snapshot = app.snapshot(&crate::lane::Lanes::default());
        let rows = snapshot.channels.iter();
        rows.map(|row| (row.id, row.followed)).collect()
    }

    fn run(test: impl Future<Output = ()>) {
        compio::runtime::Runtime::new().unwrap().block_on(test);
    }

    #[test]
    fn a_visited_channel_has_a_row_but_is_never_followed() {
        run(async {
            let mut app = following("one", false);
            visit(&mut app, 7, 2, "two").await;
            assert_eq!(rows(&app), [(1, true), (2, false)]);
            assert_eq!(app.config.channels.len(), 1, "the config is not touched");

            app.leave_channel(7, 2);
            assert_eq!(rows(&app), [(1, true)]);
        });
    }

    #[test]
    fn a_channel_stays_until_the_last_connection_leaves() {
        run(async {
            let mut app = following("one", false);
            visit(&mut app, 7, 2, "two").await;
            let known = app.visit_channel(8, 1, ChannelRef::Login("TWO".to_owned()));
            assert!(matches!(known, Some(Response::Channel(_))), "no new lookup");
            app.visits_closed(7);
            assert_eq!(rows(&app), [(1, true), (2, false)]);
            app.visits_closed(8);
            assert_eq!(rows(&app), [(1, true)]);
        });
    }

    #[test]
    fn leaving_does_not_drop_a_followed_channel() {
        run(async {
            let mut app = following("one", false);
            let opened = app.visit_channel(7, 1, ChannelRef::Id(1));
            let Some(Response::Channel(view)) = opened else {
                panic!("a followed channel is known");
            };
            assert!(view.followed);
            app.leave_channel(7, 1);

            // Followed while it was open.
            visit(&mut app, 7, 2, "two").await;
            let followed = siphon_shared::riffle::Channel {
                id: 2,
                login: "two".to_owned(),
                ..Default::default()
            };
            app.config.channels.push(followed);
            app.leave_channel(7, 2);
            assert_eq!(rows(&app), [(1, true), (2, true)]);
        });
    }

    #[test]
    fn a_name_nobody_has_is_refused() {
        run(async {
            let mut app = following("one", false);
            let answer = app
                .complete_visit(
                    7,
                    &ChannelRef::Login("nobody".to_owned()),
                    Ok(gql::FetchedChannel {
                        user: None,
                        impossibles: Vec::new(),
                    }),
                )
                .await;
            assert!(matches!(answer, Err(RpcError::Failed(why)) if why.contains("nobody")));
            assert_eq!(rows(&app), [(1, true)]);
        });
    }
}
