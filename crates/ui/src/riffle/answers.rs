//! What the window hears of the requests it sends.
//!
//! A new request needs an arm in [`Reply::to`] when the window waits for its
//! answer, and a place in [`asked_again`] when a refusal without a connection is
//! not worth telling.

use siphon_shared::riffle::Origin;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;

use crate::riffle::UiEvent;

const OFFLINE: &str = "not connected to the daemon, so nothing was done";

type Answer = Result<Response, RpcError>;

/// Who waits for the answer to a request.
pub(super) enum Reply {
    /// Nobody. What the request changes arrives as updates.
    Unread,
    /// The window. This gives the event that tells it, or `None` when there is
    /// nothing to tell.
    Event(Box<dyn FnOnce(Answer) -> Option<UiEvent>>),
}

/// The data of the one right answer, or the reason there is none.
macro_rules! read {
    ($answer:expr, $kind:ident) => {
        match $answer {
            Ok(Response::$kind(data)) => Ok(data),
            Ok(_) => Err("the daemon gave another answer".to_owned()),
            Err(error) => Err(error.to_string()),
        }
    };
}

impl Reply {
    pub(super) fn to(request: &Request) -> Self {
        match *request {
            Request::GetChatEmotes { channel } => Self::event(move |answer| {
                let groups = read!(answer, ChatEmotes).ok()?;
                Some(UiEvent::ChatEmotes { channel, groups })
            }),
            Request::GetPreview { channel } => Self::event(move |answer| {
                let picture = read!(answer, Preview).ok();
                Some(UiEvent::Preview { channel, picture })
            }),
            Request::VisitChannel(ref asked) => {
                let asked = asked.clone();
                Self::event(move |answer| {
                    let result = read!(answer, Channel);
                    Some(UiEvent::Visited { asked, result })
                })
            }
            Request::GetRecordings => Self::event(|answer| match answer {
                Ok(Response::Recordings(recordings)) => Some(UiEvent::Recordings(recordings)),
                Ok(_) => None,
                Err(error) => Some(error_line(format!("the list of recordings: {error}"))),
            }),
            Request::GetVods { channel } => Self::event(move |answer| {
                let result = read!(answer, Vods);
                Some(UiEvent::Vods { channel, result })
            }),
            Request::OpenVod { stream_id, .. } => Self::event(move |answer| {
                let result = read!(answer, Vod);
                Some(UiEvent::VodOpened { stream_id, result })
            }),
            Request::GetSilentParts {
                stream_id, from_ms, ..
            } => Self::event(move |answer| {
                // Without them the bar only lacks the rest of its marks.
                let found = read!(answer, SilentParts).ok()?;
                Some(UiEvent::SilentParts {
                    stream_id,
                    from_ms,
                    found,
                })
            }),
            Request::GetPastChat { stream_id, .. } => Self::event(move |answer| {
                let room = read!(answer, PastChat).ok().flatten();
                Some(UiEvent::PastChat { stream_id, room })
            }),
            Request::GetUserCard { channel, ref login } => {
                let login = login.clone();
                Self::event(move |answer| {
                    let result = match answer {
                        Err(RpcError::NotFound) => Err("Twitch has nobody by this name".to_owned()),
                        answer => read!(answer, UserCard),
                    };
                    Some(UiEvent::UserCard {
                        channel,
                        login,
                        result,
                    })
                })
            }
            Request::SearchChat(ref query) => {
                let query = query.clone();
                Self::event(move |answer| {
                    let result = read!(answer, ChatFound);
                    Some(UiEvent::ChatFound { query, result })
                })
            }
            // A file that is gone or broken is not one to try again, so the
            // answer counts.
            Request::StreamOpen { ref key, .. } if is_past(key.origin) => {
                let key = key.clone();
                Self::event(move |answer| match answer {
                    Ok(Response::StreamStarted(started)) => Some(UiEvent::Started {
                        key,
                        started: Ok(started),
                    }),
                    Ok(_) | Err(RpcError::Disconnected) => None,
                    Err(error) => Some(UiEvent::Unplayable {
                        key,
                        reason: error.to_string(),
                    }),
                })
            }
            // Goes the same way as the open, or it could overtake it.
            Request::StreamClose { ref key } if is_past(key.origin) => Self::event(|_| None),
            Request::StreamSeek { ref key, .. } => {
                let key = key.clone();
                Self::event(move |answer| {
                    let started = read!(answer, StreamStarted);
                    Some(UiEvent::Started { key, started })
                })
            }
            Request::StreamQuality { .. } => Self::refusal(|error| error_line(error.to_string())),
            Request::RecordOnce { channel, .. } => Self::event(move |answer| {
                let refused = answer.err().map(|error| error.to_string());
                Some(UiEvent::RecordAnswered { channel, refused })
            }),
            Request::DeleteRecording { .. } => {
                Self::refusal(|error| UiEvent::NotDeleted(error.to_string()))
            }
            // The window shows the message already, so it has to know which one
            // did not go out.
            Request::ChatSend { channel, nonce, .. } => {
                Self::refusal(move |error| UiEvent::ChatUnsent {
                    channel,
                    nonce,
                    error,
                })
            }
            // A refused chat action shows as a notice at the message box.
            Request::ChatPin { channel, .. }
            | Request::ChatPinSetDuration { channel, .. }
            | Request::ChatUnpin { channel }
            | Request::ChatFollowThread { channel, .. }
            | Request::PollVote { channel, .. }
            | Request::RaidJoin { channel, .. }
            | Request::PredictionPlaceBet { channel, .. } => Self::refusal(move |error| {
                UiEvent::Update(Box::new(Update::ChatNotice {
                    channel,
                    message: error.to_string(),
                }))
            }),
            _ => Self::Unread,
        }
    }

