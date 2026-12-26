//! The Twitch tokens on disk: `auth.json` in the state directory. One file
//! holds every credential the daemon can hold:
//!
//! - `token`: the Twitch website's session bearer, sent as `OAuth <token>`.
//!   Long-lived, no refresh path. Only the ad-hoc `record` command uses it, for
//!   its playback token; the daemon merely carries it along.
//! - `tvAccess`: the TV device-flow access token, which is what the daemon signs
//!   in with everywhere (`notes/points-and-drops.md`). Long-lived (`expires_in`
//!   0 at validate), so startup validates and reuses it.
//! - `tvRefresh`: the TV device-flow refresh token, added in schema v2 and
//!   absent in every v1 file. It is spent only when Twitch rejects the access
//!   token.
//!
//! The login and user id that go with the web token are cached in
//! `config.json` (`account`) because they are not secret and a few queries
//! need the id.
//!
//! On Windows each value is wrapped with DPAPI individually (under the one
//! file-wide `protection` flag), so a copy of the file taken to another
//! machine is inert, and one unreadable blob degrades only its own
//! credential to "absent". The v1 to v2 migration is additive: v1 files
//! parse as v2 with `tvRefresh` absent, and the next save of either
//! credential rewrites the file at v2.

use std::path::Path;
use std::path::PathBuf;

use compio::io::AsyncWriteAtExt as _;
use serde::Deserialize;
use serde::Serialize;

use crate::config::APP_ID;
use crate::constants::TV_CLIENT_ID;
use crate::utils::base64_decode;
use crate::utils::base64_encode;
use crate::utils::query_string;

/// The file under the state directory.
pub const FILE: &str = "auth.json";

/// Current on-disk schema. v1 held only `token`; v2 adds `tvRefresh`.
/// The migration is additive (the new field defaults absent on read), so a
/// v1 file loads as v2 and is rewritten at v2 on the next save.
const VERSION: u64 = 2;

/// How the credentials are wrapped in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Protection {
    /// Base64 of a `CryptProtectData` blob.
    Dpapi,
    /// The value itself, in a file the platform keeps at 0600.
    None,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    version: u64,
    protection: Protection,
    /// The web session token. Empty in a TV-only file this build wrote.
    token: String,
    /// The TV device-flow refresh token (v2). Wrapped independently of
    /// `token` under the same file-wide `protection`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tv_refresh: Option<String>,
    /// The TV device-flow access token. Wrapped like `tv_refresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tv_access: Option<String>,
}

/// Every credential in the file, each `None` when there is no usable one.
#[derive(Debug, Default)]
struct Tokens {
    web: Option<String>,
    tv_refresh: Option<String>,
    tv_access: Option<String>,
}

/// Where the token lives: per-machine state, never a roaming config directory.
#[must_use]
pub fn path() -> PathBuf {
    siphon_shared::riffle::state_dir(APP_ID).join(FILE)
}

/// The credentials in what a read of the file gave.
///
/// Missing, unreadable, unparseable, or newer than this build are the same
/// answer for all of them: ask for new credentials. A blob DPAPI refuses loses
/// only its own credential. The daemon still starts and serves everything
/// that does not need Twitch.
fn unseal(read: Result<Option<Stored>, siphon_shared::store::StoreError>) -> Tokens {
    let stored = match read {
        Ok(Some(stored)) => stored,
        Ok(None) => return Tokens::default(),
        Err(error) => {
            tracing::info!(target: "auth", "no token: {error}");
            return Tokens::default();
        }
    };
    if stored.version > VERSION {
        tracing::info!(target: "auth", "ignoring token file version {}", stored.version);
        return Tokens::default();
    }
    // DPAPI is a synchronous Win32 call with no async form, but it is
    // microseconds on a few hundred bytes, unlike the file IO around it.
    let open = |value| unwrap(stored.protection, value);
    Tokens {
        web: open(stored.token),
        tv_refresh: stored.tv_refresh.and_then(open),
        tv_access: stored.tv_access.and_then(open),
    }
}

async fn load() -> Tokens {
    unseal(siphon_shared::store::read_async(&path()).await)
}

