//! Turns a video's caption data into the plain-text transcript saved next to the video.
//!
//! Confirmed against real `yt-dlp -J` output (yt-dlp 2026.10.26):
//! - Uploaded captions are in `subtitles`, keyed by language (`en`, `en-US`, ...).
//! - YouTube's auto-generated captions are in `automatic_captions`. The original-language track
//!   is keyed `<lang>-orig` (`en-orig`, `nl-orig`); every other key there is a machine translation.
//!   For an English video the plain `en` key holds the same text as `en-orig`.
//! - A video with only auto captions can have `language` missing (null); the `-orig` key then
//!   gives the language.
//! - Each track lists several formats; the entry with `ext == "json3"` carries the timed text.
//!   Its `url` could be fetched directly over plain HTTP, with no extra headers.

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::backend::Backend;
use crate::error::EngineError;
use crate::types::TranscriptStatus;
use crate::ytdlp::{RawCaption, RawInfo};

/// A line closes at a sentence end once it spans at least this long.
const SOFT_MS: u64 = 8_000;
/// A line closes regardless of punctuation once it spans at least this long.
const HARD_MS: u64 = 15_000;

/// The caption file chosen for a video.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CaptionTrack {
    pub url: String,
    /// yt-dlp's key for the track, e.g. `en-US` or `en-orig`.
    pub lang: String,
    pub name: Option<String>,
    /// True for YouTube's auto-generated captions.
    pub auto: bool,
}

/// One piece of caption text and when it starts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Cue {
    pub start_ms: u64,
    pub text: String,
}

/// The `json3` entry of a track, as a `CaptionTrack`.
fn json3_entry(key: &str, entries: &[RawCaption], auto: bool) -> Option<CaptionTrack> {
    let e = entries.iter().find(|e| e.ext.as_deref() == Some("json3") && e.url.is_some())?;
    Some(CaptionTrack { url: e.url.clone()?, lang: key.to_string(), name: e.name.clone(), auto })
}

/// Picks the caption track in the video's own language: uploaded captions if present, else the
/// auto-generated original. Machine translations are never chosen. `None` when the original
/// language is unknown or the matching track has no `json3` file.
pub(crate) fn choose_track(info: &RawInfo) -> Option<CaptionTrack> {
    let base = |k: &str| k.split('-').next().unwrap_or(k).to_string();
    let orig_key = info.automatic_captions.keys().filter(|k| k.ends_with("-orig")).min();
    let lang = info
        .language
        .as_deref()
        .or_else(|| orig_key.map(|k| k.trim_end_matches("-orig")))
        .filter(|l| !l.is_empty())?;
    let lang_base = base(lang);

    let mut uploaded: Vec<&String> = info.subtitles.keys().filter(|k| base(k) == lang_base).collect();
    // Exact key first, then other keys sharing the base code in a stable order.
    uploaded.sort_by_key(|k| (k.as_str() != lang, k.to_string()));
    // The first matching key that actually has a json3 file.
    if let Some(track) = uploaded.iter().find_map(|k| json3_entry(k, &info.subtitles[*k], false)) {
        return Some(track);
    }

    // The original auto track is the only auto track ever used when one exists: every plain key
    // beside it is a machine translation.
    if let Some(key) = orig_key {
        return json3_entry(key, &info.automatic_captions[key], true);
    }
    let auto_key = [lang, lang_base.as_str()].into_iter().find(|k| info.automatic_captions.contains_key(*k))?;
    json3_entry(auto_key, &info.automatic_captions[auto_key], true)
}

/// Fetches and renders the video's transcript. Returns the file text (only when there is any) and
/// what to report: `Saved`, `None` (no usable captions), or `Failed` (fetching or reading them
/// went wrong). Only a cancel is an error: a transcript problem must never fail the download.
pub(crate) async fn build<B: Backend>(
    backend: &B,
    info: &RawInfo,
    cancel: &CancellationToken,
) -> Result<(Option<String>, TranscriptStatus), EngineError> {
    let Some(track) = choose_track(info) else {
        return Ok((None, TranscriptStatus::None));
    };
    let raw = match backend.fetch_text(&track.url, cancel).await {
        Ok(raw) => raw,
        Err(EngineError::Cancelled) => return Err(EngineError::Cancelled),
        Err(_) => return Ok((None, TranscriptStatus::Failed)),
    };
    let Ok(cues) = parse_json3(&raw) else {
        return Ok((None, TranscriptStatus::Failed));
    };
    let lines = group_lines(&cues);
    if lines.is_empty() {
        return Ok((None, TranscriptStatus::None));
    }
    Ok((Some(render(info, &track, &lines)), TranscriptStatus::Saved))
}

