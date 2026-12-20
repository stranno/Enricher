# Enricher

A lightweight native desktop workspace for organizing personal Telegram media libraries, designed alongside Replay and Relay. Windows x64 is the initial target.

## First version (0.1.0, experimental)

- Two-pane local/Telegram explorer, multiple tabs, file filters and multi-selection.
- Browse channels and groups through the existing TDL login; select exact forum topics by ID.
- On-demand remote media listing and selected-file download, without scanning every chat history.
- Persistent, manually started queue; batches freeze their destination, namespace, engine and transfer settings.
- TDL uploads or ForumClone uploads with native binary splitting, configurable thread count and concurrency.
- Remote-to-remote copying of an entire selected channel/topic to an existing forum topic using ForumClone's incremental checkpoint.
- FFprobe inspection reports and local FLAC-to-MP3 conversion using FFmpeg and FLAME, with selectable CBR bitrate (default 128 kbps). Metadata and first attached cover are transferred where FFmpeg supports them. Originals are never modified.
- Activity panel, tool checks and explicit handling of interrupted transfers.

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
2. In the Telegram panel select a channel, group or a specific topic. This selection is the upload destination.
3. Select local files, then **Queue upload**. For several folders or destinations, add multiple jobs before starting. The queue retains the selection and options used when the job was created.
4. To download, select a Telegram location, click **Load last N**, select remote files, and **Queue download**. The active local folder is captured as the destination.
5. To copy media server-side, open two Telegram tabs, select the source location and a destination forum topic, then in the source tab use **Copy location to…**. This explicitly copies all eligible media, not just the visible export or checked rows. ForumClone uses its own incremental checkpoints. Copy only material you are authorized to manage.
6. Select local FLAC files, click **FLAME · bitrate**, choose an output folder and start the queue. A new MP3 is generated per source without overwriting existing files. Inspect or listen to it before manually uploading either version.
7. **Inspect** creates FFprobe JSON reports in the application data directory. The Activity panel displays the report.

**Start queue** is the explicit point at which queued transfers and conversions execute. **Pause after current** lets the current subprocess finish. Enricher uses only one active worker/TDL process per instance to avoid session conflicts; the configured limit applies to simultaneous files within one subprocess. Long lists of uploads are divided into command-line-sized batches.

The queue and settings persist in `%LOCALAPPDATA%\Enricher\state.json`; probes are under `probes\` and forward checkpoints under `forumclone\`. The open local folders also persist. Telegram tabs and loaded remote lists are session-only. No music cache or session credentials are copied into Enricher. Activity is kept in memory and can be copied to the clipboard.

## Important limitations

- Experimental first version; live Telegram operations and Windows behavior require user testing. It is not a full FTP replacement yet.
- Only channels and groups are shown; personal chats/Saved Messages are not exposed as destinations in this version. No automatic Telegram login, destructive actions, deletion, or background uploads at startup.
- Recent file browsing is bounded and explicitly requested; no full-history paging, continuous sync or drag-and-drop yet. Local selection is files only (navigate into directories).
- On partial failure or unexpected termination, an upload/download/forward is marked **Check destination**. Do not retry blindly; inspect any files already transferred. ForumClone's existing forwarding checkpoint preserves its own progress, but local uploads are not resumable at an individual-part level. No cancel-in-flight button yet; pause between jobs and wait before closing.
- FLAME conversion is local and is not an online scraper. It makes a PCM intermediate and MP3, transfers metadata/first embedded cover on a best-effort basis, and validates the MP3 stream. Tag mappings, synchronized lyrics, ReplayGain and unusual artwork still need verification. It does not create a Replay catalog or remotely associate variants yet.
- For downloads, the original TDL selection format is used; filename collision handling is delegated to TDL. Test with an empty folder first.
- Raw process progress is visible in the Activity log, not yet converted to trustworthy per-file percentage or ETA.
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
- Replay profile: metadata normalization, embedded/dynamic lyrics, provider lookup only where missing, artwork, ReplayGain, explicit recording IDs, paired high/data-saver qualities.
- Versioned compact manifests compatible with Replay and Relay, with message IDs captured from successful uploads; incremental remote-library analysis rather than rescanning everything.
- Relay profile: probe video streams, enrich the manifest, binary splitting delegated to ForumClone; video conversion presets later.
- Generalized desktop workspace for future Recall/photo support; Linux after Windows validation.
