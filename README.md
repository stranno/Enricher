# Enricher

A lightweight native desktop workspace for organizing personal Telegram media libraries, designed alongside Replay and Relay. Windows x64 is the initial target.

## Current version (0.1.1, experimental)

- Two-pane local/Telegram explorer with persistent expandable local drive and Telegram group/topic trees, breadcrumb navigation, multiple tabs, file filters and file/folder multi-selection.
- Browse channels and groups through the existing TDL login; select exact forum topics by ID.
- On-demand remote media listing and selected-file download, without scanning every chat history.
- Persistent, manually started queue; batches freeze their destination, namespace, engine and transfer settings.
- TDL uploads or ForumClone uploads with native binary splitting, configurable thread count and concurrency.
- Remote-to-remote copying of an entire selected channel/topic to an existing forum topic using ForumClone's incremental checkpoint.
- Automatic music uploads: FLAC is copied with tags without re-encoding, plus a FLAME MP3 variant (default 128 kbps); existing MP3 is tag-enriched without re-encoding. Other formats are sent unchanged. Both variants are validated before uploading.
- Missing metadata, official genres, cover and lyrics are searched conservatively using MusicBrainz, Cover Art Archive and LRCLIB. Existing metadata, artwork and lyrics take precedence. Track ReplayGain/peak are measured separately for each variant, with no sample normalization. A shared `replay_recording_id` identifies generated pairs for future Replay integration.
- FFprobe inspection reports, local export of enriched copies, and manual MP3-only conversion. Originals are never modified.
- Activity panel, per-file/batch ForumClone upload progress, average speed/ETA, tool checks, configurable NTP and read timeouts, and cancellable read-only requests.

## Download and setup

Download the Windows x64 ZIP from GitHub Actions (or Releases for tagged versions). Extract, then launch `Enricher.exe`. No Java, Python, Electron or Go runtime is needed to launch the GUI.

