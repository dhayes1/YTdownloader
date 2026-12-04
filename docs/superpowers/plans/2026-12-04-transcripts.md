# Transcripts Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A "Transcripts" checkbox that saves each video's captions, in its own language, as a timestamped `.transcript.txt` beside the media file in a per-video folder.

**Architecture:** Pure transcript logic (track choice, `json3` parsing, de-duplication, formatting) lives in a new `engine/src/transcript.rs`. The job fetches the caption track through a new `Backend::fetch_text`, writes the transcript, then downloads media into the video's folder. A `TranscriptStatus` rides on the Done outcome through job → queue → app → row text.

**Tech Stack:** Rust (engine crate, Tauri 2 app crate `app`), TypeScript + Vitest frontend, yt-dlp JSON.

**Spec:** `docs/superpowers/specs/2026-12-04-transcripts-design.md`

## Global Constraints

- Transcript language: the video's own language; uploaded captions first, else auto-generated original — never a machine translation.
- File name `<stem>.transcript.txt`, UTF-8, next to the media file with the same `<stem>`.
- Video folder name = the media stem (`Title` or `NN - Title`), sanitized with `sanitize_filename`; existing folder reused, files inside use `unique_path`.
- No captions or transcript failure → media downloads exactly as today (no video folder); the row shows `no transcript` / `transcript failed`.
- Transcript problems never fail the job.
- Transcript fetched and written **before** media; the video folder is created only after a transcript was produced.
- No empty folders left behind on failure or cancel.
- Checkbox label `Transcripts`, applies to Video and MP3, default off, remembered (store key `transcripts`), read as each video starts.
- Timestamps `[mm:ss]`, `[h:mm:ss]` when the video is ≥ 1 hour.
- Header lines (`Title:`, `Channel: <c> · Uploaded <YYYY-MM-DD>`, `URL:`, `Transcript: <language> (uploaded|auto-generated)`) left out when their value is missing; one blank line before the body.

## Review Focus

1. A video whose only uploaded captions are in another language (e.g. an English talk with uploaded Spanish subs) must use the English auto-generated track, not the Spanish one. → Task 1 `prefers_original_auto_over_foreign_upload`.
2. A caption track that parses to nothing (music video with only `[Music]` is fine, but zero text events) → treated as "no transcript", no folder. → Task 1 `empty_json3_yields_no_lines`, Task 2 `empty_transcript_downloads_flat`.
3. `automatic_captions` holding only translations, no original marker and `language` null → no transcript rather than a random translation. → Task 1 `only_translations_is_none`.
4. Cancel while the media downloads after the transcript was written → transcript file and the video folder removed, playlist folder removed if empty. → Task 2 `cancel_after_transcript_removes_it_and_folders`.
5. Downloading the same video twice with transcripts on → same folder reused, second pair named `Title (1).mp4` / `Title (1).transcript.txt`. → Task 2 `second_download_reuses_folder_with_matching_names`.

---

### Task 1: Transcript logic (engine)

**Files:**
- Create: `engine/src/transcript.rs`
- Modify: `engine/src/ytdlp.rs` (`RawInfo`), `engine/src/lib.rs` (add `mod transcript;`)
- Create fixtures: `engine/tests/fixtures/captions_auto.json3`, `engine/tests/fixtures/captions_uploaded.json3`

**Interfaces:**
- Produces (all `pub(crate)` in `transcript.rs`):
  - `struct CaptionTrack { url: String, lang: String, name: Option<String>, auto: bool }`
  - `fn choose_track(info: &RawInfo) -> Option<CaptionTrack>`
  - `struct Cue { start_ms: u64, text: String }`
  - `fn parse_json3(json: &str) -> Result<Vec<Cue>, EngineError>` (bad JSON → `EngineError::YtDlp("couldn't read caption data".into())`; the job maps it to `TranscriptStatus::Failed`)
  - `fn group_lines(cues: &[Cue]) -> Vec<Cue>`
  - `fn render(info: &RawInfo, track: &CaptionTrack, lines: &[Cue]) -> String`
- `RawInfo` gains: `#[serde(default)] subtitles: HashMap<String, Vec<RawCaption>>`, `#[serde(default)] automatic_captions: HashMap<String, Vec<RawCaption>>`, `language: Option<String>`, `channel: Option<String>`, `upload_date: Option<String>`; new `pub struct RawCaption { ext: Option<String>, url: Option<String>, name: Option<String> }`.