fn unwrap(protection: Protection, value: String) -> Option<String> {
    let token = match protection {
        Protection::None => value,
        Protection::Dpapi => base64_decode(&value)
            .ok_or(StoreError::Undecodable)
            .and_then(|blob| unprotect(&blob))
            .and_then(|bytes| String::from_utf8(bytes).map_err(|_| StoreError::Undecodable))
            .inspect_err(|error| {
                tracing::info!(target: "auth", "a stored credential cannot be read: {error}");
            })
            .ok()?,
    };
    (!token.trim().is_empty()).then_some(token)
}

/// Both TV credentials in one read (access first): the startup seed
/// reads the file once and the app owns the pair from there. Synchronous
/// because it runs before the reactor does.
#[must_use]
pub fn load_tv() -> (Option<String>, Option<String>) {
    let tokens = unseal(siphon_shared::store::read(&path()));
    (tokens.tv_access, tokens.tv_refresh)
}

/// The file's form of `tokens`. An absent web token is stored as an empty field.
///
/// The whole file has one `protection`, so either every value is wrapped or none
/// is: one that could not be is reason enough to wrap nothing.
fn seal(tokens: &Tokens) -> Stored {
    let wrap = |value: &Option<String>| {
        value
            .as_deref()
            .map(|value| protect(value.as_bytes()).map(|blob| base64_encode(&blob)))
            .transpose()
    };
    let wrapped = || {
        std::io::Result::Ok(Stored {
            version: VERSION,
            protection: Protection::Dpapi,
            token: wrap(&tokens.web)?.unwrap_or_default(),
            tv_refresh: wrap(&tokens.tv_refresh)?,
            tv_access: wrap(&tokens.tv_access)?,
        })
    };
    wrapped().unwrap_or_else(|error| {
        tracing::info!(target: "auth", "storing the credentials unwrapped: {error}");
        Stored {
            version: VERSION,
            protection: Protection::None,
            token: tokens.web.clone().unwrap_or_default(),
            tv_refresh: tokens.tv_refresh.clone(),
            tv_access: tokens.tv_access.clone(),
        }
    })
}

/// Replaces the file. A failure is returned so the caller can say so; a daemon
/// that cannot write a credential still runs with the one it was given.
async fn save(tokens: &Tokens) -> Result<(), StoreError> {
    let path = path();
    let json = siphon_shared::store::to_json(&seal(tokens))?;
    write_private(&path, json.into_bytes()).await?;
    tracing::info!(target: "auth", "stored credentials at {}", path.display());
    Ok(())
}

/// Writes a file only its owner can read, through a temporary name so a reader
/// never sees half of it.
///
/// The temporary file is created with those permissions: narrowing them
/// afterwards would leave the tokens readable until then, or for good after a
/// crash in between. Windows has no mode bits to narrow; the tokens are wrapped
/// with DPAPI there and the profile's ACLs are the outer layer.
async fn write_private(path: &Path, bytes: Vec<u8>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        compio::fs::create_dir_all(parent).await?;
    }
    let temporary = path.with_extension("json.tmp");
    // A leftover from a crash would keep the mode it was created with.
    match compio::fs::remove_file(&temporary).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut options = compio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary).await?;
    file.write_all_at(bytes, 0).await.0?;
    file.close().await?;
    compio::fs::rename(&temporary, path).await
}

/// `None` for a token that is only whitespace.
fn usable(token: &str) -> Option<String> {
    (!token.trim().is_empty()).then(|| token.to_owned())
}

/// Writes both halves of a TV enrollment at once, preserving the web
/// session token. An empty refresh token stores no refresh credential.
pub async fn save_tv(access: &str, refresh: &str) -> Result<(), StoreError> {
    save(&Tokens {
        web: load().await.web,
        tv_refresh: usable(refresh),
        tv_access: usable(access),
    })
    .await
}

/// Writes the TV access token, preserving the others.
pub async fn save_tv_access(access: &str) -> Result<(), StoreError> {
    save(&Tokens {
        tv_access: usable(access),
        ..load().await
    })
    .await
}

