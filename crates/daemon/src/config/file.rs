//! What `config.json` looks like, in this version's form and every older one.
//!
//! Nothing outside this module sees a form of the file: it turns into a
//! [`Stored`] on the way in and is made from one on the way out.

use serde::Deserialize;
use serde::Serialize;
use siphon_shared::riffle::Account;
use siphon_shared::riffle::Channel;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::DEBUG_ID;
use siphon_shared::riffle::Network;
use siphon_shared::riffle::Priorities;
use siphon_shared::riffle::RecordingRules;

use super::Private;
use super::Stored;
use super::default_record_dir;
use super::generate_device_id;
use super::record_dir_named;
use crate::watchpoints::WatchpointsState;

/// The `recordDir` field as a file states it, in the three forms it can
/// take: never written (a file that predates the default), an explicit
/// disable (`"recordDir": null`, which must not silently re-enable the
/// default on the next load), or a path.
#[derive(Debug, Default, Serialize)]
#[serde(untagged)]
enum RecordDir {
    #[default]
    Absent,
    Disabled,
    Path(String),
}

impl<'de> Deserialize<'de> for RecordDir {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)
            .map(|value| value.map_or(Self::Disabled, Self::Path))
    }
}

impl RecordDir {
    /// A stored path wins, an explicit null (or an empty string from a
    /// hand-edited file) stays disabled, and a file that never had the field
    /// gets the resolved default.
    fn resolve(self) -> Option<String> {
        match self {
            // Builds with the debug id used to record into Siphon's own folder.
            // Two daemons in one folder write to the same recordings, and each
            // deletes what is past its own keep time.
            Self::Path(dir) if DEBUG_ID && record_dir_named("Siphon").as_ref() == Some(&dir) => {
                default_record_dir()
            }
            Self::Path(dir) if !dir.trim().is_empty() => Some(dir),
            Self::Path(_) | Self::Disabled => None,
            Self::Absent => default_record_dir(),
        }
    }
}

/// A 128-bit id. A JSON number is not safe past 64 bits, so it is written as
/// zero-padded hex; a small one may have been written as a number.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Id {
    Hex(String),
    Number(u64),
}

impl Id {
    fn new(id: u128) -> Self {
        Self::Hex(format!("{id:032x}"))
    }

