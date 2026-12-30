//! Every GraphQL request goes through here: Twitch's, signed in or not, and
//! 7TV's.
//!
//! Twitch's own operations are named by the hash its page sends. Siphon writes
//! one itself only where that saves round trips, or where Twitch has no hash
//! for it.

use std::time::Duration;

use serde::Serialize;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;
use thiserror::Error;

use crate::app::App;
use crate::constants;
use crate::constants::MAX_JSON;
use crate::http::Client;
use crate::http::Replay;
use crate::http::StatusCode;

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum GqlError {
    #[error("http: {0}")]
    Http(#[from] crate::http::Error),
    #[error("json: {0}")]
    Json(#[from] sonic_rs::Error),
    #[error("gql returned status {0}")]
    Status(StatusCode),
    #[error("request timed out")]
    Timeout,
    /// Answered with `errors`: the query was refused, or its hash is unknown.
    #[error("gql refused the query: {0}")]
    Refused(String),
    #[error("gql answered without data")]
    NoData,
}

impl GqlError {
    /// Whether the answer was lost, or cannot be read. The request may still
    /// have been carried out.
    #[must_use]
    pub const fn unanswered(&self) -> bool {
        matches!(self, Self::Http(_) | Self::Json(_) | Self::Timeout)
    }

    /// What went wrong with `what`, as a sentence.
    #[must_use]
    pub fn about(&self, what: &str) -> String {
        match self {
            Self::Status(status) => format!("{what} returned {status}"),
            Self::Refused(reason) => format!("{what} was refused: {reason}"),
            Self::NoData => format!("{what} answered without data"),
            Self::Http(_) | Self::Json(_) | Self::Timeout => format!("{what}: {self}"),
        }
    }
}

/// One operation, and how it is told to the server.
pub struct Operation {
    name: &'static str,
    document: Document,
}

enum Document {
    /// The hash Twitch knows its own operation by.
    Hash(&'static str),
    /// The query itself. It can hold several operations; the name picks one.
    Text(&'static str),
}

impl Operation {
    /// One of Twitch's own. A hash that is not one is refused at compile time:
    /// Twitch would only say so once somebody uses it.
    pub const fn new(name: &'static str, hash: &'static str) -> Self {
        assert!(is_sha256_hex(hash));
        Self {
            name,
            document: Document::Hash(hash),
        }
    }

    /// One that Siphon writes out.
    pub const fn written(name: &'static str, text: &'static str) -> Self {
        Self {
            name,
            document: Document::Text(text),
        }
    }

    pub fn body(&self, variables: &Value) -> Value {
        match self.document {
            Document::Hash(hash) => json!({
                "operationName": self.name,
                "variables": variables,
                "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
            }),
            Document::Text(text) => json!({
                "operationName": self.name,
                "variables": variables,
                "query": text,
            }),
        }
    }
}

const fn is_sha256_hex(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !matches!(bytes[index], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        index += 1;
    }
    bytes.len() == 64
}

/// The credentials of one job: the TV login, which every signed-in request uses.
#[derive(Clone)]
pub struct Auth {
    access: String,
    device_id: u128,
    session_id: u128,
}

/// Posts one body, or an array of them, and returns the raw answer. No error
/// repeats a header or the body, which can hold secrets.
pub async fn post(
    client: &Client,
    url: &str,
    headers: &[(&str, &str)],
    body: &(impl Serialize + ?Sized),
    limit: usize,
    replay: Replay,
) -> Result<Vec<u8>, GqlError> {
    let body = sonic_rs::to_vec(body)?;
    let request = client.post_with(url, "application/json", &body, headers, replay);
    let mut response = crate::http::timeout(TIMEOUT, request)
        .await
        .map_err(|_| GqlError::Timeout)??;
    if !response.status.is_success() {
        return Err(GqlError::Status(response.status));
    }
    let answer = crate::http::timeout(TIMEOUT, response.body.read_to_end(limit));
    Ok(answer.await.map_err(|_| GqlError::Timeout)??)
}

/// One signed-out read as the web client, or as `client_id`.
pub async fn post_signed_out(
    client: &Client,
    client_id: Option<&str>,
    body: &Value,
) -> Result<Vec<u8>, GqlError> {
    let headers = [(
        "Client-ID",
        client_id.unwrap_or(constants::DEFAULT_CLIENT_ID),
    )];
    let url = constants::gql_endpoint();
    post(client, url, &headers, body, MAX_JSON, Replay::Safe).await
}

/// Runs one read, signed out without `auth`, and returns Twitch's whole answer:
/// it can refuse one part and answer the others.
pub async fn ask(client: &Client, auth: Option<&Auth>, body: &Value) -> Result<Value, GqlError> {
    let answer = match auth {
        Some(auth) => auth.post(client, body, MAX_JSON, Replay::Safe).await?,
        None => post_signed_out(client, None, body).await?,
    };
    Ok(sonic_rs::from_slice(&answer)?)
}

/// The `data` of one answer. Twitch reports a query it refused, or a hash it does
/// not know, as a 200 with `errors`; reading on would take the missing fields for
/// zeros and empty lists.
pub fn answer_data(answer: &Value) -> Result<Value, GqlError> {
    if let Some(error) = answer["errors"].as_array().and_then(|list| list.first()) {
        let message = error["message"].as_str().unwrap_or("no reason given");
        return Err(GqlError::Refused(message.to_owned()));
    }
    let data = &answer["data"];
    if data.is_object() {
        Ok(data.clone())
    } else {
        Err(GqlError::NoData)
    }
}

impl Auth {
    async fn post(
        &self,
        client: &Client,
        body: &(impl Serialize + ?Sized),
        limit: usize,
        replay: Replay,
    ) -> Result<Vec<u8>, GqlError> {
        let authorization = format!("OAuth {}", self.access);
        let device_id = format!("{:032x}", self.device_id);
        let session_id = format!("{:032x}", self.session_id);
        let headers = [
            ("Client-Id", constants::TV_CLIENT_ID),
            ("Authorization", &authorization),
            ("X-Device-Id", &device_id),
            ("User-Agent", constants::TV_USER_AGENT),
            ("Client-Session-Id", &session_id),
        ];
        let url = constants::gql_endpoint();
        post(client, url, &headers, body, limit, replay).await
    }

    /// Runs a query and returns its data. `what` names it in an error.
    pub async fn read(&self, client: &Client, what: &str, body: &Value) -> Result<Value, String> {
        let answer = ask(client, Some(self), body).await;
        answer
            .and_then(|answer| answer_data(&answer))
            .map_err(|error| error.about(what))
    }

    /// Runs several queries in one request and returns the data of each, in
    /// order. One that fails fails them all.
    pub async fn read_all<const N: usize>(
        &self,
        client: &Client,
        queries: [(&str, Value); N],
    ) -> Result<[Value; N], String> {
        let names = queries.each_ref().map(|(what, _)| *what);
        let bodies = queries.map(|(_, body)| body);
        let read = async {
            let answer = self
                .post(client, bodies.as_slice(), N * MAX_JSON, Replay::Safe)
                .await?;
            Ok::<_, GqlError>(sonic_rs::from_slice::<Vec<Value>>(&answer)?)
        };
        let answers = read.await.map_err(|error| error.about(&names.join(", ")))?;
        batch_data(names, &answers)
    }

    /// Runs a mutation and returns its data. It is never sent twice, so an
    /// answer that is lost says nothing about whether it was carried out.
    pub async fn change(&self, client: &Client, body: &Value) -> Result<Value, GqlError> {
        let answer = self.post(client, body, MAX_JSON, Replay::Never).await?;
        answer_data(&sonic_rs::from_slice(&answer)?)
    }
}

fn batch_data<const N: usize>(names: [&str; N], answers: &[Value]) -> Result<[Value; N], String> {
    let data = names
        .iter()
        .enumerate()
        .map(|(index, what)| {
            let answer = answers.get(index).ok_or(GqlError::NoData);
            answer
                .and_then(answer_data)
                .map_err(|error| error.about(what))
        })
        .collect::<Result<Vec<Value>, String>>()?;
    data.try_into()
        .map_err(|_| "Twitch answered another number of queries".to_owned())
}

impl App {
    /// `None` while nobody is signed in.
    pub(crate) fn auth(&mut self) -> Option<Auth> {
        if !self.watchpoints_ready() {
            return None;
        }
        Some(Auth {
            access: self.login_state.access.clone()?,
            device_id: self.ensure_device_id(),
            session_id: self.ensure_session_id(),
        })
    }

    /// What a request about one channel needs: its login and the credentials.
    pub(crate) fn channel_auth(&mut self, channel: u64) -> Option<(String, Auth)> {
        let login = self.channels_state.by_id.get(&channel)?.login.clone();
        Some((login, self.auth()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Value {
        sonic_rs::from_str(text).expect("json")
    }

    /// A hash Twitch dropped, or any other refused query, is a 200.
    #[test]
    fn a_refused_query_is_not_an_empty_answer() {
        let answer = |text: &str| answer_data(&value(text)).map(|_| ());
        assert!(answer(r#"{"data":{"ok":1}}"#).is_ok());
        assert!(answer(r#"{"data":null}"#).is_err());
        assert!(answer("null").is_err());
        let error = answer(r#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#).unwrap_err();
        assert!(!error.unanswered());
        assert_eq!(
            error.about("the read"),
            "the read was refused: PersistedQueryNotFound"
        );
    }

    #[test]
    fn a_batch_names_the_query_that_failed() {
        let good = value(r#"{"data":{"ok":1}}"#);
        let bad = value(r#"{"errors":[{"message":"no"}]}"#);
        let both = batch_data(["one", "two"], &[good.clone(), good.clone()]).expect("both");
        assert_eq!(both[1]["ok"].as_u64(), Some(1));
        let error = |answers: &[Value]| batch_data(["one", "two"], answers).unwrap_err();
        assert_eq!(error(&[good.clone(), bad]), "two was refused: no");
        assert_eq!(error(&[good]), "two answered without data");
    }

    #[test]
    fn an_operation_goes_by_its_hash_or_its_text() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let body = Operation::new("Known", hash).body(&json!({ "a": 1 }));
        assert_eq!(
            body["extensions"]["persistedQuery"]["sha256Hash"].as_str(),
            Some(hash)
        );
        assert!(body["query"].is_null());
        let body = Operation::written("Own", "query Own { a }").body(&json!({}));
        assert_eq!(body["operationName"].as_str(), Some("Own"));
        assert_eq!(body["query"].as_str(), Some("query Own { a }"));
    }
}