/// Clears both TV credentials, preserving the web session token. Only for
/// a credential Twitch itself definitively rejected — clearing on a
/// transient or client-configuration failure would destroy a login a
/// relaunch could still have reused.
pub async fn clear_tv() -> Result<(), StoreError> {
    save(&Tokens {
        web: load().await.web,
        ..Tokens::default()
    })
    .await
}

/// Clears every stored credential: logout. The file stays, holding none.
pub async fn clear() -> Result<(), StoreError> {
    save(&Tokens::default()).await
}

/// The token an ad-hoc `record` run should use: the flag wins and is written to
/// the store, so a later run does not need it; otherwise the file is the source.
///
/// Only that subcommand has the flag. `daemon` never takes a token on the
/// command line, because a startup entry would carry it.
pub async fn resolve(flag: Option<String>) -> Option<String> {
    let stored = load().await;
    let Some(token) = flag.as_deref().map(str::trim).and_then(usable) else {
        return stored.web;
    };
    let tokens = Tokens {
        web: Some(token.clone()),
        ..stored
    };
    if let Err(error) = save(&tokens).await {
        tracing::info!(target: "auth", "could not persist the token: {error}");
    }
    Some(token)
}

/// Why Twitch's OAuth endpoints did not vouch for, or renew, a token. The
/// difference decides whether a stored login survives, so it is never guessed
/// from the text of a transport error.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    /// Twitch answered that this very token is not valid.
    #[error("{0}")]
    Dead(String),
    /// Twitch refused for another reason, such as a client-configuration answer.
    #[error("{0}")]
    Refused(String),
    /// No usable answer: a transport failure or a server error.
    #[error("{0}")]
    Unanswered(String),
}

impl From<String> for TokenError {
    fn from(error: String) -> Self {
        Self::Unanswered(error)
    }
}

/// What `/oauth2/validate` answered: who the token belongs to, and the
/// scopes Twitch actually granted it (an older enrollment predates
/// `chat:edit`, and only this answer says so).
pub struct Validation {
    pub account: siphon_shared::riffle::Account,
    pub scopes: Vec<String>,
}

/// Asks Twitch who the token belongs to, for the `account` cache in the config.
///
/// `GET /oauth2/validate` with `Authorization: OAuth <token>`; it answers with
/// the login and the user id. Failure is not fatal: the id is a convenience,
/// and the token itself is untouched.
pub async fn validate(client: &crate::http::Client, token: &str) -> Result<Validation, TokenError> {
    use sonic_rs::JsonContainerTrait as _;
    use sonic_rs::JsonValueTrait as _;

    const MAX_BODY: usize = 8 * 1024;
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    let authorization = format!("OAuth {token}");
    let mut response = crate::http::timeout(
        TIMEOUT,
        client.get_with(
            crate::constants::public_endpoint(),
            &[("Authorization", authorization.as_str())],
        ),
    )
    .await
    .map_err(|_| "validate timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    if !response.status.is_success() {
        let message = format!("validate returned {}", response.status);
        return Err(
            if response.status == crate::http::StatusCode::UNAUTHORIZED {
                TokenError::Dead(message)
            } else {
                TokenError::Unanswered(message)
            },
        );
    }
    let body = crate::http::timeout(TIMEOUT, response.body.read_to_end(MAX_BODY))
        .await
        .map_err(|_| "validate body timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    let value: sonic_rs::Value = sonic_rs::from_slice(&body).map_err(|error| error.to_string())?;
    let login = value["login"]
        .as_str()
        .ok_or_else(|| "validate has no login".to_owned())?
        .to_owned();
    let user_id = value["user_id"]
        .as_u64()
        .or_else(|| value["user_id"].as_str().and_then(|text| text.parse().ok()))
        .ok_or_else(|| "validate has no user id".to_owned())?;
    let scopes = value["scopes"].as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|scope| scope.as_str().map(str::to_owned))
            .collect()
    });
    Ok(Validation {
        account: siphon_shared::riffle::Account {
            login,
            user_id,
            avatar: None,
        },
        scopes,
    })
}

