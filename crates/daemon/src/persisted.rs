//! Twitch's own operations, named by the hash its page sends, for the
//! signed-in account.

use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::http::Client;
use crate::http::Replay;
use crate::watchpoints::answer_data;
use crate::watchpoints::is_sha256_hex;
use crate::watchpoints::post_authed;

/// One operation: its name and the hash Twitch knows it by.
pub struct Operation {
    name: &'static str,
    hash: &'static str,
}

impl Operation {
    /// A hash that is not one is refused at compile time: Twitch would only
    /// say so once somebody uses it.
    pub const fn new(name: &'static str, hash: &'static str) -> Self {
        assert!(is_sha256_hex(hash));
        Self { name, hash }
    }

    pub fn body(&self, variables: &Value) -> Value {
        json!({
            "operationName": self.name,
            "variables": variables,
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": self.hash } },
        })
    }
}

/// The credentials of one job.
pub struct Auth {
    access: String,
    device_id: u128,
    session_id: u128,
}

impl Auth {
    pub async fn post(
        &self,
        client: &Client,
        body: &Value,
        replay: Replay,
    ) -> Result<(u16, Value), String> {
        post_authed(
            client,
            &self.access,
            self.device_id,
            self.session_id,
            body,
            replay,
        )
        .await
    }

    /// Runs a query and returns its data. `what` names it in an error.
    pub async fn read(
        &self,
        client: &Client,
        what: &str,
        operation: &Operation,
        variables: &Value,
    ) -> Result<Value, String> {
        let (status, value) = self
            .post(client, &operation.body(variables), Replay::Safe)
            .await?;
        answer_data(what, status, &value).cloned()
    }
}

impl App {
    /// `None` while nobody is signed in.
    pub(crate) fn auth(&mut self) -> Option<Auth> {
        let (access, device_id, session_id) = self.authed_parts()?;
        Some(Auth {
            access,
            device_id,
            session_id,
        })
    }

    /// What a request about one channel needs: its login and the credentials.
    pub(crate) fn channel_auth(&mut self, channel: u64) -> Option<(String, Auth)> {
        let login = self.channels_state.by_id.get(&channel)?.login.clone();
        Some((login, self.auth()?))
    }
}
