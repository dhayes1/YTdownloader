//! Runs one download from start to finish: probe, download, merge or convert, clean up.
//! Sends exactly one terminal event (Done, Failed, or Cancelled), always last.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::backend::Backend;
use crate::error::EngineError;
use crate::naming::{sanitize_filename, unique_path};
use crate::select::{container_for, select_audio, select_video_for};
use crate::tools::{merge_args, mp3_args};
use crate::transcript;
use crate::types::{DownloadJob, DownloadKind, JobEvent, JobEventKind, JobId, Phase, TranscriptStatus};
use crate::ytdlp::{parse_info, RawFormat};

type Emit<'a> = &'a (dyn Fn(JobEventKind) + Send + Sync);

/// How a job ended. The same result also goes out as the terminal event.
#[derive(Debug)]
pub enum JobOutcome {
    Done { path: PathBuf, transcript: TranscriptStatus },
    Cancelled,
    Failed(EngineError),
}

/// Runs `job` and reports through `events`: every outcome is an event, and also returned.
pub async fn run_job<B: Backend>(
    backend: &B,
    id: JobId,
    job: DownloadJob,
    cancel: CancellationToken,
    events: &UnboundedSender<JobEvent>,
) -> JobOutcome {
    // A closed channel just means nobody is listening any more; the job still finishes.
    let emit = |kind: JobEventKind| {
        let _ = events.send(JobEvent { job_id: id, kind });
    };
    // Files and the per-video folder this job created. Removed if the job doesn't succeed.
    let mut created: Vec<PathBuf> = Vec::new();
    let mut video_dir: Option<PathBuf> = None;

    let outcome = match run_steps(backend, &job, &cancel, &emit, &mut created, &mut video_dir).await {
        Ok((path, transcript)) => JobOutcome::Done { path, transcript },
        Err(e) => {
            for p in &created {
                let _ = tokio::fs::remove_file(p).await;
            }
            // Each folder goes only if it's empty: the video's own, then the playlist's.
            if let Some(dir) = &video_dir {
                let _ = std::fs::remove_dir(dir);
            }
            if let Some(name) = &job.subfolder {
                let _ = std::fs::remove_dir(job.folder.join(sanitize_filename(name)));
            }
            match e {
                EngineError::Cancelled => JobOutcome::Cancelled,
                other => JobOutcome::Failed(other),
            }
        }
    };
    emit(match &outcome {
        JobOutcome::Done { path, transcript } => JobEventKind::Done { path: path.clone(), transcript: *transcript },
        JobOutcome::Cancelled => JobEventKind::Cancelled,
        JobOutcome::Failed(e) => JobEventKind::Failed { msg: e.user_message() },
    });
    outcome
}