    fn event(tell: impl FnOnce(Answer) -> Option<UiEvent> + 'static) -> Self {
        Self::Event(Box::new(tell))
    }

    /// For a request of which only the failure is news.
    fn refusal(tell: impl FnOnce(RpcError) -> UiEvent + 'static) -> Self {
        Self::event(|answer| answer.err().map(tell))
    }
}

/// What the window hears of a request that has no connection to go to.
///
/// Nothing is kept for later. By the time a daemon is back the person has moved
/// on, and it may be another daemon: a chat message, a bet or a recording must
/// not happen then.
pub(super) fn refuse(request: &Request) -> Option<UiEvent> {
    if asked_again(request) {
        return None;
    }
    match Reply::to(request) {
        Reply::Unread => Some(error_line(OFFLINE.to_owned())),
        Reply::Event(tell) => tell(Err(RpcError::Failed(OFFLINE.to_owned()))),
    }
}

/// Whether the window sends this on its own, and again once it is connected.
const fn asked_again(request: &Request) -> bool {
    matches!(
        request,
        Request::ChatSetRooms { .. }
            | Request::GetChatEmotes { .. }
            | Request::LeaveChannel(_)
            | Request::GetRecordings
            | Request::StreamOpen { .. }
            | Request::StreamUpdate { .. }
            | Request::StreamQuality { .. }
            | Request::StreamClose { .. }
    )
}

const fn is_past(origin: Origin) -> bool {
    matches!(origin, Origin::Recording | Origin::Vod)
}

