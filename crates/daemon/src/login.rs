//! TV device-flow login: the daemon-side enrollment behind the UI's
//! Log in button.
//!
//! The flow is a small state machine on the app loop, like the GQL
//! baseline: jobs do the HTTP (device code request, one poll, the
//! exchange+validate), completions land as `JobDone`s, and every
//! generation is epoch-tagged so a cancel really cancels — a late
//! completion from a superseded attempt changes nothing. Both halves
//! of the TV credential are stored (in `auth.json`, via `auth`):
//! startup validates and reuses the stored access token, which is
//! long-lived, and spends the refresh token only when Twitch rejects
//! that access token (see `check_credential`). A check that gets no
//! answer is repeated with backoff, because until one succeeds the
//! session has a token but none of what depends on its scopes.

use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::Account;
use siphon_shared::riffle::AuthView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::Update;
use sonic_rs::json;

use crate::app::App;
use crate::app::InOrder;
use crate::app::JobDone;
use crate::auth;
use crate::gql;
use crate::time::now_iso;
use crate::utils::Generation;

/// One login attempt's state. `phase` is what the UI sees; the rest is
/// the polling machinery behind `Pending`.
#[derive(Debug, Clone)]
pub enum LoginFlow {
    Idle,
    /// The device-code request is in flight.
    Requesting {
        epoch: Generation,
    },
    /// Waiting for the user to approve the code; polls are scheduled.
    Polling {
        epoch: Generation,
        device_code: String,
        user_code: String,
        verification_uri: String,
        expires_at_ms: i64,
        interval: u64,
    },
    /// Approved; the exchange job is running.
    Authorizing {
        epoch: Generation,
    },
    Failed(String),
}

impl LoginFlow {
    const fn epoch(&self) -> Option<Generation> {
        match self {
            Self::Idle | Self::Failed(_) => None,
            Self::Requesting { epoch }
            | Self::Polling { epoch, .. }
            | Self::Authorizing { epoch } => Some(*epoch),
        }
    }

    fn phase(&self) -> LoginPhase {
        match self {
            Self::Idle => LoginPhase::Idle,
            // No code to show yet: from the UI's chair this is the same
            // "getting started" beat as exchanging the approved code.
            Self::Requesting { .. } | Self::Authorizing { .. } => LoginPhase::Authorizing,
            Self::Polling {
                user_code,
                verification_uri,
                expires_at_ms,
                ..
            } => LoginPhase::Pending {
                user_code: user_code.clone(),
                verification_uri: verification_uri.clone(),
                expires_at_ms: *expires_at_ms,
            },
            Self::Failed(message) => LoginPhase::Failed(message.clone()),
        }
    }
}

/// Why the stored credentials were written again.
#[derive(Debug, Clone, Copy)]
pub enum CredentialChange {
    SignedIn,
    SignedOut,
    Refreshed,
    /// Twitch no longer takes them.
    Rejected,
}

/// The login subsystem's state, owned by `App` as one field: the
/// device-flow attempt, both halves of the TV credential (runtime
/// mirrors of `auth.json`, seeded once at startup), the startup dues,
/// and the published auth view cached for snapshots.
pub struct LoginState {
    /// The jobs that write `auth.json`.
    pub files: InOrder,
    /// The TV device-flow login attempt in progress, if any.
    pub flow: LoginFlow,
    /// Epoch source for login attempts: bumped per start/cancel so a
    /// superseded attempt's completions are ignored.
    pub epoch: Generation,
    /// The current TV access token. `None` until enrollment, startup
    /// validation, or a refresh mints one.
    pub access: Option<String>,
    /// The stored TV refresh token. Seeded with `access` at startup so
    /// no reactor path re-reads the file to refresh.
    pub refresh: Option<String>,
    /// Which credential `access` and `refresh` are: bumped when an
    /// enrollment replaces them and when a logout drops them, so an answer
    /// about the previous one is ignored.
    pub credential: Generation,
    /// A TV refresh/validation exchange is in flight.
    pub refreshing: bool,
    /// When the stored TV credential is due its next check: at once on
    /// startup (the loop's first pass, because spawning in `App::new` would
    /// panic outside a runtime, and tests construct `App` directly), later
    /// after a check that got no answer, `None` once it is settled.
    pub check_at: Option<Instant>,
    /// Checks in a row that got no answer.
    pub check_attempt: u32,
    /// The stored account has no resolvable avatar picture yet; the loop
    /// resolves one on its first pass, like the startup validation.
    pub avatar_due: bool,
    /// The login state as published, cached for snapshots.
    pub view: AuthView,
    /// Scopes Twitch granted the current token, recorded at validation
    /// (runtime-only, never persisted): the chat send gate reads
    /// `chat:edit` here, so a pre-`chat:edit` token is told apart from a
    /// live one.
    pub scopes: Vec<String>,
}