/// What the device endpoint answered: the code to poll with and the code
/// to show the user.
#[derive(Debug, Clone)]
pub struct DeviceCodeGrant {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// One token endpoint answer: the access token, and its rotated refresh
/// token when Twitch issued a new one. Its `expires_in` is not kept: TV tokens
/// report 0, and refresh is driven by rejection rather than a clock.
#[derive(Debug, Clone)]
pub struct TokenGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Scopes the grant carries when the endpoint lists them (`scope` as a
    /// space-delimited string or array). `None` when absent: callers keep
    /// the scopes they already recorded.
    pub scopes: Option<Vec<String>>,
}

/// Why a device-code poll did not produce a token yet. `Pending` and
/// `SlowDown` are the normal loop; the rest end the attempt.
#[derive(Debug, Clone)]
pub enum LoginPollError {
    Pending,
    SlowDown,
    Denied,
    Expired,
    Other(String),
}

const TOKEN_BODY_MAX: usize = 8 * 1024;
const TOKEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The browser user agent the known-working device-flow clients send:
/// the token endpoint classifies a poll by its session headers, and this
/// is the shape the miners use (probed live 2026-12-14).
const DEVICE_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";

/// One form POST to an OAuth endpoint, answered as `(status, json)`.
/// The body may carry secrets (refresh tokens): errors describe the
/// failure without ever echoing it. `device_id` rides along as the
/// `X-Device-Id` session header the working clients send.
async fn post_form(
    client: &crate::http::Client,
    url: &str,
    fields: &[(&str, &str)],
    device_id: u128,
) -> Result<(u16, sonic_rs::Value), String> {
    let body = query_string(fields);
    let device_header = format!("{device_id:032x}");
    let headers: [(&str, &str); 3] = [
        ("Client-ID", TV_CLIENT_ID),
        ("X-Device-Id", &device_header),
        ("User-Agent", DEVICE_USER_AGENT),
    ];
    let mut response = crate::http::timeout(
        TOKEN_TIMEOUT,
        client.post_once(
            url,
            "application/x-www-form-urlencoded",
            body.as_bytes(),
            &headers,
        ),
    )
    .await
    .map_err(|_| "oauth request timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    let status = response.status.as_u16();
    let bytes = crate::http::timeout(TOKEN_TIMEOUT, response.body.read_to_end(TOKEN_BODY_MAX))
        .await
        .map_err(|_| "oauth response timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    let value = sonic_rs::from_slice::<sonic_rs::Value>(&bytes).unwrap_or_default();
    Ok((status, value))
}

fn token_grant(value: &sonic_rs::Value) -> Result<TokenGrant, String> {
    use sonic_rs::JsonContainerTrait as _;
    use sonic_rs::JsonValueTrait as _;

    let access_token = value["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or("token response has no access token")?
        .to_owned();
    let scopes = ["scope", "scopes"].into_iter().find_map(|key| {
        let field = &value[key];
        field
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|scope| scope.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .or_else(|| {
                field.as_str().map(|text| {
                    text.split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
            })
    });
    Ok(TokenGrant {
        access_token,
        refresh_token: value["refresh_token"].as_str().map(str::to_owned),
        scopes,
    })
}

fn poll_error(status: u16, value: &sonic_rs::Value) -> LoginPollError {
    use sonic_rs::JsonValueTrait as _;

    let detail = [value["error"].as_str(), value["message"].as_str()]
        .into_iter()
        .flatten()
        .next()
        .unwrap_or_default();
    let lowered = detail.to_ascii_lowercase();
    if lowered.contains("authorization_pending") || lowered.contains("not yet authorized") {
        LoginPollError::Pending
    } else if lowered.contains("slow_down") {
        LoginPollError::SlowDown
    } else if lowered.contains("access_denied") || lowered.contains("denied") {
        LoginPollError::Denied
    } else if lowered.contains("expired") {
        LoginPollError::Expired
    } else if detail.is_empty() {
        LoginPollError::Other(format!("token endpoint returned {status}"))
    } else {
        LoginPollError::Other(detail.to_owned())
    }
}

/// What a refused OAuth request said, or `fallback` when it said nothing.
fn error_detail(value: &sonic_rs::Value, fallback: &str) -> String {
    use sonic_rs::JsonValueTrait as _;

    value["message"]
        .as_str()
        .or_else(|| value["error"].as_str())
        .unwrap_or(fallback)
        .to_owned()
}

/// Starts a device-flow login: asks the device endpoint for a code pair.
/// No client secret: this is a public-client flow, like the miners'.
pub async fn request_device_code(
    client: &crate::http::Client,
    device_id: u128,
) -> Result<DeviceCodeGrant, String> {
    use sonic_rs::JsonValueTrait as _;

    let fields = [
        ("client_id", TV_CLIENT_ID),
        ("scopes", crate::constants::TV_SCOPES),
    ];
    let url = crate::constants::device_endpoint();
    let (status, value) = post_form(client, url, &fields, device_id).await?;
    if status != 200 {
        return Err(error_detail(&value, "device request rejected"));
    }
    let text = |key: &str| {
        value[key]
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("device response has no {key}"))
            .map(str::to_owned)
    };
    Ok(DeviceCodeGrant {
        device_code: text("device_code")?,
        user_code: text("user_code")?,
        verification_uri: text("verification_uri").or_else(|_| text("verification_url"))?,
        expires_in: value["expires_in"].as_u64().unwrap_or(1800),
        interval: value["interval"].as_u64().filter(|n| *n > 0).unwrap_or(5),
    })
}

/// Polls the token endpoint once for a device code. `Pending`/`SlowDown`
/// are the loop's normal answers; anything else ends the attempt.
pub async fn poll_device_token(
    client: &crate::http::Client,
    device_id: u128,
    device_code: &str,
) -> Result<TokenGrant, LoginPollError> {
    let fields = [
        ("client_id", TV_CLIENT_ID),
        ("device_code", device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ];
    let url = crate::constants::token_endpoint();
    match post_form(client, url, &fields, device_id).await {
        Ok((200, value)) => token_grant(&value).map_err(LoginPollError::Other),
        Ok((status, value)) => Err(poll_error(status, &value)),
        Err(error) => Err(LoginPollError::Other(error)),
    }
}

/// Exchanges a stored refresh token for a fresh access token (and the
/// rotated refresh token, when Twitch issues one). The refresh token
/// itself is a secret: it never appears in errors.
pub async fn refresh_tv_token(
    client: &crate::http::Client,
    device_id: u128,
    refresh_token: &str,
) -> Result<TokenGrant, TokenError> {
    let fields = [
        ("client_id", TV_CLIENT_ID),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    let url = crate::constants::token_endpoint();
    let (status, value) = post_form(client, url, &fields, device_id).await?;
    if status != 200 {
        return Err(refresh_error(status, &value));
    }
    Ok(token_grant(&value)?)
}

/// Only a 400 or 401 that names the refresh token itself says the stored login
/// is dead. `invalid client` or `missing client secret` is about this build, and
/// a fixed one could still use the token.
fn refresh_error(status: u16, value: &sonic_rs::Value) -> TokenError {
    let detail = error_detail(value, &format!("the token endpoint returned {status}"));
    match status {
        400 | 401
            if detail
                .to_ascii_lowercase()
                .contains("invalid refresh token") =>
        {
            TokenError::Dead(detail)
        }
        400..500 if status != 408 && status != 429 => TokenError::Refused(detail),
        _ => TokenError::Unanswered(detail),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] siphon_shared::store::StoreError),
    #[error("the stored token cannot be decoded")]
    Undecodable,
}

#[cfg(windows)]
fn protect(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
    use windows_sys::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
    use windows_sys::Win32::Security::Cryptography::CryptProtectData;

    let mut input = bytes.to_vec();
    let mut blob_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "token is too long")
        })?,
        pbData: input.as_mut_ptr(),
    };
    let mut blob_out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: both blobs describe live buffers; the call reads the input and
    // returns a freshly allocated output, freed below.
    let ok = unsafe {
        CryptProtectData(
            &raw mut blob_in,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut blob_out,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: DPAPI filled the output with `cbData` readable bytes.
    let out =
        unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec() };
    // SAFETY: the pointer came from DPAPI's allocator, which uses LocalAlloc.
    unsafe { LocalFree(blob_out.pbData.cast()) };
    Ok(out)
}

#[cfg(not(windows))]
fn protect(_bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no DPAPI on this platform",
    ))
}

#[cfg(windows)]
fn unprotect(blob: &[u8]) -> Result<Vec<u8>, StoreError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
    use windows_sys::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
    use windows_sys::Win32::Security::Cryptography::CryptUnprotectData;