- [ ] **Step 1: Capture real samples.** With yt-dlp, run `yt-dlp -J <url>` on (a) a video with uploaded captions, (b) an auto-captions-only video, (c) a non-English auto-only video. Record in the module doc comment how yt-dlp keys the original auto track (expected: a `<lang>-orig` key; confirm). Download each `json3` URL once; trim (a) and (b) to ~60 s of events and save as the two fixtures. Do not commit full `-J` output (it holds signed URLs).

- [ ] **Step 2: Write the failing tests** in `transcript.rs` (`#[cfg(test)]`), building `RawInfo` from small inline JSON:

```rust
#[test] fn prefers_uploaded_in_original_language()      // language "en", subtitles{en-US, es}, auto{en-orig}
    // -> lang "en-US", auto false
#[test] fn prefers_original_auto_over_foreign_upload()  // language "en", subtitles{es}, auto{en-orig, es, fr}
    // -> lang "en-orig" (or the confirmed key), auto true
#[test] fn uses_orig_marker_when_language_missing()     // language null, auto{de-orig, en}
    // -> auto track for de
#[test] fn only_translations_is_none()                  // language null, auto{en, fr} with no -orig key, no subtitles
    // -> None
#[test] fn no_json3_entry_is_none()                     // track exists but only ext "vtt"
    // -> None
#[test] fn parses_uploaded_fixture()                    // captions_uploaded.json3 -> non-empty, start_ms ascending
#[test] fn empty_json3_yields_no_lines()                // {"events":[]} and events with only "\n" segs -> group_lines(..).is_empty()
#[test] fn auto_fixture_has_no_repeated_text()          // group_lines(parse(captions_auto)) : no two adjacent lines share a 5+ word run
#[test] fn groups_on_sentence_end_after_soft_limit()    // cues "Hi." @0, "there" @3000, "Next one." @9000, "More" @9500
    // -> [(0, "Hi. there Next one."), (9500, "More")]   ("Hi." @0 does not close: span 0 < SOFT_MS)
#[test] fn hard_limit_breaks_without_punctuation()      // cues "w" every 2 s at 0..=38000, no punctuation
    // -> line starts [0, 18000, 36000]
#[test] fn timestamps_switch_to_hours()                 // render with duration 3599 -> "[59:59]"; duration 3600, cue 3_725_000 -> "[1:02:05]", cue 5000 -> "[0:00:05]"
#[test] fn header_full_and_missing_values()             // all fields -> exact 4 header lines + blank line;
                                                         // channel None, upload_date None -> no "Channel:" line
#[test] fn header_language_and_kind()                   // name "English (auto-generated)", auto true -> "Transcript: English (auto-generated)";
                                                         // name "English", auto false -> "Transcript: English (uploaded)"; name None -> lang code
```

- [ ] **Step 3: Run** `cargo test -p engine transcript` — expect compile failure / FAIL.

- [ ] **Step 4: Implement.**
  - `choose_track`: original language = `info.language`, else the base of the `-orig` key in `automatic_captions`. If neither → `None`. Uploaded: a `subtitles` key equal to the language or starting with `"{lang}-"`, exact match first. Else auto: the `-orig` key, else the key equal to the language. Pick the entry with `ext == "json3"`; none → `None`.
  - `parse_json3`: `events[]` with `tStartMs`, `segs[].utf8`; concatenate segs, collapse whitespace, skip empty.
  - `group_lines` (constants `SOFT_MS = 8_000`, `HARD_MS = 15_000`): drop a cue whose text equals the previous cue's text or is a suffix of the current line; append to the current line; after appending, close the line when its span (this cue's start − line start) ≥ `SOFT_MS` and the text ends in `.`, `?`, `!`, or when span ≥ `HARD_MS`. A line's `start_ms` is its first cue's.
  - `render`: header per Global Constraints. Language name = `track.name` with any trailing ` (...)` removed, else `track.lang`. `upload_date` `YYYYMMDD` → `YYYY-MM-DD`. Hours format iff `info.duration >= 3600`. Lines joined with `\n`, file ends with `\n`.

- [ ] **Step 5: Run** `cargo test -p engine` — all pass (existing tests unchanged).

- [ ] **Step 6: Commit** `feat(engine): transcript track choice, json3 parsing and text rendering`.

---

### Task 2: Transcripts in the job and queue (engine)