#[derive(Deserialize)]
struct Json3 {
    #[serde(default)]
    events: Vec<Json3Event>,
}

#[derive(Deserialize)]
struct Json3Event {
    #[serde(rename = "tStartMs", default)]
    start_ms: u64,
    #[serde(default)]
    segs: Vec<Json3Seg>,
}

#[derive(Deserialize)]
struct Json3Seg {
    #[serde(default)]
    utf8: String,
}

/// Reads YouTube's `json3` caption format into cues: each event's segments joined, whitespace
/// collapsed, empty events skipped.
pub(crate) fn parse_json3(json: &str) -> Result<Vec<Cue>, EngineError> {
    let parsed: Json3 = serde_json::from_str(json)
        .map_err(|_| EngineError::YtDlp("couldn't read caption data".into()))?;
    Ok(parsed
        .events
        .into_iter()
        .filter_map(|e| {
            let joined: String = e.segs.iter().map(|s| s.utf8.as_str()).collect();
            let text = joined.split_whitespace().collect::<Vec<_>>().join(" ");
            (!text.is_empty()).then_some(Cue { start_ms: e.start_ms, text })
        })
        .collect())
}

/// True when `line` ends with `text` at a word boundary.
fn ends_with_words(line: &str, text: &str) -> bool {
    line == text || line.strip_suffix(text).is_some_and(|rest| rest.ends_with(' '))
}

/// Joins cues into lines of a few seconds each: repeated (rolling) caption text is dropped, and a
/// line ends at a sentence end once it spans `SOFT_MS`, or at `HARD_MS` regardless.
/// A line starts when its first cue does.
pub(crate) fn group_lines(cues: &[Cue]) -> Vec<Cue> {
    let mut lines = Vec::new();
    let mut current: Option<Cue> = None;
    let mut previous: Option<&str> = None;

    for cue in cues {
        let repeat = previous == Some(cue.text.as_str())
            || current.as_ref().is_some_and(|l| ends_with_words(&l.text, &cue.text));
        previous = Some(&cue.text);
        if repeat {
            continue;
        }
        let line = current.get_or_insert_with(|| Cue { start_ms: cue.start_ms, text: String::new() });
        if !line.text.is_empty() {
            line.text.push(' ');
        }
        line.text.push_str(&cue.text);

        let span = cue.start_ms.saturating_sub(line.start_ms);
        let sentence_end = line.text.ends_with(['.', '?', '!']);
        if span >= HARD_MS || (span >= SOFT_MS && sentence_end) {
            lines.extend(current.take());
        }
    }
    lines.extend(current);
    lines
}