/// A finished enrollment: the credential pair plus the resolved account
/// (avatar included when the cache accepted one).
pub struct Enrollment {
    pub(crate) access: String,
    pub(crate) refresh: String,
    pub(crate) account: Account,
    pub(crate) scopes: Vec<String>,
}

/// Best-effort: resolves the account's profile picture through the GQL
/// user fetch and caches it. Leaves `avatar` untouched on any failure.
async fn resolve_account_avatar(client: &crate::http::Client, account: &mut Account) {
    if let Ok(fetched) = gql::fetch_channels(
        client,
        Some(crate::constants::DEFAULT_CLIENT_ID),
        &[account.user_id],
    )
    .await
        && let Some(user) = fetched
            .users
            .into_iter()
            .find(|user| user.id == account.user_id)
        && !user.profile_image_url.is_empty()
    {
        account.avatar = crate::avatar::ensure(client, &user.profile_image_url).await;
    }
}

/// Exchanges an approved device code's grant for the account: validates
/// the access token, then resolves the avatar if it can. Any failure before
/// that fails the enrollment — the device code is spent either way, so
/// signing in half-way helps nobody.
async fn enroll(
    client: &crate::http::Client,
    grant: auth::TokenGrant,
) -> Result<Enrollment, String> {
    let validated = auth::validate(client, &grant.access_token)
        .await
        .map_err(|error| error.to_string())?;
    let mut account = validated.account;
    resolve_account_avatar(client, &mut account).await;
    let refresh = grant
        .refresh_token
        .ok_or_else(|| "token response has no refresh token".to_owned())?;
    Ok(Enrollment {
        access: grant.access_token,
        refresh,
        account,
        scopes: validated.scopes,
    })
}

impl App {
    /// Publishes the current auth view (phase synced from the flow) and
    /// caches it for snapshots. Callers set `auth.account` /
    /// `auth.login_again` at the transition before calling.
    pub(crate) fn publish_auth(&mut self) {
        self.login_state.view.phase = self.login_state.flow.phase();
        self.login_state.view.chat_edit = self.chat_can_send();
        self.bus
            .publish(Update::Auth(self.login_state.view.clone()));
    }

    /// Starts a device-flow login. A no-op while one is already running.
    pub(crate) fn start_login(&mut self) {
        if self.login_state.flow.epoch().is_some() {
            return;
        }
        let epoch = self.login_state.epoch.bump();
        self.login_state.flow = LoginFlow::Requesting { epoch };
        self.login_state.view.login_again = false;
        self.publish_auth();
        let client = Rc::clone(&self.client);
        let device_id = self.ensure_device_id();
        self.spawn_job(async move {
            let result = auth::request_device_code(&client, device_id).await;
            JobDone::LoginDeviceFinished(epoch, result)
        });
    }

    /// Abandons a login in progress. Bumping the epoch is the cancel:
    /// the poll timer, the poll itself and every completion keyed to
    /// the old epoch become no-ops. Stored credentials are untouched.
    pub(crate) fn cancel_login(&mut self) {
        self.login_state.epoch.bump();
        self.login_state.flow = LoginFlow::Idle;
        self.publish_auth();
    }

    /// Signs out: cancels any enrollment, drops the runtime credential
    /// and the cached account, clears both stored credentials, and
    /// drops the Hermes socket so the server-side authenticated
    /// session ends with it (the reconnect that follows is public-only
    /// until the next login).
    pub(crate) fn logout(&mut self) {
        self.login_state.epoch.bump();
        self.login_state.flow = LoginFlow::Idle;
        self.login_state.access = None;
        self.login_state.refresh = None;
        self.registry.set_playback_auth(None);
        self.replace_credential();
        self.login_state.view.login_again = false;
        self.login_state.view.account = None;
        self.login_state.scopes.clear();
        self.config.account = None;
        self.chat_on_logout();
        self.drop_oauth_subs();
        self.reset_watchpoints();
        self.reset_drops();
        self.store_credentials(CredentialChange::SignedOut, auth::clear());
        self.publish_auth();
        self.publish_config();
        self.queue_save();
        self.bus.log(LogLevel::Info, LogSource::Auth, "signed out");
        self.end_session("logout");
    }

