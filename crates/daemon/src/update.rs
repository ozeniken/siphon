//! Update checking and installer hand-off.
//!
//! The backend owns the check and the installer run; the UI only renders the
//! offer and sends `ApplyUpdate`. The setup runs silently with `/RESTART`: it
//! unpacks beside the old version, closes both processes, puts the new files in
//! place and opens the window again, which starts a daemon of its own. This
//! process waits for the setup to close it, so a setup that fails before that is
//! reported here. One that fails later leaves its file for the next daemon to find.

use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::UpdateStep;
use siphon_shared::riffle::UpdateView;
use thiserror::Error;

use crate::app::App;
use crate::app::JobDone;
use crate::constants::MAX_JSON;
use crate::constants::MAX_UPDATE;
use crate::constants::RELEASES_PAGE;
use crate::constants::RELEASES_URL;
use crate::constants::UPDATE_CHECK_INTERVAL;
use crate::constants::UPDATE_CHECK_RETRIES;
use crate::constants::UPDATE_DOWNLOAD_ATTEMPTS;
use crate::constants::UPDATE_DOWNLOAD_RETRY;
use crate::constants::UPDATE_TIMEOUT;
use crate::http::Client;
use crate::http::StatusCode;

/// The update work in flight. `Updates::offer` is the offer; this is what is
/// being done about it, so "busy" and "which job will finish" are one fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateJob {
    Checking,
    /// The percentage that is here.
    Downloading(u8),
    Installing,
}

/// The update subsystem's state, owned by `App` as one field: the offer
/// on display, the job in flight, and when the next check is due. Its
/// handlers are the `impl App` block at the bottom of this module,
/// reached by direct same-turn calls from the loop and job dispatch.
#[derive(Debug)]
pub struct Updates {
    pub offer: Option<Release>,
    pub job: Option<UpdateJob>,
    pub check_at: Instant,
    /// Checks that failed since the last good one.
    pub failures: usize,
    /// A downloaded installer waiting for the config save in flight: the
    /// process ends when it launches.
    pub ready: Option<PathBuf>,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            offer: None,
            job: None,
            check_at: Instant::now(),
            failures: 0,
            ready: None,
        }
    }
}

impl Updates {
    /// The offer as the UI renders it.
    pub fn view(&self) -> Option<UpdateView> {
        let offer = self.offer.as_ref()?;
        Some(UpdateView {
            version: offer.version.to_string(),
            page_url: offer.page_url.clone(),
            installer: offer.installer_url.is_some() && is_installed(),
            step: match self.job {
                None | Some(UpdateJob::Checking) => UpdateStep::Offered,
                Some(UpdateJob::Downloading(percent)) => UpdateStep::Downloading(percent),
                Some(UpdateJob::Installing) => UpdateStep::Installing,
            },
        })
    }
}

/// How long to wait for the next check after `failures` failed ones in a row.
fn check_delay(failures: usize) -> Duration {
    failures
        .checked_sub(1)
        .and_then(|retry| UPDATE_CHECK_RETRIES.get(retry).copied())
        .unwrap_or(UPDATE_CHECK_INTERVAL)
}