/// The job's steps. Returns the final file's path and what happened to the transcript.
async fn run_steps<B: Backend>(
    backend: &B,
    job: &DownloadJob,
    cancel: &CancellationToken,
    emit: Emit<'_>,
    created: &mut Vec<PathBuf>,
    video_dir: &mut Option<PathBuf>,
) -> Result<(PathBuf, TranscriptStatus), EngineError> {
    // Probe again: stream URLs expire, so the UI's earlier probe may be stale.
    emit(JobEventKind::Phase { phase: Phase::Probing });
    let json = tokio::select! {
        _ = cancel.cancelled() => return Err(EngineError::Cancelled),
        r = backend.probe_json(&job.url) => r?,
    };
    let info = parse_info(&json)?;
    if info.kind.as_deref() == Some("playlist") {
        return Err(EngineError::NoStream("video"));
    }

    if !job.folder.is_dir() {
        return Err(EngineError::Folder(job.folder.clone()));
    }
    let dir = match &job.subfolder {
        Some(name) => {
            let dir = job.folder.join(sanitize_filename(name));
            std::fs::create_dir_all(&dir)?;
            dir
        }
        None => job.folder.clone(),
    };
    let title = sanitize_filename(&info.title);
    let stem = match &job.prefix {
        Some(prefix) => format!("{prefix} - {title}"),
        None => title,
    };
    let (text, mut status) = if job.transcript {
        check(cancel)?;
        transcript::build(backend, &info, cancel).await?
    } else {
        (None, TranscriptStatus::Off)
    };
    let progress = |done: u64, total: Option<u64>| emit(JobEventKind::Progress { done, total });

    match &job.kind {
        DownloadKind::Video { quality } => {
            let video = select_video_for(&info, *quality)
                .ok_or(EngineError::NoStream("video"))?;
            let audio = select_audio(&info).ok_or(EngineError::NoStream("audio"))?;
            let container = container_for(
                video.vcodec.as_deref().unwrap_or(""),
                audio.acodec.as_deref().unwrap_or(""),
            );
            let out = place(&dir, &stem, container.ext(), text.as_deref(), &mut status, created, video_dir);
            let video_part = part_path(&out, "video");
            let audio_part = part_path(&out, "audio");

            wait_for_streams(&[video, audio], cancel).await?;
            emit(JobEventKind::Phase { phase: Phase::DownloadingVideo });
            created.push(video_part.clone());
            backend.download(video, &video_part, cancel, &progress).await?;
            check(cancel)?;

            emit(JobEventKind::Phase { phase: Phase::DownloadingAudio });
            created.push(audio_part.clone());
            backend.download(audio, &audio_part, cancel, &progress).await?;
            check(cancel)?;

            emit(JobEventKind::Phase { phase: Phase::Merging });
            created.push(out.clone());
            backend.ffmpeg(merge_args(&video_part, &audio_part, &out), cancel).await?;
            check(cancel)?;

            remove_parts(&[video_part, audio_part]).await;
            Ok((out, status))
        }
        DownloadKind::Mp3 => {
            let audio = select_audio(&info).ok_or(EngineError::NoStream("audio"))?;
            let out = place(&dir, &stem, "mp3", text.as_deref(), &mut status, created, video_dir);
            let audio_part = part_path(&out, "audio");

            wait_for_streams(&[audio], cancel).await?;
            emit(JobEventKind::Phase { phase: Phase::DownloadingAudio });
            created.push(audio_part.clone());
            backend.download(audio, &audio_part, cancel, &progress).await?;
            check(cancel)?;

            emit(JobEventKind::Phase { phase: Phase::Converting });
            created.push(out.clone());
            backend.ffmpeg(mp3_args(&audio_part, &out), cancel).await?;
            check(cancel)?;

            remove_parts(&[audio_part]).await;
            Ok((out, status))
        }
    }
}

/// Where the media file goes. With transcript `text`, that is a folder named for the video inside
/// `dir`; the transcript is written there right away, under a name that shares the media's stem.
/// If the folder or file can't be made, whatever was made is removed, the media goes flat as if
/// there were no captions, and `status` becomes `Failed`: a transcript problem never fails the job.
fn place(
    dir: &Path,
    stem: &str,
    ext: &str,
    text: Option<&str>,
    status: &mut TranscriptStatus,
    created: &mut Vec<PathBuf>,
    video_dir: &mut Option<PathBuf>,
) -> PathBuf {
    if let Some(text) = text {
        match place_with_transcript(dir, stem, ext, text, created, video_dir) {
            Ok(out) => return out,
            Err(_) => *status = TranscriptStatus::Failed,
        }
    }
    unique_path(dir, stem, ext)
}

fn place_with_transcript(
    dir: &Path,
    stem: &str,
    ext: &str,
    text: &str,
    created: &mut Vec<PathBuf>,
    video_dir: &mut Option<PathBuf>,
) -> std::io::Result<PathBuf> {
    let folder = dir.join(sanitize_filename(stem));
    let made_folder = !folder.exists();
    std::fs::create_dir_all(&folder)?;
    // A stem that is free for both files, so neither an earlier media file nor an earlier
    // transcript in a reused folder is overwritten.
    let name = |n: u32| if n == 0 { stem.to_string() } else { format!("{stem} ({n})") };
    let free = (0u32..)
        .map(name)
        .find(|s| !folder.join(format!("{s}.{ext}")).exists() && !folder.join(format!("{s}.transcript.txt")).exists())
        .expect("an unused name always exists");
    let transcript = folder.join(format!("{free}.transcript.txt"));
    if let Err(e) = std::fs::write(&transcript, text) {
        let _ = std::fs::remove_file(&transcript);
        if made_folder {
            let _ = std::fs::remove_dir(&folder);
        }
        return Err(e);
    }
    if made_folder {
        *video_dir = Some(folder.clone());
    }
    created.push(transcript);
    Ok(folder.join(format!("{free}.{ext}")))
}