    /// The running daemon goes on with the credentials it holds: only the next
    /// start sees the file.
    pub(crate) fn on_credentials_not_stored(
        &mut self,
        change: CredentialChange,
        error: &auth::StoreError,
    ) {
        match change {
            CredentialChange::SignedIn => self.set_error(format!(
                "Signed in, but the login could not be stored ({error}). \
                 The next start will ask for it again."
            )),
            CredentialChange::SignedOut => self.set_error(format!(
                "Signed out, but the stored login could not be deleted ({error}). \
                 The next start may sign in again."
            )),
            CredentialChange::Refreshed => {
                tracing::error!(target: "auth", "could not store the refreshed TV token: {error}");
            }
            CredentialChange::Rejected => {
                tracing::error!(target: "auth", "could not clear the dead TV token: {error}");
            }
        }
    }

    /// Ends every check of the credential held so far; its successor, if there
    /// is one, starts out settled.
    const fn replace_credential(&mut self) {
        self.login_state.credential.bump();
        self.login_state.refreshing = false;
        self.settle_credential();
    }

    const fn settle_credential(&mut self) {
        self.login_state.check_at = None;
        self.login_state.check_attempt = 0;
    }

    /// A check got no answer, so it says nothing about the credential: ask
    /// again later. Autostart can easily run before the network is up.
    fn retry_credential_check(&mut self) {
        let attempt = self.login_state.check_attempt;
        let delay = Duration::from_secs(5)
            .saturating_mul(1 << attempt.min(6))
            .min(Duration::from_mins(5));
        self.login_state.check_attempt = attempt.saturating_add(1);
        self.login_state.check_at = Some(Instant::now() + delay);
    }

    /// The device code arrived (or the request failed): arm the poll
    /// loop or fail the attempt.
    pub(crate) fn on_login_device_finished(
        &mut self,
        epoch: Generation,
        result: Result<auth::DeviceCodeGrant, String>,
    ) {
        if !matches!(&self.login_state.flow, LoginFlow::Requesting { epoch: live } if *live == epoch)
        {
            return;
        }
        match result {
            Ok(grant) => {
                let expires_at_ms = crate::time::now_ms().saturating_add(
                    grant
                        .expires_in
                        .checked_mul(1000)
                        .and_then(|ms| i64::try_from(ms).ok())
                        .unwrap_or(i64::MAX),
                );
                let interval = grant.interval.max(1);
                self.login_state.flow = LoginFlow::Polling {
                    epoch,
                    device_code: grant.device_code,
                    user_code: grant.user_code,
                    verification_uri: grant.verification_uri,
                    expires_at_ms,
                    interval,
                };
                self.publish_auth();
                self.schedule_login_poll(epoch, interval);
            }
            Err(error) => self.fail_login(format!("could not start login: {error}")),
        }
    }

    /// One poll timer woke: if the attempt is still live and unexpired,
    /// poll the token endpoint once.
    pub(crate) fn on_login_poll_due(&mut self, epoch: Generation) {
        let LoginFlow::Polling {
            device_code,
            expires_at_ms,
            ..
        } = &self.login_state.flow
        else {
            return;
        };
        if self.login_state.flow.epoch() != Some(epoch) {
            return;
        }
        if crate::time::now_ms() > *expires_at_ms {
            self.fail_login("login code expired; start again".to_owned());
            return;
        }
        let device_code = device_code.clone();
        let client = Rc::clone(&self.client);
        let device_id = self.ensure_device_id();
        self.spawn_job(async move {
            let result = auth::poll_device_token(&client, device_id, &device_code).await;
            JobDone::LoginPollFinished(epoch, result)
        });
    }

