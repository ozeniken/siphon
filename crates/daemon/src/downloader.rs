use std::rc::Rc;
use std::time::Duration;

use kanal::AsyncReceiver;
use siphon_shared::riffle::FetchOutcome;
use siphon_shared::riffle::SegmentRecord;
use thiserror::Error;
use tracing::Instrument;
use tracing::Span;
use tracing::warn;

use crate::constants::DOWNLOAD_RETRIES;
use crate::http::Client;
use crate::http::StatusCode;
use crate::metrics::DownloaderMetrics;
use crate::metrics::FetchStats;
use crate::spool::ArenaFull;
use crate::spool::Writer;

#[derive(Debug, Error)]
enum FetchError {
    #[error(transparent)]
    Http(#[from] crate::http::Error),
    #[error(transparent)]
    Arena(#[from] ArenaFull),
    #[error("http status {0}")]
    Status(StatusCode),
}

impl FetchError {
    /// Whether another attempt could plausibly succeed.
    fn retryable(&self) -> bool {
        match self {
            Self::Http(error) => error.retryable(),
            // The segment is larger than a spool may be, and will be again.
            Self::Arena(_) => false,
            Self::Status(status) => {
                status.is_server_error()
                    || *status == StatusCode::REQUEST_TIMEOUT
                    || *status == StatusCode::TOO_MANY_REQUESTS
            }
        }
    }
}

/// One object to stream into a spool.
pub struct FetchRequest {
    pub url: Rc<str>,
    pub writer: Writer,
    pub span: Span,
    /// Receives the terminal outcome, for a caller that must know why a spool
    /// ended before it reads the end.
    pub done: Option<kanal::Sender<FetchOutcome>>,
    /// Live telemetry for the segment ring; `None` for whatever is not part of
    /// the live pipeline (DVR chunks, init segments).
    pub stats: Option<FetchStats>,
}

pub fn spawn_downloaders<const N: usize>(
    client: &Rc<Client>,
    rx: &kanal::Receiver<FetchRequest>,
    metrics: &Rc<DownloaderMetrics>,
) {
    for _ in 0..N {
        let rx = rx.clone().to_async();
        let client = Rc::clone(client);
        let metrics = Rc::clone(metrics);
        compio::runtime::spawn(async move {
            worker(rx, &client, &metrics).await;
        })
        .detach();
    }
}

async fn worker(
    rx: AsyncReceiver<FetchRequest>,
    client: &Rc<Client>,
    metrics: &Rc<DownloaderMetrics>,
) {
    while let Ok(request) = rx.recv().await {
        metrics
            .queued
            .set(u32::try_from(rx.len()).unwrap_or(u32::MAX));
        let FetchRequest {
            url,
            mut writer,
            span,
            done,
            stats,
        } = request;
        metrics.in_flight.set(metrics.in_flight.get() + 1);
        let started = std::time::Instant::now();

        let mut attempt = 0;
        let mut outcome = FetchOutcome::Complete;
        loop {
            match fetch(client, &url, &mut writer, &span).await {
                Ok(()) => break,
                Err(error) => {
                    // Retrying would append to a partially written segment.
                    if !writer.is_empty() {
                        warn!(%url, %error, "download failed after writing bytes, giving up");
                        outcome = FetchOutcome::Failed;
                        break;
                    }
                    // A terminal failure (bad URL, 404, certificate) fails the
                    // same way every time; retrying only delays the next segment.
                    if !error.retryable() {
                        warn!(%url, %error, "download failed, giving up");
                        outcome = FetchOutcome::Failed;
                        break;
                    }
                    attempt += 1;
                    metrics.retries.set(metrics.retries.get() + 1);
                    if attempt > DOWNLOAD_RETRIES {
                        warn!(%url, %error, attempt, "download failed, giving up");
                        outcome = FetchOutcome::Failed;
                        break;
                    }
                    let backoff = Duration::from_millis(500 * 2u64.pow(attempt - 1));
                    warn!(%url, %error, attempt, ?backoff, "download failed, retrying");
                    compio::time::sleep(backoff).await;
                }
            }
        }
        metrics
            .in_flight
            .set(metrics.in_flight.get().saturating_sub(1));
        if let Some(stats) = stats {
            stats.metrics.push_segment(SegmentRecord {
                sequence: stats.meta.sequence,
                timestamp_ms: stats.meta.start_ms.get(),
                duration_ms: stats.meta.duration_ms,
                pdt_ms: stats.meta.pdt_ms.map_or(0, crate::media::WallMs::get),
                bytes: u64::try_from(writer.published()).unwrap_or(u64::MAX),
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                retries: attempt,
                outcome,
            });
        }
        if let Some(done) = done {
            let _ = done.send(outcome);
        }
        // Dropped otherwise, which is what tells the readers it failed.
        if outcome == FetchOutcome::Complete {
            writer.finish();
        }
    }
}

async fn fetch(
    client: &Rc<Client>,
    url: &str,
    writer: &mut Writer,
    span: &Span,
) -> Result<(), FetchError> {
    let mut response = client.get(url).instrument(span.clone()).await?;
    // Without this, a 404/503 error page would be published as segment bytes.
    if !response.status.is_success() {
        return Err(FetchError::Status(response.status));
    }

    loop {
        let dst = writer.tail()?;
        let read = response.body.read(dst).instrument(span.clone()).await?;
        if read == 0 {
            return Ok(());
        }
        writer.commit(read);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_transient_failures_only() {
        assert!(FetchError::Status(StatusCode::INTERNAL_SERVER_ERROR).retryable());
        assert!(FetchError::Status(StatusCode::SERVICE_UNAVAILABLE).retryable());
        assert!(FetchError::Status(StatusCode::TOO_MANY_REQUESTS).retryable());
        assert!(FetchError::Status(StatusCode::REQUEST_TIMEOUT).retryable());

        assert!(!FetchError::Status(StatusCode::NOT_FOUND).retryable());
        assert!(!FetchError::Status(StatusCode::FORBIDDEN).retryable());
        assert!(!FetchError::Arena(ArenaFull).retryable());
    }
}
