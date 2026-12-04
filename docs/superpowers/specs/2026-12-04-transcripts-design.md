# Transcripts — design

Date: 2026-12-04 · Size: small feature (short design)

## Intent

Save each video's transcript next to it so it can be handed to an AI to summarize, quote with
timestamps, and research. The file is for machines and people to read, not for a video player.

## Goals

- A **Transcripts** checkbox. When on, a video that has captions gets its own folder holding the
  media file and `<stem>.transcript.txt`.
- Transcript in the **video's own language**: uploaded captions if present, else YouTube's
  auto-generated ones.
- Clean, timestamped plain text with a header an AI can cite.

## Non-goals

- `.srt`/`.vtt` subtitle files, translations, picking a language, burning captions into video.
- Transcribing videos that have no captions (no speech-to-text).

## Anti-goals (failure even if it "works")

- Auto-caption text repeated two or three times per line (YouTube's rolling captions).
- A transcript problem failing or blocking the video download.
- Empty folders left behind.

## Approaches

1. **Engine fetches the caption track itself (chosen).** The `yt-dlp -J` probe each job already
   runs lists caption tracks with URLs. Pick the track, download YouTube's `json3` format over
   HTTP, convert to text. No extra yt-dlp run; structured format makes de-duplication simple;
   testable offline with fixtures. Risk: YouTube may refuse some caption URLs without extra
   tokens — not verified; if it happens it shows as "transcript failed", and option 2 becomes
   the fallback in a later change.
2. yt-dlp `--write-subs --write-auto-subs --skip-download` per video, then parse `.vtt`. Rejected:
   a second yt-dlp run per video (slower, more YouTube requests) and `.vtt` rolling captions are
   the hardest to clean.

Picked by the user: option 1, without a spike first.

## Decided behavior

**Checkbox.** "Transcripts" next to the Video/MP3 choice; applies to both. Remembered between runs
(new settings key `transcripts`, default off). Read as each video starts, like quality.

**Folders.** With the box on and captions found:

| Link | Result |
|---|---|
| Single video | `<folder>\<Title>\<Title>.mp4` + `<Title>.transcript.txt` |
| Playlist video | `<folder>\<Playlist>\NN - Title\NN - Title.mp4` + `NN - Title.transcript.txt` |

The video folder name is the same sanitized stem as the file. If the folder already exists it is
reused and files inside get the usual ` (1)` suffix — same rule as playlist folders.

**No captions, or transcript failed.** The video downloads exactly as today (no video folder).
The finished row shows a note: "no transcript" or "transcript failed".

**Order inside a job.** Probe → choose track → fetch and convert transcript → only if that
succeeded, create the video folder and write the transcript → download/merge/convert media into
it. If the media step then fails or is cancelled, the transcript file and any now-empty folders
are removed (existing cleanup rule extended).

**Track choice (video's own language).**
1. Original language = yt-dlp's `language` field; if missing, the language of the
   auto-generated original track.
2. Prefer `subtitles[<lang>]` (uploaded, exact or regional match such as `en-US`), else the
   auto-generated original-language track in `automatic_captions` — not one of its machine
   translations.
3. Within the track, the `json3` entry.
If nothing matches: "no transcript".

**File format** (UTF-8):

```
Title: <title>
Channel: <channel> · Uploaded <YYYY-MM-DD>
URL: <webpage_url>
Transcript: <language name> (uploaded | auto-generated)

[00:00] Welcome back, today we're looking at...
[00:07] The first thing to understand is...
```

- `[mm:ss]`, or `[h:mm:ss]` when the video is an hour or longer.
- Repeated rolling-caption text removed; fragments joined into lines roughly every several
  seconds, breaking at sentence ends where possible. Music/sound cues like `[Music]` kept as-is.
- Header lines with a missing value are left out.

## Shape of the change (for the builder)

- **engine/ytdlp.rs:** `RawInfo` gains `subtitles`, `automatic_captions`, `language`, `channel`,
  `upload_date`.
- **engine/transcript.rs (new):** pure functions — choose track, parse `json3`, de-duplicate and
  group, format text. Unit-tested with fixtures captured from real videos (one uploaded-caption,
  one auto-only, one non-English).
- **engine/backend.rs:** `Backend::fetch_text(url, headers)` so the fake backend can serve
  caption fixtures.
- **engine/types.rs + job.rs:** `DownloadJob.transcript: bool`; `JobEventKind::Done` gains
  `transcript: TranscriptStatus` (`Saved | None | Failed | Off`), mirrored in `app/src/types.ts`.
- **app:** settings key and Tauri commands for the checkbox, checkbox in `view.ts`, row note in
  the done state, README and `docs/manual-test-checklist.md` updated.

## Left to the builder

- Exactly how yt-dlp names the auto-generated original track (e.g. an `-orig` key) — confirm from
  real `yt-dlp -J` output when capturing fixtures.
- Line-grouping thresholds.
- Whether caption requests need the format's `http_headers`.