    /// One poll answered: pending keeps the loop turning, slow-down
    /// widens it, success moves to the exchange, anything else ends it.
    pub(crate) fn on_login_poll_finished(
        &mut self,
        epoch: Generation,
        result: Result<auth::TokenGrant, auth::LoginPollError>,
    ) {
        let interval = match &self.login_state.flow {
            LoginFlow::Polling {
                epoch: live,
                interval,
                ..
            } if *live == epoch => *interval,
            _ => return,
        };
        match result {
            Ok(grant) => {
                self.login_state.flow = LoginFlow::Authorizing { epoch };
                self.publish_auth();
                let client = Rc::clone(&self.client);
                self.spawn_job(async move {
                    let result = enroll(&client, grant).await;
                    JobDone::LoginExchangeFinished(epoch, result)
                });
            }
            Err(auth::LoginPollError::Pending) => {
                self.schedule_login_poll(epoch, interval);
            }
            Err(auth::LoginPollError::SlowDown) => {
                let widened = interval.saturating_add(5);
                if let LoginFlow::Polling { interval: slot, .. } = &mut self.login_state.flow {
                    *slot = widened;
                }
                self.schedule_login_poll(epoch, widened);
            }
            Err(auth::LoginPollError::Denied) => {
                self.fail_login("login was declined".to_owned());
            }
            Err(auth::LoginPollError::Expired) => {
                self.fail_login("login code expired; start again".to_owned());
            }
            Err(auth::LoginPollError::Other(error)) => {
                // A transport failure ends nothing: the code is still
                // alive until its deadline, and the due handler is what
                // enforces that. Keep polling on the normal interval.
                tracing::info!(target: "auth", "login poll failed, retrying: {error}");
                self.schedule_login_poll(epoch, interval);
            }
        }
    }

    /// The exchange landed: store the refresh token, adopt the account,
    /// and authenticate the live Hermes socket with the new credential.
    pub(crate) fn on_login_exchange_finished(
        &mut self,
        epoch: Generation,
        result: Result<Enrollment, String>,
    ) {
        if !matches!(&self.login_state.flow, LoginFlow::Authorizing { epoch: live } if *live == epoch)
        {
            return;
        }
        match result {
            Ok(enrollment) => {
                let (access, refresh) = (enrollment.access.clone(), enrollment.refresh.clone());
                self.store_credentials(CredentialChange::SignedIn, async move {
                    auth::save_tv(&access, &refresh).await
                });
                self.replace_credential();
                self.login_state.access = Some(enrollment.access.clone());
                self.login_state.refresh = Some(enrollment.refresh);
                self.login_state.scopes = enrollment.scopes;
                self.registry.set_playback_auth(Some(enrollment.access));
                let login = enrollment.account.login.clone();
                self.config.account = Some(enrollment.account.clone());
                self.login_state.view.account = Some(enrollment.account);
                self.login_state.view.login_again = false;
                self.login_state.flow = LoginFlow::Idle;
                self.publish_auth();
                self.publish_config();
                self.queue_save();
                self.reset_watchpoints();
                self.reset_drops();
                self.bus.log(
                    LogLevel::Info,
                    LogSource::Auth,
                    format!("signed in as {login}"),
                );
                self.chat_on_login();
                self.ensure_oauth_subs();
                self.send_authenticate();
            }
            Err(error) => self.fail_login(format!("login failed: {error}")),
        }
    }