    let mut input = blob.to_vec();
    let mut blob_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len()).map_err(|_| StoreError::Undecodable)?,
        pbData: input.as_mut_ptr(),
    };
    let mut blob_out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`; the description out-parameter is not requested.
    let ok = unsafe {
        CryptUnprotectData(
            &raw mut blob_in,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut blob_out,
        )
    };
    if ok == 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    // SAFETY: DPAPI filled the output with `cbData` readable bytes.
    let out =
        unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec() };
    // SAFETY: the pointer came from DPAPI's allocator.
    unsafe { LocalFree(blob_out.pbData.cast()) };
    Ok(out)
}

#[cfg(not(windows))]
const fn unprotect(_blob: &[u8]) -> Result<Vec<u8>, StoreError> {
    Err(StoreError::Undecodable)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only Twitch naming the refresh token itself may cost the stored login.
    #[test]
    fn only_an_invalid_refresh_token_is_dead() {
        let answer = |status, body: &str| {
            let value = sonic_rs::from_slice(body.as_bytes()).unwrap_or_default();
            refresh_error(status, &value)
        };
        assert!(matches!(
            answer(400, r#"{"status":400,"message":"Invalid refresh token"}"#),
            TokenError::Dead(_)
        ));
        for message in ["invalid client", "missing client secret"] {
            let body = format!(r#"{{"message":"{message}"}}"#);
            assert!(matches!(answer(400, &body), TokenError::Refused(_)));
        }
        for status in [429, 500, 503] {
            assert!(matches!(answer(status, "busy"), TokenError::Unanswered(_)));
        }
    }

    /// The tokens are never readable by anyone else, not even in the temporary
    /// file, and not when a crash left a readable one behind.
    #[cfg(unix)]
    #[test]
    fn a_private_file_is_never_world_readable() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("siphon-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(FILE);
        std::fs::write(path.with_extension("json.tmp"), b"leftover").expect("leftover");
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(write_private(&path, b"secret".to_vec()))
            .expect("write");
        assert_eq!(std::fs::read(&path).expect("read"), b"secret");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(not(windows))]
    #[test]
    fn unwrapped_round_trips_through_the_file_format() {
        let stored = Stored {
            version: VERSION,
            protection: Protection::None,
            token: "abc123".to_owned(),
            tv_refresh: Some("tv456".to_owned()),
            tv_access: Some("tv789".to_owned()),
        };
        let json = siphon_shared::store::to_json(&stored).expect("serialize");
        let read_back: Stored = sonic_rs::from_slice(json.as_bytes()).expect("parse");
        assert_eq!(read_back.token, "abc123");
        assert_eq!(read_back.tv_refresh.as_deref(), Some("tv456"));
        assert_eq!(read_back.tv_access.as_deref(), Some("tv789"));
        assert_eq!(read_back.protection, Protection::None);
        assert_eq!(
            unwrap(read_back.protection, read_back.token),
            Some("abc123".to_owned())
        );
    }

    /// The v1→v2 migration is additive: a v1 file (no `tvRefresh` field)
    /// parses under the v2 shape with the web token intact.
    #[test]
    fn a_v1_file_loads_as_v2_without_a_tv_credential() {
        let v1 = br#"{"version":1,"protection":"none","token":"abc123"}"#;
        let stored: Stored = sonic_rs::from_slice(v1).expect("parse v1");
        assert_eq!(stored.tv_refresh, None);
        assert_eq!(stored.tv_access, None);
        assert_eq!(
            unwrap(stored.protection, stored.token),
            Some("abc123".to_owned())
        );
    }
}