#[cfg(windows)]
const INSTALL_KEY: &str = "Software\\Ozeniken\\Siphon";

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("http: {0}")]
    Http(#[from] crate::http::Error),
    #[error("json: {0}")]
    Json(#[from] sonic_rs::Error),
    #[error("update check returned status {0}")]
    Status(StatusCode),
    #[error("request timed out")]
    Timeout,
    #[error("{0}")]
    Invalid(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Only produced on platforms without the installer hand-off.
    #[allow(dead_code)]
    #[error("no installer for this build")]
    NoInstaller,
}

/// A published release worth offering: the version plus where to get it.
/// `installer_url` is `None` when the release carries no installer asset.
#[derive(Clone, Debug)]
pub struct Release {
    pub version: semver::Version,
    pub installer_url: Option<String>,
    pub page_url: String,
}

#[derive(Debug, Deserialize)]
struct ReleaseJson {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<AssetJson>,
}

#[derive(Debug, Deserialize)]
struct AssetJson {
    name: String,
    browser_download_url: String,
}

/// Reads the version of a tag. Tags carry a `v` prefix (`v0.1.3`); anything that
/// is not semver after stripping it is refused.
fn tag_version(tag: &str) -> Result<semver::Version, UpdateError> {
    semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|error| UpdateError::Invalid(format!("bad release tag {tag}: {error}")))
}

/// Decodes one `releases/latest` body.
///
/// The installer is the `-setup.exe` asset: a portable build or an archive can
/// sit in the same release without being mistaken for one.
pub fn parse_release(body: &[u8]) -> Result<Release, UpdateError> {
    let json: ReleaseJson = sonic_rs::from_slice(body)?;
    let version = tag_version(&json.tag_name)?;
    let installer_url = json
        .assets
        .into_iter()
        .find(|asset| asset.name.to_lowercase().ends_with("-setup.exe"))
        .map(|asset| asset.browser_download_url);
    Ok(Release {
        version,
        installer_url,
        page_url: json.html_url,
    })
}

/// True when the release is strictly newer than this build.
#[must_use]
pub fn newer_than_current(version: &semver::Version) -> bool {
    semver::Version::parse(env!("CARGO_PKG_VERSION")).is_ok_and(|current| *version > current)
}

/// Finds the latest published release. Draft releases are invisible here.
///
/// GitHub answers 60 API requests an hour for one address, which a VPN or a
/// provider can share between many people. The release page has no such limit.
pub async fn fetch_latest(client: &Client) -> Result<Release, UpdateError> {
    let error = match fetch_from_api(client).await {
        Ok(release) => return Ok(release),
        Err(error) => error,
    };
    tracing::info!(target: "update", "GitHub's API did not answer, trying the release page: {error}");
    let latest = format!("{RELEASES_PAGE}/latest");
    let response = crate::http::timeout(UPDATE_TIMEOUT, client.head(&latest))
        .await
        .map_err(|_| UpdateError::Timeout)??;
    if !response.status.is_success() {
        return Err(UpdateError::Status(response.status));
    }
    release_at(response.uri.path())
}

/// The release whose page is at `path`. Its installer has the name that
/// `nix/windows-installer.nix` gives it.
fn release_at(path: &str) -> Result<Release, UpdateError> {
    let (_, tag) = path
        .rsplit_once("/releases/tag/")
        .ok_or_else(|| UpdateError::Invalid(format!("{path} is not the page of a release")))?;
    let version = tag_version(tag)?;
    Ok(Release {
        installer_url: Some(format!(
            "{RELEASES_PAGE}/download/{tag}/siphon-{version}-x64-setup.exe"
        )),
        page_url: format!("{RELEASES_PAGE}/tag/{tag}"),
        version,
    })
}

async fn fetch_from_api(client: &Client) -> Result<Release, UpdateError> {
    let mut response = crate::http::timeout(
        UPDATE_TIMEOUT,
        client.get_with(
            RELEASES_URL,
            &[
                ("User-Agent", "siphon"),
                ("Accept", "application/vnd.github+json"),
            ],
        ),
    )
    .await
    .map_err(|_| UpdateError::Timeout)??;
    if !response.status.is_success() {
        return Err(UpdateError::Status(response.status));
    }
    let body = crate::http::timeout(UPDATE_TIMEOUT, response.body.read_to_end(MAX_JSON))
        .await
        .map_err(|_| UpdateError::Timeout)??;
    parse_release(&body)
}

/// Whether the installer put this copy here: it lives under the `InstallDir`
/// the installer recorded. A portable exe or a dev build does not, and Siphon Dev
/// must not run the installer of a release: that one replaces Siphon.
#[cfg(windows)]
#[must_use]
pub fn is_installed() -> bool {
    if siphon_shared::riffle::DEBUG_ID {
        return false;
    }
    let install_dir = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(INSTALL_KEY)
        .and_then(|key| key.get_value::<String, _>("InstallDir"));
    matches!(
        (std::env::current_exe(), install_dir),
        (Ok(exe), Ok(installed)) if real_path(&exe).starts_with(real_path(installed.as_ref()))
    )
}

/// The path as the disk spells it. Windows ignores case, and a folder can have a
/// short name, but comparing two paths does neither.
#[cfg(windows)]
fn real_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

#[cfg(not(windows))]
#[must_use]
pub const fn is_installed() -> bool {
    false
}

/// Where a downloaded installer is kept until it has run.
fn download_dir() -> PathBuf {
    siphon_shared::riffle::state_dir(crate::config::APP_ID).join("update")
}

const INSTALLER_PREFIX: &str = "siphon-";
const INSTALLER_SUFFIX: &str = "-setup.exe";

/// Downloads the installer into `dir`, and goes on where it was when the
/// connection breaks off. It only gets its name once it is complete.
pub async fn download_installer(
    client: &Client,
    url: &str,
    version: &semver::Version,
    dir: &Path,
    progress: impl Fn(u8),
) -> Result<PathBuf, UpdateError> {
    let mut installer = Vec::new();
    let mut attempt = 0;
    while let Err(error) = download_rest(client, url, &mut installer, &progress).await {
        attempt += 1;
        let refused = match &error {
            UpdateError::Status(status) => status.is_client_error(),
            UpdateError::Http(crate::http::Error::TooLarge(_)) => true,
            _ => false,
        };
        if refused || attempt == UPDATE_DOWNLOAD_ATTEMPTS {
            return Err(error);
        }
        tracing::info!(target: "update", "download stopped at {} bytes: {error}", installer.len());
        compio::time::sleep(UPDATE_DOWNLOAD_RETRY * attempt).await;
    }
    compio::fs::create_dir_all(dir).await?;
    let path = dir.join(format!("{INSTALLER_PREFIX}{version}{INSTALLER_SUFFIX}"));
    let partial = path.with_extension("part");
    compio::fs::write(&partial, installer).await.0?;
    compio::fs::rename(&partial, &path).await?;
    Ok(path)
}

/// Downloads what `installer` does not have yet. There is no limit on the whole
/// time, because a slow line needs minutes; a read that gets nothing has its own.
async fn download_rest(
    client: &Client,
    url: &str,
    installer: &mut Vec<u8>,
    progress: &impl Fn(u8),
) -> Result<(), UpdateError> {
    let range = format!("bytes={}-", installer.len());
    let mut response =
        crate::http::timeout(UPDATE_TIMEOUT, client.get_with(url, &[("Range", &range)]))
            .await
            .map_err(|_| UpdateError::Timeout)??;
    match response.status {
        StatusCode::PARTIAL_CONTENT => {}
        // The whole file again.
        StatusCode::OK => installer.clear(),
        status => return Err(UpdateError::Status(status)),
    }
    let total = response
        .length
        .map(|rest| rest.saturating_add(installer.len() as u64));
    let mut shown = None;
    let mut piece = vec![0u8; 64 * 1024];
    loop {
        let read = response.body.read(&mut piece).await?;
        if read == 0 {
            return Ok(());
        }
        if installer.len() + read > MAX_UPDATE {
            return Err(crate::http::Error::TooLarge(MAX_UPDATE).into());
        }
        installer.extend_from_slice(&piece[..read]);
        let percent = total
            .and_then(|total| (installer.len() as u64 * 100).checked_div(total))
            .and_then(|percent| u8::try_from(percent).ok());
        if let Some(percent) = percent
            && shown != Some(percent)
        {
            shown = Some(percent);
            progress(percent);
        }
    }
}

/// Runs the installer to its end and returns its exit code. An installer that
/// works closes this process, so only a failed one gets that far.
#[cfg(windows)]
pub fn run_installer(installer: &Path) -> Result<Option<i32>, UpdateError> {
    Ok(std::process::Command::new(installer)
        .args(["/S", "/RESTART"])
        .status()?
        .code())
}

#[cfg(not(windows))]
pub const fn run_installer(_installer: &Path) -> Result<Option<i32>, UpdateError> {
    Err(UpdateError::NoInstaller)
}

/// Deletes the installers in `dir`, and returns the version of one that is newer
/// than this build: it ran, and did not put its version here.
fn take_unfinished(dir: &Path) -> Option<semver::Version> {
    let mut unfinished = None;
    for file in std::fs::read_dir(dir).ok()?.flatten() {
        let name = file.file_name();
        let version = name
            .to_str()
            .and_then(|name| name.strip_prefix(INSTALLER_PREFIX))
            .and_then(|name| name.strip_suffix(INSTALLER_SUFFIX))
            .and_then(|version| semver::Version::parse(version).ok());
        unfinished = unfinished.max(version.filter(newer_than_current));
        delete_installer(&file.path());
    }
    unfinished
}

/// Deletes an installer. It may still be ending, which keeps its file for a moment.
fn delete_installer(path: &Path) {
    for _ in 0..20 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
    tracing::info!(target: "update", "could not delete {}", path.display());
}

/// Deletes what versions up to 1.1.0 left in the temp folder.
fn delete_old_downloads() {
    for file in std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = file.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("siphon-update-"))
        {
            delete_installer(&file.path());
        }
    }
}