/// `Song.mkv` → `Song.video.part` in the same folder.
fn part_path(out: &Path, which: &str) -> PathBuf {
    let stem = out.file_stem().unwrap_or_default().to_string_lossy();
    out.with_file_name(format!("{stem}.{which}.part"))
}

/// Extra wait after `available_at`, in case our clock is slightly ahead of YouTube's.
const AVAILABLE_MARGIN_SECS: f64 = 1.0;

/// How long to wait before the streams can be requested: YouTube answers 403 to requests made
/// before a format's `available_at` (yt-dlp sleeps for the same reason). `now` is Unix seconds.
fn stream_wait(formats: &[&RawFormat], now: f64) -> Duration {
    let latest = formats.iter().filter_map(|f| f.available_at).fold(f64::MIN, f64::max);
    if latest <= now {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(latest - now + AVAILABLE_MARGIN_SECS)
}

/// Waits until every format is available, or returns `Cancelled`.
async fn wait_for_streams(formats: &[&RawFormat], cancel: &CancellationToken) -> Result<(), EngineError> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    let wait = stream_wait(formats, now);
    if wait.is_zero() {
        return Ok(());
    }
    tokio::select! {
        _ = cancel.cancelled() => Err(EngineError::Cancelled),
        _ = tokio::time::sleep(wait) => Ok(()),
    }
}

fn check(cancel: &CancellationToken) -> Result<(), EngineError> {
    if cancel.is_cancelled() {
        Err(EngineError::Cancelled)
    } else {
        Ok(())
    }
}