    /// Accounts stored before enrollment resolved a picture (or whose
    /// enrollment-time fetch failed) have no avatar id for the UI to ask
    /// for, and accounts whose cached picture file has gone have an id
    /// the UI can only fail on: resolve (or re-resolve) one in the
    /// background, once at startup. `resolve_account_avatar` re-downloads
    /// when the marker's picture is missing, landing on the same
    /// content id.
    pub(crate) fn request_account_avatar_backfill(&self) {
        let Some(account) = &self.config.account else {
            return;
        };
        if account
            .avatar
            .as_ref()
            .is_some_and(|id| crate::avatar::CACHE.cached(*id))
        {
            return;
        }
        let user_id = account.user_id;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let mut probe = Account {
                login: String::new(),
                user_id,
                avatar: None,
            };
            resolve_account_avatar(&client, &mut probe).await;
            JobDone::AccountAvatarResolved(user_id, probe.avatar)
        });
    }

    /// The backfill landed: adopt the picture id on both cached accounts
    /// and publish, so a connected UI fetches it through the usual avatar
    /// path instead of showing the initial.
    pub(crate) fn on_account_avatar_resolved(&mut self, user_id: u64, avatar: Option<u128>) {
        let Some(account) = self
            .config
            .account
            .as_mut()
            .filter(|account| account.user_id == user_id)
        else {
            return;
        };
        // Still no picture: drop a stored id whose file is gone so the account
        // stops advertising a picture that cannot be served. The next startup
        // retries the resolution.
        let avatar =
            avatar.or_else(|| account.avatar.filter(|id| crate::avatar::CACHE.cached(*id)));
        if account.avatar == avatar {
            return;
        }
        account.avatar = avatar;
        // Without a credential there is no published account, and a picture is
        // no reason to show one as signed in.
        if let Some(account) = self
            .login_state
            .view
            .account
            .as_mut()
            .filter(|account| account.user_id == user_id)
        {
            account.avatar = avatar;
            self.publish_auth();
        }
        self.publish_config();
        self.queue_save();
    }

    /// Checks the stored credential: validates the access token when there is
    /// one. These tokens are long-lived, so the refresh grant is the fallback
    /// for a rejected one, not the normal path. Installs from before access
    /// tokens were stored have only a refresh token and go straight there.
    pub(crate) fn check_credential(&mut self) {
        self.login_state.check_at = None;
        if self.login_state.refreshing {
            return;
        }
        let Some(access) = self.login_state.access.clone() else {
            self.request_tv_refresh();
            return;
        };
        self.login_state.refreshing = true;
        let credential = self.login_state.credential;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = auth::validate(&client, &access).await;
            JobDone::TvAccessValidated(credential, access, result)
        });
    }

    /// The validation landed. Success adopts the token (and the
    /// identity validate reports, merging any cached avatar) exactly as
    /// an enrollment would. A rejection means the stored access token is
    /// dead: try the refresh grant when one is stored, else sign out and
    /// clear. No answer keeps the stored credentials and asks again.
    pub(crate) fn on_tv_access_validated(
        &mut self,
        credential: Generation,
        access: String,
        result: Result<auth::Validation, auth::TokenError>,
    ) {
        if credential != self.login_state.credential {
            return;
        }
        self.login_state.refreshing = false;
        match result {
            Ok(validated) => {
                self.settle_credential();
                self.login_state.scopes = validated.scopes;
                let mut account = validated.account;
                if self
                    .config
                    .account
                    .as_ref()
                    .is_some_and(|cached| cached.user_id == account.user_id)
                {
                    account.avatar = self
                        .config
                        .account
                        .as_ref()
                        .and_then(|cached| cached.avatar);
                }
                let changed = self.config.account.as_ref() != Some(&account);
                self.config.account = Some(account.clone());
                self.login_state.access = Some(access.clone());
                self.registry.set_playback_auth(Some(access));
                self.login_state.view.login_again = false;
                self.login_state.view.account = Some(account);
                self.publish_auth();
                if changed {
                    self.publish_config();
                    self.queue_save();
                }
                self.chat_on_login();
                self.ensure_oauth_subs();
                self.send_authenticate();
                self.request_account_avatar_backfill();
            }
            Err(auth::TokenError::Dead(error)) => {
                if self.login_state.refresh.is_some() {
                    // Nothing else may keep using it while the refresh runs.
                    self.login_state.access = None;
                    self.request_tv_refresh();
                } else {
                    self.mark_login_again(&error, true);
                }
            }
            Err(error) => {
                tracing::warn!(
                    target: "auth",
                    "stored TV access token could not be validated ({error}); retrying"
                );
                self.retry_credential_check();
            }
        }
    }

    /// Refreshes the TV access token from the stored refresh token.
    /// Both callers are the startup check, so at most one exchange runs.
    fn request_tv_refresh(&mut self) {
        if self.login_state.refreshing {
            return;
        }
        let Some(refresh) = self.login_state.refresh.clone() else {
            return;
        };
        self.login_state.refreshing = true;
        let client = Rc::clone(&self.client);
        let device_id = self.ensure_device_id();
        let credential = self.login_state.credential;
        self.spawn_job(async move {
            let result = auth::refresh_tv_token(&client, device_id, &refresh).await;
            JobDone::TvRefreshed(credential, result)
        });
    }

    /// The refresh exchange landed. Success rotates the stored token
    /// when Twitch issued a new one and re-authenticates Hermes;
    /// a refusal is the one-way transition into "log in again", and no answer
    /// is asked for again later.
    pub(crate) fn on_tv_refreshed(
        &mut self,
        credential: Generation,
        result: Result<auth::TokenGrant, auth::TokenError>,
    ) {
        if credential != self.login_state.credential {
            return;
        }
        self.login_state.refreshing = false;
        match result {
            Ok(grant) => {
                self.settle_credential();
                // Persist the minted pair either way: the access token is
                // what startup reuses, and a rotated refresh replaces the
                // stored one when Twitch issues it.
                let (access, rotated) = (grant.access_token.clone(), grant.refresh_token.clone());
                self.store_credentials(CredentialChange::Refreshed, async move {
                    match rotated {
                        Some(rotated) => auth::save_tv(&access, &rotated).await,
                        None => auth::save_tv_access(&access).await,
                    }
                });
                if let Some(rotated) = &grant.refresh_token {
                    self.login_state.refresh = Some(rotated.clone());
                }
                if let Some(scopes) = grant.scopes {
                    self.login_state.scopes = scopes;
                }
                self.login_state.access = Some(grant.access_token.clone());
                self.registry.set_playback_auth(Some(grant.access_token));
                self.login_state.view.login_again = false;
                self.login_state
                    .view
                    .account
                    .clone_from(&self.config.account);
                self.publish_auth();
                // The rotated token is the one chat's `PASS` must carry.
                self.chat_on_login();
                self.ensure_oauth_subs();
                self.send_authenticate();
            }
            Err(auth::TokenError::Unanswered(error)) => {
                tracing::warn!(
                    target: "auth",
                    "the TV token could not be refreshed ({error}); retrying"
                );
                self.retry_credential_check();
            }
            Err(error) => {
                let dead = matches!(error, auth::TokenError::Dead(_));
                self.mark_login_again(&error.to_string(), dead);
            }
        }
    }

    /// The stored credential stopped working: signed out until the user
    /// logs in again, with exactly one notice per transition. The stored
    /// TV tokens are cleared only when Twitch definitively rejected them
    /// (`clear_tokens`): a client-configuration or transport failure must
    /// not destroy a login the next relaunch (or a fixed build) could
    /// still reuse — relaunching used to clear the token and then ask
    /// for a fresh login forever. The notice goes to both the tracing
    /// file and the UI log bus: living only in the bus made this failure
    /// invisible in `daemon.log`, where it was debugged from.
    pub(crate) fn mark_login_again(&mut self, reason: &str, clear_tokens: bool) {
        self.login_state.access = None;
        self.registry.set_playback_auth(None);
        // Before the return below: Hermes may already have caused the
        // transition without knowing that the stored tokens are dead too.
        if clear_tokens {
            self.login_state.refresh = None;
            self.store_credentials(CredentialChange::Rejected, auth::clear_tv());
        }
        if self.login_state.view.login_again {
            return;
        }
        self.login_state.view.login_again = true;
        self.login_state.view.account = None;
        self.login_state.scopes.clear();
        self.chat_on_logout();
        self.drop_oauth_subs();
        self.reset_watchpoints();
        self.reset_drops();
        self.publish_auth();
        let message = format!("TV login no longer works ({reason}); log in again");
        tracing::error!(target: "auth", "{message}");
        self.bus.log(LogLevel::Error, LogSource::Auth, message);
        self.end_session("tv-revoked");
    }

    /// Sends the Hermes `authenticate` frame for the current TV access
    /// token, when a socket is welcomed and a token is held. The server
    /// answers `authenticateResponse`; a resumed session is already
    /// authenticated server-side, so callers gate on a fresh session.
    pub(crate) fn send_authenticate(&mut self) {
        let Some(token) = self.login_state.access.clone() else {
            return;
        };
        if !self.hermes_state.socket.welcomed() {
            return;
        }
        let message = json!({
            "id": crate::utils::NanoId::random(),
            "type": "authenticate",
            "authenticate": { "token": token },
            "timestamp": now_iso(),
        });
        self.send_message(&message);
    }

    fn schedule_login_poll(&self, epoch: Generation, interval_secs: u64) {
        self.spawn_job(async move {
            compio::time::sleep(Duration::from_secs(interval_secs)).await;
            JobDone::LoginPollDue(epoch)
        });
    }

    fn fail_login(&mut self, message: String) {
        self.bus
            .log(LogLevel::Error, LogSource::Auth, message.clone());
        self.login_state.flow = LoginFlow::Failed(message);
        self.publish_auth();
    }
}