impl App {
    /// Reports an update that the last run started and that did not install, and
    /// deletes old installers.
    pub fn look_for_unfinished_update(&self) {
        if !is_installed() {
            return;
        }
        let jobs = self.jobs_tx.clone();
        compio::runtime::spawn(async move {
            let found = compio::runtime::spawn_blocking(|| {
                let found = take_unfinished(&download_dir());
                delete_old_downloads();
                found
            })
            .await;
            if let Ok(Some(version)) = found {
                let _ = jobs.send(Box::new(JobDone::UpdateUnfinished(version)));
            }
        })
        .detach();
    }

    pub(crate) fn on_update_unfinished(&mut self, version: &semver::Version) {
        self.set_error(format!(
            "The update to {version} did not install. Your version is back, and you can try again. \
             If it happens again, check for free disk space and for a virus scanner that blocks it."
        ));
    }

    fn publish_update(&self) {
        self.bus.publish(Update::Update(self.updates.view()));
    }

    pub(crate) fn handle_apply_update(&mut self) {
        let Some(offer) = self.updates.offer.clone() else {
            return;
        };
        // A check in flight does not matter: its answer is dropped.
        if !matches!(self.updates.job, None | Some(UpdateJob::Checking)) {
            return;
        }
        // The window opens the release page itself when there is no installer.
        let Some(url) = offer.installer_url.filter(|_| is_installed()) else {
            return;
        };
        self.updates.job = Some(UpdateJob::Downloading(0));
        self.publish_update();
        let client = Rc::clone(&self.client);
        let version = offer.version;
        let jobs = self.jobs_tx.clone();
        let progress = move |percent| {
            let _ = jobs.send(Box::new(JobDone::UpdateProgress(percent)));
        };
        self.spawn_job(async move {
            JobDone::UpdateDownloadFinished(
                download_installer(&client, &url, &version, &download_dir(), progress).await,
            )
        });
    }