**Files:**
- Modify: `engine/src/backend.rs`, `engine/src/testing.rs`, `engine/src/types.rs`, `engine/src/job.rs`, `engine/src/queue.rs`, `engine/src/lib.rs` (re-export `TranscriptStatus`), `engine/tests/fixtures/synthetic.json`, `engine/tests/network.rs`, `app/src-tauri/src/close_guard.rs` (test constructors only)

**Interfaces:**
- Consumes: Task 1's `choose_track`, `parse_json3`, `group_lines`, `render`, `CaptionTrack`.
- Produces:
  - `Backend::fetch_text(&self, url: &str, cancel: &CancellationToken) -> Result<String, EngineError>`; `SystemBackend` uses its `reqwest::Client` GET, cancellable via `tokio::select!`.
  - `#[serde(rename_all = "camelCase")] pub enum TranscriptStatus { Off, Saved, None, Failed }` in `types.rs` (serializes `"off"`, `"saved"`, `"none"`, `"failed"`).
  - `DownloadJob.transcript: bool`
  - `JobEventKind::Done { path: PathBuf, transcript: TranscriptStatus }`, `JobOutcome::Done { path: PathBuf, transcript: TranscriptStatus }`, `EntryState::Done { path: PathBuf, transcript: TranscriptStatus }`
  - `Queue::set_transcripts(&self, on: bool)` (read as each entry starts, like `set_choice`)
  - `FakeBackend` fields: `captions: Option<&'static str>` (served by `fetch_text`), `captions_fail: bool`, `block_in: Some(Stage::Captions)` support.

- [ ] **Step 1: Write the failing tests** in `job.rs` / `queue.rs` tests. Add `subtitles` (`en`, one `json3` entry), `language: "en"`, `channel`, `upload_date` to `synthetic.json`; fake `captions` defaults to `captions_uploaded.json3`.

```rust
// job.rs
#[tokio::test] async fn transcript_off_is_unchanged()                     // transcript false -> file directly in folder, Done transcript Off, fetch_text not called
#[tokio::test] async fn single_video_gets_folder_with_transcript()        // -> files "Title/Title.mp4" + "Title/Title.transcript.txt", status Saved
#[tokio::test] async fn playlist_video_gets_nested_folder()              // subfolder "PL", prefix "01" -> "PL/01 - Title/01 - Title.<ext>" + ".transcript.txt"
#[tokio::test] async fn mp3_gets_transcript_too()                         // -> "Title/Title.mp3" + transcript
#[tokio::test] async fn no_captions_downloads_flat()                      // json without subtitles/auto -> "Title.<ext>" in folder, status None, no dir created
#[tokio::test] async fn empty_transcript_downloads_flat()                 // captions "{\"events\":[]}" -> flat, status None
#[tokio::test] async fn caption_fetch_failure_downloads_flat()           // captions_fail -> flat, status Failed, job Done
#[tokio::test] async fn cancel_during_caption_fetch_creates_nothing()    // block in Captions, cancel -> Cancelled, folder empty
#[tokio::test] async fn cancel_after_transcript_removes_it_and_folders() // playlist job, block in Download, cancel -> "PL" folder gone entirely
#[tokio::test] async fn second_download_reuses_folder_with_matching_names() // run twice -> "Title/Title (1).<ext>" and "Title/Title (1).transcript.txt"
// queue.rs
#[tokio::test] async fn transcripts_setting_is_read_when_each_entry_starts() // mirror choice_is_read_when_each_entry_starts
```

- [ ] **Step 2: Run** `cargo test -p engine` — expect compile failures / FAIL.

- [ ] **Step 3: Implement.**
  - `run_steps` returns `(PathBuf, TranscriptStatus)`. After the probe and folder checks: if `job.transcript`, `choose_track` → `fetch_text` (propagate only `Cancelled`) → `parse_json3` → `group_lines`; produce `Saved` text, `None` (no track, or no lines), or `Failed` (fetch/parse error).
  - Stem as today. Base dir as today (`folder` or playlist subfolder). When text exists: video dir = base dir / `sanitize_filename(stem)`, `create_dir_all`; media path = `unique_path(video_dir, stem, ext)`; transcript path = media path with its file stem + `.transcript.txt`; write it and push to `created` before media starts. Without text: media path as today.
  - Cleanup in `run_job` on error: remove `created` files, then `remove_dir` the video dir (if one was made), then the playlist subfolder — each removed only if empty. Track the video dir in a local `Option<PathBuf>` passed back alongside `created`.
  - Queue: carry `transcripts: bool` in queue state, set into `DownloadJob`; map `JobOutcome::Done` to `EntryState::Done { path, transcript }`. Update every existing `Done { path }` construction/match (queue tests, `close_guard.rs` tests, `lib.rs` `Engine`) to the new shape.
  - `network.rs`: add `#[ignore] real_transcript` using `YTDL_TEST_URL`, transcript on — asserts status `Saved` and the `.transcript.txt` starts with `Title: `.