async fn remove_parts(parts: &[PathBuf]) {
    for p in parts {
        let _ = tokio::fs::remove_file(p).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use tokio::sync::mpsc::unbounded_channel;
    use tokio_util::sync::CancellationToken;

    use crate::error::EngineError;
    use crate::select::{select_audio, select_video};
    use crate::testing::{FakeBackend, Stage, SYNTH};
    use crate::types::{DownloadJob, DownloadKind, JobEvent, JobEventKind, JobId, Phase, Probed, Quality, TranscriptStatus};
    use crate::ytdlp::parse_info;
    use crate::Engine;

    fn video() -> DownloadKind {
        DownloadKind::Video { quality: Quality::Best } // 1080p60, vp9 -> mkv
    }

    /// Runs one job to completion (cancelling after `cancel_after` if given) and returns its events.
    async fn run(fake: &FakeBackend, kind: DownloadKind, folder: &Path, cancel_after: Option<Duration>) -> Vec<JobEvent> {
        let (tx, mut rx) = unbounded_channel();
        let cancel = CancellationToken::new();
        if let Some(d) = cancel_after {
            let c = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(d).await;
                c.cancel();
            });
        }
        let job = DownloadJob { url: "u".into(), kind, folder: folder.to_path_buf(), subfolder: None, prefix: None, transcript: false };
        run_job(fake, JobId(1), job, cancel, &tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        events
    }

    fn phases(events: &[JobEvent]) -> Vec<Phase> {
        events
            .iter()
            .filter_map(|e| match e.kind {
                JobEventKind::Phase { phase } => Some(phase),
                _ => None,
            })
            .collect()
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn done_path(events: &[JobEvent]) -> PathBuf {
        match &events.last().unwrap().kind {
            JobEventKind::Done { path, .. } => path.clone(),
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn video_job_event_order() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::new(), video(), dir.path(), None).await;
        assert_eq!(phases(&ev), [Phase::Probing, Phase::DownloadingVideo, Phase::DownloadingAudio, Phase::Merging]);
        assert!(done_path(&ev).ends_with("Synthetic Video.mkv"));
        assert_eq!(ev.iter().filter(|e| e.is_terminal()).count(), 1);
        assert!(ev.iter().all(|e| e.job_id == JobId(1)));
        assert!(ev.iter().any(|e| e.kind == JobEventKind::Progress { done: 100, total: Some(100) }));
    }

    #[tokio::test]
    async fn mp3_job_event_order() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::new(), DownloadKind::Mp3, dir.path(), None).await;
        assert_eq!(phases(&ev), [Phase::Probing, Phase::DownloadingAudio, Phase::Converting]);
        assert!(done_path(&ev).ends_with("Synthetic Video.mp3"));
    }

    #[tokio::test]
    async fn parts_removed_after_success() {
        let dir = tempfile::tempdir().unwrap();
        run(&FakeBackend::new(), video(), dir.path(), None).await;
        assert_eq!(files(dir.path()), ["Synthetic Video.mkv"]);
    }

    #[tokio::test]
    async fn existing_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Synthetic Video.mkv"), b"mine").unwrap();
        let ev = run(&FakeBackend::new(), video(), dir.path(), None).await;
        assert!(done_path(&ev).ends_with("Synthetic Video (1).mkv"));
        assert_eq!(std::fs::read(dir.path().join("Synthetic Video.mkv")).unwrap(), b"mine");
    }

    #[tokio::test]
    async fn cancel_during_download_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::blocking(Stage::Download), video(), dir.path(), Some(Duration::from_millis(50))).await;
        assert_eq!(ev.last().unwrap().kind, JobEventKind::Cancelled);
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn cancel_during_merge_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::blocking(Stage::Ffmpeg), video(), dir.path(), Some(Duration::from_millis(50))).await;
        assert_eq!(ev.last().unwrap().kind, JobEventKind::Cancelled);
        assert_eq!(ev.iter().filter(|e| e.is_terminal()).count(), 1);
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn failure_reports_message_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::failing(Stage::Download), video(), dir.path(), None).await;
        assert!(matches!(&ev.last().unwrap().kind, JobEventKind::Failed { msg } if !msg.is_empty()));
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn ffmpeg_failure_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::failing(Stage::Ffmpeg), DownloadKind::Mp3, dir.path(), None).await;
        assert!(matches!(&ev.last().unwrap().kind, JobEventKind::Failed { .. }));
        assert!(files(dir.path()).is_empty());
    }

    /// SYNTH with the best audio (251) not available for a long time.
    fn synth_not_available_yet() -> &'static str {
        Box::leak(
            SYNTH
                .replace(r#""format_id":"251""#, r#""format_id":"251","available_at":9999999999"#)
                .into_boxed_str(),
        )
    }

    #[test]
    fn wait_until_latest_available_at_plus_margin() {
        let info = parse_info(synth_not_available_yet()).unwrap();
        let audio = select_audio(&info).unwrap();
        let video = select_video(&info, 1080, 60).unwrap(); // no available_at
        assert_eq!(stream_wait(&[video], 100.0), Duration::ZERO);
        assert_eq!(stream_wait(&[video, audio], 9999999999.0 - 3.0), Duration::from_secs(4)); // 3 s + 1 s margin
        assert_eq!(stream_wait(&[audio], 9999999999.0 + 10.0), Duration::ZERO); // already available
    }

    #[tokio::test]
    async fn waits_for_streams_and_cancel_works_during_wait() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend { json: synth_not_available_yet(), ..FakeBackend::new() };
        let ev = run(&fake, DownloadKind::Mp3, dir.path(), Some(Duration::from_millis(50))).await;
        assert_eq!(ev.last().unwrap().kind, JobEventKind::Cancelled);
        assert_eq!(fake.download_calls.load(Ordering::SeqCst), 0, "must not request a stream before available_at");
    }

    #[tokio::test]
    async fn missing_folder_fails_before_download() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend::new();
        let ev = run(&fake, video(), &dir.path().join("gone"), None).await;
        assert!(matches!(&ev.last().unwrap().kind, JobEventKind::Failed { msg } if msg.contains("Choose another folder")));
        assert_eq!(fake.download_calls.load(Ordering::SeqCst), 0);
    }

    /// Runs a job through `run_job` and returns (outcome, events).
    async fn run_placed(
        fake: &FakeBackend,
        folder: &Path,
        subfolder: Option<&str>,
        prefix: Option<&str>,
        cancel: CancellationToken,
    ) -> (JobOutcome, Vec<JobEvent>) {
        let (tx, mut rx) = unbounded_channel();
        let job = DownloadJob {
            url: "u".into(),
            kind: video(),
            folder: folder.to_path_buf(),
            subfolder: subfolder.map(str::to_string),
            prefix: prefix.map(str::to_string),
            transcript: false,
        };
        let outcome = run_job(fake, JobId(1), job, cancel, &tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        (outcome, events)
    }

    #[tokio::test]
    async fn best_quality_video_job() {
        let dir = tempfile::tempdir().unwrap();
        let ev = run(&FakeBackend::new(), DownloadKind::Video { quality: Quality::Best }, dir.path(), None).await;
        assert!(done_path(&ev).ends_with("Synthetic Video.mkv"));
    }

    #[tokio::test]
    async fn playlist_job_goes_to_numbered_subfolder() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) = run_placed(&FakeBackend::new(), dir.path(), Some("Road Trip"), Some("01"), CancellationToken::new()).await;
        let JobOutcome::Done { path, .. } = outcome else { panic!("expected Done") };
        assert_eq!(path, dir.path().join("Road Trip").join("01 - Synthetic Video.mkv"));
        assert!(path.is_file());
    }

    #[tokio::test]
    async fn playlist_job_reuses_folder_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("Road Trip");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("01 - Synthetic Video.mkv"), b"mine").unwrap();
        let (outcome, _) = run_placed(&FakeBackend::new(), dir.path(), Some("Road Trip"), Some("01"), CancellationToken::new()).await;
        let JobOutcome::Done { path, .. } = outcome else { panic!("expected Done") };
        assert!(path.ends_with("01 - Synthetic Video (1).mkv"));
        assert_eq!(std::fs::read(sub.join("01 - Synthetic Video.mkv")).unwrap(), b"mine");
    }

    #[tokio::test]
    async fn playlist_folder_name_is_sanitized() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) = run_placed(&FakeBackend::new(), dir.path(), Some("a/b:c"), None, CancellationToken::new()).await;
        let JobOutcome::Done { path, .. } = outcome else { panic!("expected Done") };
        assert_eq!(path, dir.path().join("abc").join("Synthetic Video.mkv"));

        let (outcome, _) = run_placed(&FakeBackend::new(), dir.path(), Some("???"), None, CancellationToken::new()).await;
        let JobOutcome::Done { path, .. } = outcome else { panic!("expected Done") };
        assert_eq!(path, dir.path().join("download").join("Synthetic Video.mkv"));
    }

    #[tokio::test]
    async fn failed_playlist_job_removes_empty_subfolder_only() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) =
            run_placed(&FakeBackend::failing(Stage::Download), dir.path(), Some("Road Trip"), Some("01"), CancellationToken::new()).await;
        assert!(matches!(outcome, JobOutcome::Failed(_)));
        assert!(!dir.path().join("Road Trip").exists());

        // A folder that already holds a file is kept.
        let sub = dir.path().join("Road Trip");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("02 - Other.mkv"), b"mine").unwrap();
        let (outcome, _) =
            run_placed(&FakeBackend::failing(Stage::Download), dir.path(), Some("Road Trip"), Some("01"), CancellationToken::new()).await;
        assert!(matches!(outcome, JobOutcome::Failed(_)));
        assert!(sub.join("02 - Other.mkv").is_file());
    }

    #[tokio::test]
    async fn cancelled_playlist_job_removes_empty_subfolder() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.cancel();
        });
        let (outcome, _) = run_placed(&FakeBackend::blocking(Stage::Download), dir.path(), Some("Road Trip"), Some("01"), cancel).await;
        assert!(matches!(outcome, JobOutcome::Cancelled));
        assert!(!dir.path().join("Road Trip").exists());
    }

    #[tokio::test]
    async fn run_job_returns_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, ev) = run_placed(&FakeBackend::new(), dir.path(), None, None, CancellationToken::new()).await;
        assert!(matches!(&outcome, JobOutcome::Done { path: p, .. } if *p == done_path(&ev)));

        let (outcome, _) = run_placed(&FakeBackend::new(), &dir.path().join("gone"), None, None, CancellationToken::new()).await;
        assert!(matches!(outcome, JobOutcome::Failed(EngineError::Folder(_))));

        let cancel = CancellationToken::new();
        cancel.cancel();
        let (outcome, _) = run_placed(&FakeBackend::new(), dir.path(), None, None, cancel).await;
        assert!(matches!(outcome, JobOutcome::Cancelled));
    }

    #[tokio::test]
    async fn engine_start_returns_unique_ids_and_cancel_unknown_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::with_backend(FakeBackend::new());
        let job = DownloadJob { url: "u".into(), kind: DownloadKind::Mp3, folder: dir.path().to_path_buf(), subfolder: None, prefix: None, transcript: false };
        let (tx, _rx) = unbounded_channel();
        let a = engine.start(job.clone(), tx.clone());
        let b = engine.start(job, tx);
        assert_ne!(a, b);
        engine.cancel(JobId(999));
    }

    #[tokio::test]
    async fn engine_cancel_stops_its_job() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::with_backend(FakeBackend::blocking(Stage::Download));
        let job = DownloadJob { url: "u".into(), kind: DownloadKind::Mp3, folder: dir.path().to_path_buf(), subfolder: None, prefix: None, transcript: false };
        let (tx, mut rx) = unbounded_channel();
        let id = engine.start(job, tx);
        tokio::time::sleep(Duration::from_millis(50)).await;
        engine.cancel(id);
        let last = tokio::time::timeout(Duration::from_secs(2), async {
            let mut last = None;
            while let Some(e) = rx.recv().await {
                last = Some(e);
            }
            last
        })
        .await
        .expect("job should end after cancel");
        assert_eq!(last.unwrap().kind, JobEventKind::Cancelled);
    }

    // ---- transcripts ----

    /// Runs a transcript-on job through `run_job`.
    async fn run_transcript(
        fake: &FakeBackend,
        kind: DownloadKind,
        folder: &Path,
        subfolder: Option<&str>,
        prefix: Option<&str>,
        cancel: CancellationToken,
    ) -> (JobOutcome, Vec<JobEvent>) {
        let (tx, mut rx) = unbounded_channel();
        let job = DownloadJob {
            url: "u".into(),
            kind,
            folder: folder.to_path_buf(),
            subfolder: subfolder.map(str::to_string),
            prefix: prefix.map(str::to_string),
            transcript: true,
        };
        let outcome = run_job(fake, JobId(1), job, cancel, &tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        (outcome, events)
    }

    fn status_of(outcome: &JobOutcome) -> TranscriptStatus {
        match outcome {
            JobOutcome::Done { transcript, .. } => *transcript,
            other => panic!("expected Done, got {other:?}"),
        }
    }

    /// SYNTH with its uploaded captions hidden, so the video has none.
    fn synth_without_captions() -> &'static str {
        Box::leak(SYNTH.replace(r#""subtitles":"#, r#""x_subtitles":"#).into_boxed_str())
    }

    /// Cancels `cancel` shortly after the test starts.
    fn cancel_soon(cancel: &CancellationToken) {
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.cancel();
        });
    }

    #[tokio::test]
    async fn transcript_off_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend::new();
        let ev = run(&fake, video(), dir.path(), None).await;
        assert_eq!(files(dir.path()), ["Synthetic Video.mkv"]);
        assert!(matches!(ev.last().unwrap().kind, JobEventKind::Done { transcript: TranscriptStatus::Off, .. }));
        assert_eq!(fake.fetch_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn single_video_gets_folder_with_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) = run_transcript(&FakeBackend::new(), video(), dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::Saved);
        assert_eq!(files(dir.path()), ["Synthetic Video"]);
        let folder = dir.path().join("Synthetic Video");
        assert_eq!(files(&folder), ["Synthetic Video.mkv", "Synthetic Video.transcript.txt"]);
        let JobOutcome::Done { path, .. } = outcome else { unreachable!() };
        assert_eq!(path, folder.join("Synthetic Video.mkv"));
        let text = std::fs::read_to_string(folder.join("Synthetic Video.transcript.txt")).unwrap();
        assert!(text.starts_with("Title: Synthetic Video\nChannel: Test Channel"), "{text}");
        assert!(text.contains("Transcript: English (uploaded)"));
    }

    #[tokio::test]
    async fn playlist_video_gets_nested_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) =
            run_transcript(&FakeBackend::new(), video(), dir.path(), Some("PL"), Some("01"), CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::Saved);
        let folder = dir.path().join("PL").join("01 - Synthetic Video");
        assert_eq!(files(&folder), ["01 - Synthetic Video.mkv", "01 - Synthetic Video.transcript.txt"]);
    }

    #[tokio::test]
    async fn mp3_gets_transcript_too() {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) = run_transcript(&FakeBackend::new(), DownloadKind::Mp3, dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::Saved);
        assert_eq!(files(&dir.path().join("Synthetic Video")), ["Synthetic Video.mp3", "Synthetic Video.transcript.txt"]);
    }

    #[tokio::test]
    async fn no_captions_downloads_flat() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend { json: synth_without_captions(), ..FakeBackend::new() };
        let (outcome, _) = run_transcript(&fake, video(), dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::None);
        assert_eq!(files(dir.path()), ["Synthetic Video.mkv"]);
        assert_eq!(fake.fetch_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn empty_transcript_downloads_flat() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend { captions: Some(r#"{"events":[]}"#), ..FakeBackend::new() };
        let (outcome, _) = run_transcript(&fake, video(), dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::None);
        assert_eq!(files(dir.path()), ["Synthetic Video.mkv"]);
    }

    #[tokio::test]
    async fn caption_fetch_failure_downloads_flat() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend { captions_fail: true, ..FakeBackend::new() };
        let (outcome, _) = run_transcript(&fake, video(), dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::Failed);
        assert_eq!(files(dir.path()), ["Synthetic Video.mkv"]);
    }

    #[tokio::test]
    async fn cancel_during_caption_fetch_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel_soon(&cancel);
        let fake = FakeBackend::blocking(Stage::Captions);
        let (outcome, _) = run_transcript(&fake, video(), dir.path(), Some("PL"), Some("01"), cancel).await;
        assert!(matches!(outcome, JobOutcome::Cancelled));
        assert_eq!(fake.fetch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fake.download_calls.load(Ordering::SeqCst), 0);
        assert!(!dir.path().join("PL").exists());
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn cancel_after_transcript_removes_it_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel_soon(&cancel);
        let fake = FakeBackend::blocking(Stage::Download);
        let (outcome, _) = run_transcript(&fake, video(), dir.path(), Some("PL"), Some("01"), cancel).await;
        assert!(matches!(outcome, JobOutcome::Cancelled));
        assert_eq!(fake.download_calls.load(Ordering::SeqCst), 1, "the job must have got as far as downloading");
        assert!(files(dir.path()).is_empty(), "{:?}", files(dir.path()));
    }

    #[tokio::test]
    async fn second_download_reuses_folder_with_matching_names() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend::new();
        for _ in 0..2 {
            run_transcript(&fake, video(), dir.path(), None, None, CancellationToken::new()).await;
        }
        assert_eq!(files(dir.path()), ["Synthetic Video"]);
        assert_eq!(
            files(&dir.path().join("Synthetic Video")),
            [
                "Synthetic Video (1).mkv",
                "Synthetic Video (1).transcript.txt",
                "Synthetic Video.mkv",
                "Synthetic Video.transcript.txt"
            ]
        );
    }

    #[tokio::test]
    async fn existing_transcript_is_never_overwritten_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Synthetic Video");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("Synthetic Video.transcript.txt"), "marker").unwrap();

        // Cancelled job: the earlier transcript survives.
        let cancel = CancellationToken::new();
        cancel_soon(&cancel);
        let (outcome, _) = run_transcript(&FakeBackend::blocking(Stage::Download), video(), dir.path(), None, None, cancel).await;
        assert!(matches!(outcome, JobOutcome::Cancelled));
        assert_eq!(std::fs::read_to_string(folder.join("Synthetic Video.transcript.txt")).unwrap(), "marker");
        assert_eq!(files(&folder), ["Synthetic Video.transcript.txt"]);

        // Completed job: the new pair gets the suffix.
        let (outcome, _) = run_transcript(&FakeBackend::new(), video(), dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::Saved);
        assert_eq!(std::fs::read_to_string(folder.join("Synthetic Video.transcript.txt")).unwrap(), "marker");
        assert_eq!(files(&folder), ["Synthetic Video (1).mkv", "Synthetic Video (1).transcript.txt", "Synthetic Video.transcript.txt"]);
    }

    #[tokio::test]
    async fn unusable_video_folder_downloads_flat_with_failed_status() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Synthetic Video"), b"a file in the way").unwrap();
        let (outcome, _) = run_transcript(&FakeBackend::new(), video(), dir.path(), None, None, CancellationToken::new()).await;
        assert_eq!(status_of(&outcome), TranscriptStatus::Failed);
        let JobOutcome::Done { path, .. } = outcome else { unreachable!() };
        assert_eq!(path, dir.path().join("Synthetic Video.mkv"));
        assert_eq!(files(dir.path()), ["Synthetic Video", "Synthetic Video.mkv"]);
    }

    #[tokio::test]
    async fn engine_probe_returns_video_info() {
        let engine = Engine::with_backend(FakeBackend::new());
        let Probed::Video { info } = engine.probe("u").await.unwrap() else { panic!("expected a video") };
        assert_eq!(info.title, "Synthetic Video");
        assert_eq!(info.video_options.len(), 4);
    }
}