    /// `None` for text that is no id. Neither of the two ids is worth the whole
    /// config: a device id is made anew, and the picture is fetched again.
    fn get(&self) -> Option<u128> {
        match self {
            Self::Number(id) => Some(u128::from(*id)),
            Self::Hex(text) => {
                let text = text.trim();
                u128::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).ok()
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredAccount {
    login: String,
    user_id: u64,
    avatar: Option<Id>,
}

/// The file. Every field is optional so a missing one can be told apart from an
/// empty list (a cleared filter list is data).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct File {
    version: Option<u64>,
    channels: Option<Vec<Channel>>,
    record_dir: RecordDir,
    record_dual_format: Option<bool>,
    recording: Option<RecordingRules>,
    priorities: Option<Priorities>,
    chat_third_party_emotes: Option<bool>,
    save_chat: Option<bool>,
    account: Option<StoredAccount>,
    network: Option<Network>,
    device_id: Option<Id>,
    watchpoints: Option<WatchpointsState>,
    watchpoints_active: Option<bool>,
    claim_drops: Option<bool>,
}

impl File {
    /// The schema the file was written in; 0 before files said.
    pub fn version(&self) -> u64 {
        self.version.unwrap_or(0)
    }

    /// What the file stands for. A missing field takes its default, and
    /// one that is gone is ignored.
    pub fn into_stored(self) -> Stored {
        let mut watchpoints = self.watchpoints.unwrap_or_default();
        for attempt in &mut watchpoints.attempts {
            // Older files wrote `0` for "never".
            for at in [
                &mut attempt.rest_until_ms,
                &mut attempt.last_event_ms,
                &mut attempt.last_achieved_ms,
            ] {
                at.take_if(|at| *at == 0);
            }
        }
        let config = Config {
            version: Config::VERSION,
            channels: self.channels.unwrap_or_default(),
            record_dir: self.record_dir.resolve(),
            record_dual_format: self.record_dual_format.unwrap_or(false),
            recording: self.recording.unwrap_or_default(),
            priorities: self.priorities.unwrap_or_default(),
            chat_third_party_emotes: self.chat_third_party_emotes.unwrap_or(true),
            save_chat: self.save_chat.unwrap_or(true),
            account: self.account.map(|account| Account {
                login: account.login,
                user_id: account.user_id,
                avatar: account.avatar.as_ref().and_then(Id::get),
            }),
            network: self.network.unwrap_or_default(),
            watchpoints_active: self.watchpoints_active.unwrap_or(true),
            claim_drops: self.claim_drops.unwrap_or(true),
        };
        let device_id = self.device_id.as_ref().and_then(Id::get);
        let private = Private {
            device_id: Some(device_id.unwrap_or_else(generate_device_id)),
            watchpoints,
        };
        Stored { config, private }
    }
}

impl From<Stored> for File {
    fn from(Stored { config, private }: Stored) -> Self {
        Self {
            version: Some(config.version),
            channels: Some(config.channels),
            record_dir: config
                .record_dir
                .map_or(RecordDir::Disabled, RecordDir::Path),
            record_dual_format: Some(config.record_dual_format),
            recording: Some(config.recording),
            priorities: Some(config.priorities),
            chat_third_party_emotes: Some(config.chat_third_party_emotes),
            save_chat: Some(config.save_chat),
            account: config.account.map(|account| StoredAccount {
                login: account.login,
                user_id: account.user_id,
                avatar: account.avatar.map(Id::new),
            }),
            network: Some(config.network),
            device_id: private.device_id.map(Id::new),
            watchpoints: Some(private.watchpoints),
            watchpoints_active: Some(config.watchpoints_active),
            claim_drops: Some(config.claim_drops),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVATAR: u128 = 0x4d66_c2cf_3c53_83c8_341a_f79f_3052_9c3a;

    fn stored(json: &str) -> Stored {
        sonic_rs::from_str::<File>(json)
            .expect("parses")
            .into_stored()
    }

    #[test]
    fn ids_are_read_as_hex_or_a_number() {
        for (avatar, expected) in [
            (r#""4d66c2cf3c5383c8341af79f30529c3a""#, Some(AVATAR)),
            (r#""0x4d66c2cf3c5383c8341af79f30529c3a""#, Some(AVATAR)),
            ("12345", Some(12345)),
            (r#""no id""#, None),
            ("null", None),
        ] {
            let Stored { config, private } = stored(&format!(
                r#"{{"account":{{"login":"alice","userId":7,"avatar":{avatar}}},"deviceId":"ff"}}"#
            ));
            assert_eq!(config.account.expect("account").avatar, expected);
            assert_eq!(private.device_id, Some(255));
        }
    }

    #[test]
    fn a_zero_streak_time_is_read_as_none() {
        let stored = stored(
            r#"{"watchpoints":{"attempts":[
                {"channelId":7,"restUntilMs":0,"lastEventMs":123,"lastAchievedMs":0}]}}"#,
        );
        let attempt = &stored.private.watchpoints.attempts[0];
        assert_eq!(attempt.rest_until_ms, None);
        assert_eq!(attempt.last_event_ms, Some(123));
        assert_eq!(attempt.last_achieved_ms, None);
    }

    /// An installed older Siphon has to be able to read what this one writes.
    #[test]
    fn the_file_keeps_its_spelling() {
        let mut stored = stored("{}");
        stored.config.record_dir = None;
        stored.private.device_id = Some(255);
        stored.config.account = Some(Account {
            login: "alice".to_owned(),
            user_id: 7,
            avatar: Some(AVATAR),
        });
        let json = sonic_rs::to_string(&File::from(stored)).expect("serializes");
        for field in [
            r#""version":9"#,
            r#""recordDir":null"#,
            r#""deviceId":"000000000000000000000000000000ff""#,
            r#""account":{"login":"alice","userId":7,"avatar":"4d66c2cf3c5383c8341af79f30529c3a"}"#,
        ] {
            assert!(json.contains(field), "{field} in {json}");
        }
    }
}
