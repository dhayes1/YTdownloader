//! The engine's only contact with the outside world. Jobs call these methods, so tests
//! swap in a fake and V2 can change how downloads happen without touching the job logic.

use std::ffi::OsString;
use std::path::Path;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::download::{download_ranged, ProgressFn, CHUNK_SIZE};
use crate::error::EngineError;
use crate::tools::{run_ffmpeg, run_ytdlp_playlist_probe, run_ytdlp_probe};
use crate::ytdlp::RawFormat;

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    /// The raw `yt-dlp -J` JSON for `url`.
    async fn probe_json(&self, url: &str) -> Result<String, EngineError>;

    /// The raw `yt-dlp -J --yes-playlist --flat-playlist` JSON for `url`.
    async fn probe_playlist_json(&self, url: &str) -> Result<String, EngineError>;

    /// Downloads one stream into `dest`.
    async fn download(
        &self,
        fmt: &RawFormat,
        dest: &Path,
        cancel: &CancellationToken,
        progress: ProgressFn<'_>,
    ) -> Result<(), EngineError>;

    /// The body of a plain GET of `url`, as text.
    async fn fetch_text(&self, url: &str, cancel: &CancellationToken) -> Result<String, EngineError>;

    /// Runs ffmpeg with `args`; the last argument is the output file.
    async fn ffmpeg(&self, args: Vec<OsString>, cancel: &CancellationToken) -> Result<(), EngineError>;
}

/// How long a caption request may take, body included. Expiry is an ordinary `Http` error (not
/// `Cancelled`), so the job reports the transcript as failed and carries on.
const CAPTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The real backend: yt-dlp, reqwest, and ffmpeg.
#[derive(Default)]
pub struct SystemBackend {
    client: reqwest::Client,
}

#[async_trait]
impl Backend for SystemBackend {
    async fn probe_json(&self, url: &str) -> Result<String, EngineError> {
        run_ytdlp_probe(url).await
    }

    async fn probe_playlist_json(&self, url: &str) -> Result<String, EngineError> {
        run_ytdlp_playlist_probe(url).await
    }

    async fn download(
        &self,
        fmt: &RawFormat,
        dest: &Path,
        cancel: &CancellationToken,
        progress: ProgressFn<'_>,
    ) -> Result<(), EngineError> {
        let url = fmt.url.as_deref().ok_or(EngineError::NoStream("stream URL"))?;
        download_ranged(&self.client, url, &fmt.http_headers, CHUNK_SIZE, dest, cancel, progress)
            .await
            .map(|_| ())
    }

    async fn fetch_text(&self, url: &str, cancel: &CancellationToken) -> Result<String, EngineError> {
        let get = async {
            let resp = self.client.get(url).timeout(CAPTION_TIMEOUT).send().await.map_err(|e| EngineError::Http(e.to_string()))?;
            let resp = resp.error_for_status().map_err(|e| EngineError::Http(e.to_string()))?;
            resp.text().await.map_err(|e| EngineError::Http(e.to_string()))
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(EngineError::Cancelled),
            r = get => r,
        }
    }

    async fn ffmpeg(&self, args: Vec<OsString>, cancel: &CancellationToken) -> Result<(), EngineError> {
        run_ffmpeg(args, cancel).await
    }
}