Install the external command-line tools separately, using their original distribution:
- [TDL](https://github.com/iyear/tdl): log in outside Enricher with the appropriate namespace. Enricher does not collect credentials.
- [ForumClone](https://github.com/stranno/tdl-forumclone) **v0.3.5 or later**, already installed as a TDL extension. Required for automatic binary splitting and remote copies.
- [FFmpeg and FFprobe](https://ffmpeg.org/): required for media inspection/conversion.
- [FLAME](https://github.com/stranno/flame): use your Windows command-line encoder built from this fork; its executable may have a different name.

In **Settings**, choose the actual executable paths (not .bat wrappers), the TDL namespace and transfer settings. If the executables are already directly available in PATH, the defaults may work. Change the split size to **2000 MiB** if the account is not Premium. ForumClone and TDL have different upload capabilities: regular TDL uploads do not split files in Enricher. TDL and ForumClone remain separate projects and executables, with their own licenses; they are not bundled.

Click **Check tools**, then **Connect / refresh chats**. Start with a private test group and an empty topic. Queue a small file and review its destination before starting the queue.

## Using the workspace

1. Open a local folder (multiple local tabs are supported).
2. Expand the Telegram tree and select a channel or an exact forum topic. IDs are always shown; selecting a location can automatically load recent media (configurable).
3. Select local files or directories, then **Queue upload**. The Music auto profile is enabled by default; FLAC becomes an enriched FLAC copy and a FLAME MP3, while MP3 is tagged without encoding. For other file types the original is used. **More actions → Queue originals only** bypasses all enrichment. Folder jobs resolve directory contents at execution; configure recursion in Settings. If matching FLAC and MP3 filenames in the same folder are both selected, the existing MP3 is omitted in Music auto mode and regenerated from the FLAC; it remains untouched locally.
4. Select one directory and a forum group root, then **More actions → Queue folder → topics (originals)** to use ForumClone's folder-to-topic mode (no music processing). The destination is explicitly confirmed.
5. To download, select a Telegram location, click **Refresh files (last N)**, select remote files, and **Queue download**. The active local folder is captured as the destination.
6. To copy media server-side, open two Telegram tabs, select the source location and a destination forum topic, then in the source tab use **Copy location to…**. This explicitly copies all eligible media, not just the visible export or checked rows. ForumClone uses its own incremental checkpoints. Copy only material you are authorized to manage.
7. **More actions → Enrich copies locally** exports the enriched FLAC and MP3 pair (or an enriched MP3 copy) to a chosen folder without upload. **MP3 only** retains the original manual conversion workflow. Existing local outputs are never overwritten.
8. **Inspect with FFprobe** creates FFprobe JSON reports in the application data directory. The Activity panel displays the report.

**Start queue** is the explicit point at which queued transfers and conversions execute. **Pause after current** lets the current subprocess finish. Enricher uses only one active worker/TDL process per instance to avoid session conflicts; the configured limit applies to simultaneous files within one subprocess. Long lists of uploads are divided into command-line-sized batches.

The queue and settings persist in `%LOCALAPPDATA%\Enricher\state.json`; probes are under `probes\` and forward checkpoints under `forumclone\`. Open local folders, expanded trees and remote tab selections persist, but Telegram message lists are cached only in memory (up to eight locations per tab). After connecting, invalid destinations are cleared. No music cache or session credentials are copied into Enricher. Activity is kept in memory and can be copied to the clipboard.

## Important limitations

- Experimental first version; live Telegram operations and Windows behavior require user testing. It is not a full FTP replacement yet.
- Only channels and groups are shown; personal chats/Saved Messages are not exposed as destinations in this version. No automatic Telegram login, destructive actions, deletion, or background uploads at startup.
- Recent file browsing is bounded and optionally automatic; no full-history paging, continuous sync or drag-and-drop yet. Local directory uploads skip symlinks/junctions for safety. Folder-to-topic jobs use ForumClone directly.
- On partial failure or unexpected termination, an upload/download/forward is marked **Check destination**. Do not retry blindly; inspect any files already transferred. ForumClone's existing forwarding checkpoint preserves its own progress, but local uploads are not resumable at an individual-part level. Read-only chat and media queries can be cancelled or time out; do not kill active uploads automatically. Pause between jobs and wait before closing.
- The automatic music profile supports FLAC and MP3 initially. Online lookup sends textual track identifiers and duration to the selected services; disable these options in Settings for offline enrichment. Missing/ambiguous results remain missing. Existing embedded lyrics suppress all lyrics lookups, and matching downloaded LRC is preferred over plain lyrics. File tags are copied via FFmetadata; unusual ID3 frames and additional artwork beyond the first attached cover are not guaranteed. Each staged result is checked for codec, duration, key tags, artwork and lyrics before sending. The original source is unchanged.
- Track ReplayGain is measured with FFmpeg's replaygain filter; album gain is not calculated, and source album tags are not applied to derived MP3. The shared recording ID is written to both variants; automatic consumption of that ID by Replay and chat-level catalogs are future integration work.
- Online providers may decline or rate-limit requests. No provider result is uploaded automatically to a public metadata service; unknown/failed online lookups are skipped. The temporary staging files are removed when the job finishes; if a send is ambiguous, verify Telegram before repeating. The queue does not yet resume at variant/part granularity.
- For downloads, the original TDL selection format is used; filename collision handling is delegated to TDL. Test with an empty folder first.
- ForumClone upload byte progress is parsed into individual and current-batch bars, approximate average speed and ETA. A byte count of 100% is not confirmation until ForumClone acknowledges the send. Other engines still expose textual activity.
- No Linux binaries or updater UI in 0.1. The repository is ready for Windows CI; a tagged release also publishes the ZIP.

## Build

Rust stable with the MSVC toolchain on Windows:

```powershell
cargo test --all-targets
cargo build --release
```

The Windows Actions workflow builds the executable and packages it in a ZIP. A tag such as `v0.1.0` triggers publication to GitHub Releases. The first dependency resolution produces Cargo.lock; commit the generated lockfile after a successful local resolution if reproducible builds are required.

## Roadmap

- More complete local/remote browsing and transfer controls, sequential and concurrent queues, richer progress and per-file acknowledgements.
- Replay profile: album ReplayGain, more input containers, manual review of uncertain provider matches, richer synced lyric types, catalog export and explicit adoption of the shared recording ID in Replay.
- Versioned compact manifests compatible with Replay and Relay, with message IDs captured from successful uploads; incremental remote-library analysis rather than rescanning everything.
- Relay profile: probe video streams, enrich the manifest, binary splitting delegated to ForumClone; video conversion presets later.
- Generalized desktop workspace for future Recall/photo support; Linux after Windows validation.