/// Shows one failure in the window's error line.
pub(super) fn error_line(message: String) -> UiEvent {
    UiEvent::Update(Box::new(Update::Error(Some(message))))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use siphon_shared::riffle::PlaybackPosition;
    use siphon_shared::riffle::SendAs;
    use siphon_shared::riffle::StreamKey;
    use siphon_shared::riffle::StreamStarted;

    use super::*;

    fn answered(request: &Request, answer: Answer) -> Option<UiEvent> {
        match Reply::to(request) {
            Reply::Unread => panic!("nobody waits for {request:?}"),
            Reply::Event(tell) => tell(answer),
        }
    }

    fn failed() -> Answer {
        Err(RpcError::Failed("no".to_owned()))
    }

    #[test]
    fn a_query_is_always_answered() {
        let request = Request::GetVods { channel: 7 };
        assert!(matches!(
            answered(&request, Ok(Response::Vods(Vec::new()))),
            Some(UiEvent::Vods {
                channel: 7,
                result: Ok(_)
            })
        ));
        for answer in [Ok(Response::Ack), failed(), Err(RpcError::Disconnected)] {
            assert!(matches!(
                answered(&request, answer),
                Some(UiEvent::Vods {
                    channel: 7,
                    result: Err(_)
                })
            ));
        }
        assert!(matches!(
            refuse(&request),
            Some(UiEvent::Vods { result: Err(reason), .. }) if reason == OFFLINE
        ));
    }

    /// A chat action shows at the message box, and a sent message by its nonce.
    #[test]
    fn a_refusal_shows_where_it_was_asked() {
        let unpin = Request::ChatUnpin { channel: 7 };
        assert!(answered(&unpin, Ok(Response::Ack)).is_none());
        for event in [answered(&unpin, failed()), refuse(&unpin)] {
            let Some(UiEvent::Update(update)) = event else {
                panic!("no update");
            };
            assert!(matches!(*update, Update::ChatNotice { channel: 7, .. }));
        }

        let send = Request::ChatSend {
            channel: 7,
            nonce: 5,
            text: "hello".to_owned(),
            how: SendAs::Chat { reply_to: None },
        };
        assert!(answered(&send, Ok(Response::Ack)).is_none());
        assert!(matches!(
            answered(&send, failed()),
            Some(UiEvent::ChatUnsent { nonce: 5, .. })
        ));
    }

    /// A past broadcast is opened and closed on the same way, so neither overtakes
    /// the other. A live one is only sent.
    #[test]
    fn a_past_broadcast_is_closed_the_way_it_was_opened() {
        let live = StreamKey::new(7, None);
        let past = StreamKey {
            origin: Origin::Vod,
            stream_id: NonZeroU64::new(3),
            ..live.clone()
        };
        let close = Request::StreamClose { key: past };
        assert!(answered(&close, failed()).is_none());
        assert!(matches!(
            Reply::to(&Request::StreamClose { key: live }),
            Reply::Unread
        ));
    }

    #[test]
    fn a_seek_tells_where_it_starts_or_why_not() {
        let seek = Request::StreamSeek {
            key: StreamKey::new(7, None),
            target: PlaybackPosition::Live,
        };
        let started = StreamStarted {
            start_pts_ms: 1,
            start_sequence: 2,
            trimmed: false,
        };
        assert!(matches!(
            answered(&seek, Ok(Response::StreamStarted(started))),
            Some(UiEvent::Started { started: Ok(told), .. }) if told == started
        ));
        assert!(matches!(
            answered(&seek, failed()),
            Some(UiEvent::Started { started: Err(reason), .. }) if reason == "no"
        ));
        assert!(matches!(
            refuse(&seek),
            Some(UiEvent::Started { started: Err(reason), .. }) if reason == OFFLINE
        ));
    }

    /// The window shows the recording as running before it is.
    #[test]
    fn a_recording_that_cannot_start_is_told() {
        let record = Request::RecordOnce {
            channel: 7,
            quality: None,
        };
        assert!(matches!(
            answered(&record, Ok(Response::Ack)),
            Some(UiEvent::RecordAnswered {
                channel: 7,
                refused: None
            })
        ));
        for event in [answered(&record, failed()), refuse(&record)] {
            assert!(matches!(
                event,
                Some(UiEvent::RecordAnswered {
                    channel: 7,
                    refused: Some(_)
                })
            ));
        }
    }

    /// The window shows the recording as gone, so it has to know that it is not.
    #[test]
    fn a_recording_that_stays_is_told() {
        let delete = Request::DeleteRecording {
            key: StreamKey::new(7, None),
        };
        assert!(answered(&delete, Ok(Response::Ack)).is_none());
        for event in [answered(&delete, failed()), refuse(&delete)] {
            assert!(matches!(event, Some(UiEvent::NotDeleted(_))));
        }
    }

    /// What the window asks again by itself is not worth a message.
    #[test]
    fn only_what_a_person_did_is_refused_aloud() {
        assert!(refuse(&Request::ChatSetRooms(vec![7])).is_none());
        assert!(refuse(&Request::GetRecordings).is_none());
        let Some(UiEvent::Update(update)) = refuse(&Request::ClaimPoints { channel: 7 }) else {
            panic!("no error");
        };
        assert!(matches!(*update, Update::Error(Some(reason)) if reason == OFFLINE));
    }
}