- [ ] **Step 4: Run** `cargo test --workspace` — all pass.

- [ ] **Step 5: Run once for real:** `$env:YTDL_TEST_URL="<captioned video>"; cargo test -p engine --test network -- --ignored real_transcript` — PASS, open the file and eyeball line grouping. If YouTube refuses the caption URL, record it in the commit message and continue (status is `Failed`, which is the designed behavior).

- [ ] **Step 6: Commit** `feat(engine): save transcripts into per-video folders`.

---

### Task 3: Checkbox, setting and row note (app)

**Files:**
- Modify: `app/src-tauri/src/settings.rs`, `app/src-tauri/src/commands.rs`, `app/src-tauri/src/lib.rs`, `app/index.html`, `app/src/types.ts`, `app/src/api.ts`, `app/src/state.ts`, `app/src/view.ts`, `app/src/main.ts`, `app/src/format.ts`, `app/src/format.test.ts`, `app/src/state.test.ts`, `README.md`, `docs/manual-test-checklist.md`

**Interfaces:**
- Consumes: `Queue::set_transcripts(bool)`, `EntryState::Done { path, transcript }` JSON (`{"type":"done","path":"…","transcript":"saved"}`).
- Produces:
  - `settings::TRANSCRIPTS = "transcripts"`, `settings::resolve_transcripts(saved: Option<serde_json::Value>) -> bool` (missing/invalid → `false`)
  - Tauri commands `get_transcripts(app) -> bool`, `set_transcripts(app, queue, on: bool) -> Result<(), String>` (store + save + `queue.set_transcripts`), registered in `lib.rs`; startup sets the queue from the store next to `set_choice`.
  - TS: `type TranscriptStatus = 'off' | 'saved' | 'none' | 'failed'`; done state `{ type: 'done'; path: string; transcript: TranscriptStatus }`; `api.getTranscripts()`, `api.setTranscripts(on)`; state field `transcripts: boolean`, actions `transcriptsChanged` / `transcriptsLoaded`; `format.doneText(t: TranscriptStatus): string`.

- [ ] **Step 1: Write the failing tests.**

```rust
// settings.rs
#[test] fn resolve_transcripts_defaults_off()   // None -> false; Some(json!("x")) -> false; Some(json!(true)) -> true
```
```ts
// format.test.ts
expect(doneText('saved')).toBe('✓ Done');
expect(doneText('off')).toBe('✓ Done');
expect(doneText('none')).toBe('✓ Done · no transcript');
expect(doneText('failed')).toBe('✓ Done · transcript failed');
// state.test.ts
// transcriptsChanged sets transcripts; transcriptsLoaded sets it; default state transcripts === false
```

- [ ] **Step 2: Run** `cargo test -p app` and `npm test` (in `app/`) — FAIL.

- [ ] **Step 3: Implement.**
  - `index.html`: `<label class="check"><input id="transcripts" type="checkbox"> Transcripts</label>` in the same row as the quality select and folder button; style in `styles.css` to match existing controls.
  - `view.ts`: checkbox `checked` from state; done row uses `doneText(r.state.transcript)`.
  - `main.ts`: `change` → `transcriptsTouched = true`, dispatch `transcriptsChanged`, `api.setTranscripts`; startup loads `getTranscripts` in the existing `Promise.all` and dispatches `transcriptsLoaded` only if `!transcriptsTouched` (same race guard as `choiceTouched`).
  - README "The queue" section: one sentence on the Transcripts box and folder layout. Manual checklist: items for single video, playlist video, video without captions, MP3 with transcript, setting remembered after restart.

- [ ] **Step 4: Run** `cargo test --workspace`, `npm test`, `npm run build` (in `app/`) — all pass.

- [ ] **Step 5: Manual check** with `npm run tauri dev`: tick Transcripts, add one captioned video and a 2-video playlist, Start; confirm folders, files and row text; restart and confirm the box stays ticked.

- [ ] **Step 6: Commit** `feat(app): Transcripts checkbox, remembered setting and row note`.