    pub(crate) fn on_update_progress(&mut self, percent: u8) {
        self.updates.job = Some(UpdateJob::Downloading(percent));
        self.publish_update();
    }

    pub(crate) fn finish_update_download(&mut self, result: Result<PathBuf, UpdateError>) {
        match result {
            // The save's completion launches it.
            Ok(path) if self.saving() => self.updates.ready = Some(path),
            Ok(path) => self.launch_installer(path),
            Err(error) => {
                // A release can be taken back: look again before the next try.
                self.updates.check_at = Instant::now();
                self.update_failed(format!("The update could not be downloaded: {error}"));
            }
        }
    }

    /// Launches the installer that waited for the last save, if one did.
    pub(crate) fn launch_ready_installer(&mut self) {
        if !self.saving()
            && let Some(installer) = self.updates.ready.take()
        {
            self.launch_installer(installer);
        }
    }

    fn launch_installer(&mut self, path: PathBuf) {
        tracing::info!(target: "update", "starting {}", path.display());
        self.updates.job = Some(UpdateJob::Installing);
        self.publish_update();
        self.spawn_job(async move {
            let ended = compio::runtime::spawn_blocking(move || {
                let ended = run_installer(&path);
                // Nothing for the next start to report: this process does it.
                delete_installer(&path);
                ended
            })
            .await;
            JobDone::UpdateInstallerEnded(ended.unwrap_or_else(|_| {
                Err(UpdateError::Invalid(
                    "the installer's thread stopped".to_owned(),
                ))
            }))
        });
    }

    pub(crate) fn on_update_installer_ended(&mut self, result: Result<Option<i32>, UpdateError>) {
        let reason = match result {
            Ok(Some(code)) => format!("the installer stopped with code {code}"),
            Ok(None) => "the installer was stopped".to_owned(),
            Err(error) => format!("the installer could not start: {error}"),
        };
        self.update_failed(format!(
            "The update did not install, and nothing changed: {reason}. \
             Check for free disk space and for a virus scanner that blocks it."
        ));
    }

    fn update_failed(&mut self, message: String) {
        self.updates.job = None;
        self.publish_update();
        self.set_error(message);
    }

    pub fn push_update_check(&mut self) {
        self.updates.check_at = Instant::now() + UPDATE_CHECK_INTERVAL;
        if self.updates.job.is_some() {
            return;
        }
        self.updates.job = Some(UpdateJob::Checking);
        let client = Rc::clone(&self.client);
        self.spawn_job(async move { JobDone::UpdateCheckFinished(fetch_latest(&client).await) });
    }