/// `[mm:ss]`, or `[h:mm:ss]` for hour-long videos.
fn timestamp(start_ms: u64, hours: bool) -> String {
    let s = start_ms / 1000;
    if hours {
        format!("[{}:{:02}:{:02}]", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("[{:02}:{:02}]", s / 60, s % 60)
    }
}

/// `YYYYMMDD` as `YYYY-MM-DD`; `None` for anything else.
fn format_upload_date(raw: &str) -> Option<String> {
    (raw.len() == 8 && raw.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{}-{}-{}", &raw[..4], &raw[4..6], &raw[6..]))
}

/// The transcript file text: a header an AI can cite, a blank line, then one timestamped line per
/// entry of `lines`. Header lines with a missing value are left out.
pub(crate) fn render(info: &RawInfo, track: &CaptionTrack, lines: &[Cue]) -> String {
    let mut out = String::new();
    if !info.title.is_empty() {
        out.push_str(&format!("Title: {}\n", info.title));
    }
    let channel = info.channel.as_deref().filter(|c| !c.is_empty());
    let date = info.upload_date.as_deref().and_then(format_upload_date);
    match (channel, date) {
        (Some(c), Some(d)) => out.push_str(&format!("Channel: {c} · Uploaded {d}\n")),
        (Some(c), None) => out.push_str(&format!("Channel: {c}\n")),
        (None, Some(d)) => out.push_str(&format!("Uploaded: {d}\n")),
        (None, None) => {}
    }
    if let Some(url) = info.webpage_url.as_deref().filter(|u| !u.is_empty()) {
        out.push_str(&format!("URL: {url}\n"));
    }
    let name = track.name.as_deref().map(|n| match n.strip_suffix(')').and_then(|_| n.rfind(" (")) {
        Some(i) => n[..i].trim_end(),
        None => n,
    });
    let language = name.filter(|n| !n.is_empty()).unwrap_or(&track.lang);
    let kind = if track.auto { "auto-generated" } else { "uploaded" };
    out.push_str(&format!("Transcript: {language} ({kind})\n\n"));

    let hours = info.duration.is_some_and(|d| d >= 3600.0);
    for line in lines {
        out.push_str(&format!("{} {}\n", timestamp(line.start_ms, hours), line.text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPLOADED: &str = include_str!("../tests/fixtures/captions_uploaded.json3");
    const AUTO: &str = include_str!("../tests/fixtures/captions_auto.json3");

    fn info(json: &str) -> RawInfo {
        serde_json::from_str(json).unwrap()
    }

    /// A track list with a `json3` and a `vtt` entry per key.
    fn tracks(keys: &[&str]) -> String {
        let one = |k: &str| {
            format!(
                r#""{k}":[{{"ext":"vtt","url":"https://x/{k}.vtt"}},{{"ext":"json3","url":"https://x/{k}.json3","name":"N {k}"}}]"#
            )
        };
        format!("{{{}}}", keys.iter().map(|k| one(k)).collect::<Vec<_>>().join(","))
    }

    fn video(language: Option<&str>, subs: &[&str], auto: &[&str]) -> RawInfo {
        let lang = language.map_or("null".to_string(), |l| format!("\"{l}\""));
        info(&format!(
            r#"{{"language":{lang},"subtitles":{},"automatic_captions":{}}}"#,
            tracks(subs),
            tracks(auto)
        ))
    }

    #[test]
    fn prefers_uploaded_in_original_language() {
        let t = choose_track(&video(Some("en"), &["en-US", "es"], &["en-orig"])).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("en-US", false));
        assert_eq!(t.url, "https://x/en-US.json3");
        assert_eq!(t.name.as_deref(), Some("N en-US"));
    }

    #[test]
    fn prefers_original_auto_over_foreign_upload() {
        let t = choose_track(&video(Some("en"), &["es"], &["en-orig", "es", "fr"])).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("en-orig", true));
    }

    #[test]
    fn uses_orig_marker_when_language_missing() {
        let t = choose_track(&video(None, &[], &["de-orig", "en"])).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("de-orig", true));
    }

    #[test]
    fn only_translations_is_none() {
        assert_eq!(choose_track(&video(None, &[], &["en", "fr"])), None);
    }

    #[test]
    fn no_json3_entry_is_none() {
        let i = info(r#"{"language":"en","subtitles":{"en":[{"ext":"vtt","url":"https://x/en.vtt"}]}}"#);
        assert_eq!(choose_track(&i), None);
    }

    #[test]
    fn uploaded_falls_through_to_next_key_with_json3() {
        let i = info(
            r#"{"language":"en","subtitles":{"en":[{"ext":"vtt","url":"https://x/en.vtt"}],"en-US":[{"ext":"json3","url":"https://x/en-US.json3"}]}}"#,
        );
        let t = choose_track(&i).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("en-US", false));
    }

    #[test]
    fn exact_language_match_beats_regional() {
        let t = choose_track(&video(Some("en"), &["en-US", "en"], &[])).unwrap();
        assert_eq!(t.lang, "en");
    }

    #[test]
    fn orig_wins_when_language_metadata_disagrees() {
        let t = choose_track(&video(Some("en"), &[], &["es-orig", "en", "fr"])).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("es-orig", true));
    }

    #[test]
    fn regional_language_matches_base_codes() {
        let t = choose_track(&video(Some("en-US"), &[], &["en-orig", "en", "de"])).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("en-orig", true));
    }

    #[test]
    fn regional_language_matches_uploaded_base() {
        let t = choose_track(&video(Some("en-US"), &["en"], &[])).unwrap();
        assert_eq!((t.lang.as_str(), t.auto), ("en", false));
    }

    #[test]
    fn parses_uploaded_fixture() {
        let cues = parse_json3(UPLOADED).unwrap();
        assert!(!cues.is_empty());
        assert!(cues.windows(2).all(|w| w[0].start_ms <= w[1].start_ms));
        assert_eq!(cues[0].text, "Good morning. How are you?");
        // Line breaks inside a caption become single spaces.
        assert!(cues.iter().any(|c| c.text.starts_with("There have been three themes running")));
    }

    #[test]
    fn bad_json_is_a_read_error() {
        match parse_json3("not json") {
            Err(EngineError::YtDlp(m)) => assert_eq!(m, "couldn't read caption data"),
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn empty_json3_yields_no_lines() {
        assert!(group_lines(&parse_json3(r#"{"events":[]}"#).unwrap()).is_empty());
        let only_breaks = r#"{"events":[{"tStartMs":0},{"tStartMs":5,"segs":[{"utf8":"\n"}]},{"tStartMs":9,"segs":[{"utf8":" \n "}]}]}"#;
        assert!(group_lines(&parse_json3(only_breaks).unwrap()).is_empty());
    }

    /// The first five-word run of `a` that also appears in `b`, if any.
    fn shared_run(a: &str, b: &str) -> Option<String> {
        let (aw, bw): (Vec<_>, Vec<_>) = (a.split(' ').collect(), b.split(' ').collect());
        aw.windows(5).map(|w| w.join(" ")).find(|run| bw.windows(5).any(|v| v.join(" ") == *run))
    }

    #[test]
    fn auto_fixture_has_no_repeated_text() {
        let lines = group_lines(&parse_json3(AUTO).unwrap());
        assert!(lines.len() > 1);
        for pair in lines.windows(2) {
            assert_eq!(shared_run(&pair[0].text, &pair[1].text), None, "{pair:?}");
        }
    }

    #[test]
    fn rolling_captions_are_not_repeated() {
        let cue = |start_ms, text: &str| Cue { start_ms, text: text.into() };
        let lines = group_lines(&[
            cue(0, "so we went to the"),
            cue(2000, "so we went to the"),
            cue(4000, "the"),
            cue(6000, "market today"),
        ]);
        assert_eq!(lines, vec![cue(0, "so we went to the market today")]);
    }

    #[test]
    fn groups_on_sentence_end_after_soft_limit() {
        let cue = |start_ms, text: &str| Cue { start_ms, text: text.into() };
        let lines = group_lines(&[cue(0, "Hi."), cue(3000, "there"), cue(9000, "Next one."), cue(9500, "More")]);
        assert_eq!(lines, vec![cue(0, "Hi. there Next one."), cue(9500, "More")]);
    }

    #[test]
    fn hard_limit_breaks_without_punctuation() {
        // Distinct words: identical consecutive cues would be dropped as repeats.
        let cues: Vec<Cue> = (0..=19).map(|i| Cue { start_ms: i * 2000, text: format!("w{i}") }).collect();
        let starts: Vec<u64> = group_lines(&cues).iter().map(|l| l.start_ms).collect();
        assert_eq!(starts, vec![0, 18_000, 36_000]);
    }

    fn meta(duration: Option<f64>) -> RawInfo {
        let d = duration.map_or("null".to_string(), |d| d.to_string());
        info(&format!(
            r#"{{"title":"T","channel":"C","upload_date":"20070107","webpage_url":"https://y/w","duration":{d}}}"#
        ))
    }

    fn track(name: Option<&str>, auto: bool) -> CaptionTrack {
        CaptionTrack { url: "u".into(), lang: "en".into(), name: name.map(Into::into), auto }
    }

    #[test]
    fn timestamps_switch_to_hours() {
        let cue = |start_ms| Cue { start_ms, text: "x".into() };
        let t = track(None, false);
        assert!(render(&meta(Some(3599.0)), &t, &[cue(3_599_000)]).contains("\n[59:59] x\n"));
        let long = render(&meta(Some(3600.0)), &t, &[cue(3_725_000), cue(5000)]);
        assert!(long.contains("\n[1:02:05] x\n[0:00:05] x\n"), "{long}");
    }

    #[test]
    fn header_full_and_missing_values() {
        let lines = [Cue { start_ms: 7000, text: "Hello.".into() }];
        let full = render(&meta(Some(60.0)), &track(Some("English"), false), &lines);
        assert_eq!(
            full,
            "Title: T\nChannel: C · Uploaded 2007-01-07\nURL: https://y/w\nTranscript: English (uploaded)\n\n[00:07] Hello.\n"
        );
        let sparse = info(r#"{"title":"T","webpage_url":"https://y/w"}"#);
        let text = render(&sparse, &track(Some("English"), false), &lines);
        assert_eq!(
            text,
            "Title: T\nURL: https://y/w\nTranscript: English (uploaded)\n\n[00:07] Hello.\n"
        );
        assert!(!text.contains("Channel:"));
    }

    #[test]
    fn header_language_and_kind() {
        let head = |t: &CaptionTrack| render(&meta(None), t, &[]).lines().nth(3).unwrap().to_string();
        assert_eq!(head(&track(Some("English (auto-generated)"), true)), "Transcript: English (auto-generated)");
        assert_eq!(head(&track(Some("English (Original)"), true)), "Transcript: English (auto-generated)");
        assert_eq!(head(&track(Some("English"), false)), "Transcript: English (uploaded)");
        assert_eq!(head(&track(None, false)), "Transcript: en (uploaded)");
    }
}
