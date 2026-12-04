//! Data the engine shares with the app and frontend. The serde attributes fix the JSON shape
//! the TypeScript side mirrors (camelCase fields, `type` tags on enums).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What the UI shows after probing a URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    pub title: String,
    pub duration_secs: Option<f64>,
    pub thumbnail_url: Option<String>,
    pub video_options: Vec<VideoOption>,
    pub has_audio: bool,
}

/// One video in a playlist listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntry {
    pub url: String,
    pub title: String,
    pub index: u32,
}

/// A playlist's title and its videos, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistInfo {
    pub title: String,
    pub entries: Vec<PlaylistEntry>,
}

/// What probing a URL found: a single video or a playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Probed {
    Video { info: VideoInfo },
    Playlist { playlist: PlaylistInfo },
    /// A `watch?v=...&list=...` link: the video, plus what looking up its playlist found, so the
    /// UI can ask whether to download the whole playlist or just the video.
    VideoInPlaylist { info: VideoInfo, lookup: PlaylistLookup },
}

/// What looking up the playlist behind a `watch?v=...&list=...` link found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PlaylistLookup {
    Found { playlist: PlaylistInfo },
    Mix,
    Unavailable,
}

/// One entry in the resolution list, for example "1080p60".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoOption {
    pub label: String,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub est_size: Option<u64>,
}

/// Video at a chosen resolution, or audio converted to MP3.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DownloadKind {
    Video { quality: Quality },
    Mp3,
}

/// Which video to pick: the best available, the best at or below a height, or the smallest.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Quality {
    Best,
    UpTo { height: u32 },
    Smallest,
}

/// Everything the engine needs to run one download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadJob {
    pub url: String,
    pub kind: DownloadKind,
    pub folder: PathBuf,
    /// Folder created inside `folder` (a playlist's name); sanitized before use.
    pub subfolder: Option<String>,
    /// Put before the file name as `{prefix} - ` (a playlist position).
    pub prefix: Option<String>,
    /// Save the video's captions as a text file in a folder of its own.
    #[serde(default)]
    pub transcript: bool,
}

/// What happened to the transcript of a finished download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptStatus {
    /// Not asked for.
    Off,
    Saved,
    /// Asked for, but the video has no usable captions.
    None,
    /// Asked for, but fetching or reading the captions failed.
    Failed,
}

/// Identifies one download. Serializes as a plain number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(pub u64);

/// The step a job is on.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Probing,
    DownloadingVideo,
    DownloadingAudio,
    Merging,
    Converting,
}

/// What happened in a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum JobEventKind {
    Phase { phase: Phase },
    Progress { done: u64, total: Option<u64> },
    Done { path: PathBuf, transcript: TranscriptStatus },
    Failed { msg: String },
    Cancelled,
}

/// An event from a running job. Every event carries its job's ID so V2 can run several jobs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    pub job_id: JobId,
    pub kind: JobEventKind,
}

impl JobEvent {
    /// True for the last event a job sends: Done, Failed, or Cancelled.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.kind,
            JobEventKind::Done { .. } | JobEventKind::Failed { .. } | JobEventKind::Cancelled
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pins the JSON contract the TypeScript side mirrors.
    #[test]
    fn job_event_json_shape() {
        let e = JobEvent { job_id: JobId(7), kind: JobEventKind::Progress { done: 5, total: Some(10) } };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({"jobId":7,"kind":{"type":"progress","done":5,"total":10}})
        );
        let p = JobEvent { job_id: JobId(7), kind: JobEventKind::Phase { phase: Phase::DownloadingVideo } };
        assert_eq!(serde_json::to_value(&p).unwrap()["kind"]["phase"], "downloadingVideo");
    }

    #[test]
    fn transcript_status_json_shape() {
        let j = |s| serde_json::to_value(s).unwrap();
        assert_eq!(j(TranscriptStatus::Off), "off");
        assert_eq!(j(TranscriptStatus::Saved), "saved");
        assert_eq!(j(TranscriptStatus::None), "none");
        assert_eq!(j(TranscriptStatus::Failed), "failed");
    }

    #[test]
    fn download_kind_json_shape() {
        assert_eq!(serde_json::to_value(DownloadKind::Mp3).unwrap(), serde_json::json!({"type":"mp3"}));
    }

    #[test]
    fn quality_json_shape() {
        assert_eq!(serde_json::to_value(Quality::UpTo { height: 720 }).unwrap(), serde_json::json!({"type":"upTo","height":720}));
        assert_eq!(serde_json::to_value(Quality::Best).unwrap(), serde_json::json!({"type":"best"}));
    }

    #[test]
    fn probed_json_shape() {
        let p = Probed::Playlist {
            playlist: PlaylistInfo {
                title: "T".into(),
                entries: vec![PlaylistEntry { url: "u".into(), title: "e".into(), index: 1 }],
            },
        };
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::json!({"type":"playlist","playlist":{"title":"T","entries":[{"url":"u","title":"e","index":1}]}})
        );
        let v = Probed::Video {
            info: VideoInfo { title: "V".into(), duration_secs: None, thumbnail_url: None, video_options: vec![], has_audio: true },
        };
        let j = serde_json::to_value(&v).unwrap();
        assert_eq!(j["type"], "video");
        assert_eq!(j["info"]["title"], "V");
    }

    #[test]
    fn probed_video_in_playlist_json_shape() {
        let info = VideoInfo { title: "V".into(), duration_secs: None, thumbnail_url: None, video_options: vec![], has_audio: true };
        let p = Probed::VideoInPlaylist {
            info,
            lookup: PlaylistLookup::Found {
                playlist: PlaylistInfo { title: "T".into(), entries: vec![PlaylistEntry { url: "u".into(), title: "e".into(), index: 1 }] },
            },
        };
        let j = serde_json::to_value(&p).unwrap();
        assert_eq!(j["type"], "videoInPlaylist");
        assert_eq!(j["info"]["title"], "V");
        assert_eq!(j["lookup"], serde_json::json!({"type":"found","playlist":{"title":"T","entries":[{"url":"u","title":"e","index":1}]}}));
        assert_eq!(serde_json::to_value(PlaylistLookup::Mix).unwrap(), serde_json::json!({"type":"mix"}));
        assert_eq!(serde_json::to_value(PlaylistLookup::Unavailable).unwrap(), serde_json::json!({"type":"unavailable"}));
    }
}