    pub(crate) fn on_update_check_finished(&mut self, result: Result<Release, UpdateError>) {
        // Somebody pressed Install while it ran.
        if self.updates.job != Some(UpdateJob::Checking) {
            return;
        }
        self.updates.job = None;
        match result {
            Ok(release) => {
                self.updates.failures = 0;
                if newer_than_current(&release.version) {
                    tracing::info!(target: "update", "new release: {}", release.version);
                    self.updates.offer = Some(release);
                    self.publish_update();
                } else if self.updates.offer.take().is_some() {
                    self.publish_update();
                }
            }
            Err(error) => {
                self.updates.failures += 1;
                let delay = check_delay(self.updates.failures);
                self.updates.check_at = Instant::now() + delay;
                tracing::info!(target: "update", "check failed, next one in {delay:?}: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &[u8] = br#"{
        "tag_name": "v0.2.0",
        "html_url": "https://github.com/ozeniken/siphon/releases/tag/v0.2.0",
        "assets": [
            {"name": "siphon_0.2.0_x64-portable.exe",
             "browser_download_url": "https://example.com/siphon_0.2.0_x64-portable.exe"},
            {"name": "siphon-0.2.0-x64-setup.exe",
             "browser_download_url": "https://example.com/siphon-0.2.0-x64-setup.exe"}
        ]
    }"#;

    #[test]
    fn parse_picks_version_installer_and_page() {
        let release = parse_release(BODY).unwrap();
        assert_eq!(release.version, semver::Version::new(0, 2, 0));
        assert_eq!(
            release.installer_url.as_deref(),
            Some("https://example.com/siphon-0.2.0-x64-setup.exe")
        );
        assert_eq!(
            release.page_url,
            "https://github.com/ozeniken/siphon/releases/tag/v0.2.0"
        );
    }

    #[test]
    fn parse_without_installer_yields_none() {
        let body = br#"{"tag_name": "v0.2.0", "html_url": "https://example.com/r",
            "assets": [{"name": "siphon_0.2.0_x64-portable.exe",
                        "browser_download_url": "https://example.com/siphon-portable.exe"}]}"#;
        let release = parse_release(body).unwrap();
        assert!(release.installer_url.is_none());
    }

    #[test]
    fn parse_rejects_non_semver_tag() {
        let body = br#"{"tag_name": "nightly", "html_url": "https://example.com/r", "assets": []}"#;
        assert!(parse_release(body).is_err());
    }

    #[test]
    fn a_release_page_names_the_version_and_its_installer() {
        let release = release_at("/ozeniken/siphon/releases/tag/v1.2.0").unwrap();
        assert_eq!(release.version, semver::Version::new(1, 2, 0));
        assert_eq!(
            release.installer_url.as_deref(),
            Some(
                "https://github.com/ozeniken/siphon/releases/download/v1.2.0/siphon-1.2.0-x64-setup.exe"
            )
        );
        // Where GitHub sends a repository without a release.
        assert!(release_at("/ozeniken/siphon/releases").is_err());
    }

    #[test]
    fn failed_checks_are_repeated_sooner_three_times() {
        let minutes = |failures| check_delay(failures).as_secs() / 60;
        assert_eq!(
            [0, 1, 2, 3, 4, 99].map(minutes),
            [360, 15, 30, 60, 360, 360]
        );
    }

    #[test]
    fn an_installer_left_behind_is_an_update_that_did_not_install() {
        let dir = std::env::temp_dir().join(format!("siphon-unfinished-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            format!("siphon-{}-setup.exe", env!("CARGO_PKG_VERSION")),
            "siphon-999.0.0-setup.part".to_owned(),
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        assert_eq!(take_unfinished(&dir), None);
        std::fs::write(dir.join("siphon-999.0.0-setup.exe"), b"").unwrap();
        assert_eq!(take_unfinished(&dir), Some(semver::Version::new(999, 0, 0)));
        assert_eq!(take_unfinished(&dir), None, "it is reported once");
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_download_that_breaks_off_goes_on_where_it_was() {
        use std::io::Read as _;
        use std::io::Write as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/setup.exe", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            [
                "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nabcd",
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\n\r\nefgh",
            ]
            .map(|answer| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let read = socket.read(&mut request).unwrap();
                socket.write_all(answer.as_bytes()).unwrap();
                String::from_utf8_lossy(&request[..read]).into_owned()
            })
        });
        let dir = std::env::temp_dir().join(format!("siphon-download-{}", std::process::id()));
        let seen = std::cell::RefCell::new(Vec::new());
        let path = compio::runtime::Runtime::new().unwrap().block_on(async {
            download_installer(
                &Client::new(),
                &url,
                &semver::Version::new(9, 0, 0),
                &dir,
                |percent| seen.borrow_mut().push(percent),
            )
            .await
            .unwrap()
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdefgh");
        assert_eq!(seen.into_inner(), [50, 100]);
        assert!(server.join().unwrap()[1].contains("Range: bytes=4-"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
