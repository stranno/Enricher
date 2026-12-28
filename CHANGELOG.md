# Changelog

## 0.1.11

- Share immutable Telegram media snapshots across tabs; use one eight-list, approximately 4 MiB LRU history, retaining open-tab lists independently.
- Load local tabs on first display and release directory caches below collapsed branches. Avoid full-list path cloning for selection, and release completed transfer progress and cleared job/log allocations.
- Stream TDL export and saved state JSON from buffered readers instead of retaining a second full input buffer.
- Add an on-demand memory snapshot in DBG with process working set/private commit, browser cache estimates, queue counts and log/diagnostic allocations.

## 0.1.10

- Add an optional persisted Windows notification-area minimize mode, accessible during transfers, with click-to-restore and a native context menu.
- Keep the minimized window alive for queue updates; remove its taskbar registration only after successful icon creation, recover the icon after Explorer restarts, and route tray Exit through normal close handling.

## 0.1.9

- Remove continuously animated busy indicators; batch background GUI updates at 5 Hz, reduce minimized polling, and keep completion/input responsive.
- Virtualize the Activity log with fixed-height rows and stable horizontal scrolling, while preserving the original bounded text for Copy and all transfer acknowledgements.
- Add opt-in UI performance recording and copyable two-second samples, including callback rate, timing percentiles, worker/log activity, window state, and Windows process CPU/memory.
- Notify Telegram of Windows build/release outcomes when the notification secrets are configured; notification delivery cannot fail a build.
- Add regression tests for wake scheduling, background notifications and Unicode log retention.

## 0.1.8

- Supervise read-only Replay catalog downloads with a 60-second first-byte and inactivity timeout, a private process tree, and at most two retries in fresh temporary directories.
- Persist deferred audio IDs and reasons, revisit them on incremental scans, and commit completed metadata individually. Pause after three consecutive exhausted downloads or explicit Telegram flood-wait/authentication/access errors.
- Replace repetitive TDL progress animations with compact byte/idle-time reports and show aggregate catalog progress and results in the queue.
- Add regression coverage for progress parsing, a stalled subprocess, and deferred IDs surviving cursor advancement and database reopening. Keep upload acknowledgement and catalog wire format unchanged.

## 0.1.7

- Restore the required `type: "message"` field in single-audio TDL download requests; TDL previously skipped these entries silently.
- Check for the finalized temporary download and exact document size, and report missing, partial and unexpected outputs separately.
- Log the audio message ID, filename and expected size before download. Add regression tests for the TDL request schema and completed-file checks.

## 0.1.6

- Generate Replay catalog v1 from exact confirmed Telegram channel/topic/message receipts, sharing one recording ID across generated FLAC/MP3 variants.
- Store pending metadata, deduplicated artwork, incremental scan cursors and publication outbox in a local SQLite database. Publish bounded gzip batches to the selected music source only.
- Scan existing selected sources with temporary downloads; skip unchanged documents. Keep original media unchanged and preserve the native Replay metadata fallback.
- Add an explicit Telegram catalog menu, optional automatic local capture, and a documented cross-application protocol. ForumClone 0.3.6+ supplies exact upload receipts.

## 0.1.5

- Add explicit original, convert-and-transfer, and enrich-convert-and-transfer profiles; preserve the original FLAC in conversion-only mode, with no external lookups or new ReplayGain scans.
- Preflight local output collisions; add explicitly confirmed in-place metadata enrichment with a durable recovery copy and no companion overwrite.
- Use compact live FLAME progress instead of histogram spam; retain per-source metadata, lyric, artwork, ReplayGain, validation and transfer/save outcomes independently of the bounded activity log.
- Reduce same-namespace batch sizes, expose waiting versus running query status, and keep independent read-session concurrency.
- Skip provider cooldown delays and cache bounded, short-lived identical successful API responses while preserving strict matching.
- Retain existing queue/checkpoint compatibility; add regression tests for progress parsing and output collisions.

## 0.1.4

- Enforce Enricher's dark palette preference from initialization, ignoring Windows light/dark appearance changes. Restore the selected Classic or Modern palette on the first frame.
- Add regression coverage for both palettes and switching between them with a light system theme.

## 0.1.3

- Add an original navy/mint/amber Classic theme with the embedded, attributed PxPlus IBM VGA8 font, and retain the previous dark color theme.
- Make both panes independently support local and Telegram tabs with individual close controls, shared navigation trees, left-aligned rows and adjustable pane/tree dividers.
- Add Explorer-style click/Ctrl/Shift/Ctrl+A selection, double-click directory navigation, drag-and-drop queueing, contextual actions and keyboard shortcuts.
- Add local file copy, local rename/new folder, selected Telegram-to-Telegram clone using current TDL forwarding, and queued exact-name topic creation with dependent destination resolution.
- Default new configurations to system time, use bounded safe read/clock retries and remember a successful fallback for a short cooldown; never blindly repeat a possibly accepted write.
- Preserve v0.1.2 upload journals and settings; include font attribution and extend regression tests.

## 0.1.2

- Align Telegram roots and topics in one left-aligned tree with persistent branches, icons and distinct IDs.
- Separate navigation and transfer workers, prioritize same-namespace queries between bounded upload batches, and support an optional independently authenticated read namespace.
- Pause active transfer process trees without removing queued work; add explicit resume/cancel controls and independent query cancellation.
- Keep local, durable acknowledgement checkpoints for normal, enriched and recursive uploads; retain incomplete music variants and resume missing ForumClone binary parts without re-sending confirmed parts.
- Expose uncertain sends for verification, clean completed checkpoints, and add namespace, receipt and process-control regression tests.

## 0.1.1

- Add persistent drive and Telegram navigation trees, chat/topic IDs, breadcrumbs, directories and configurable recursive uploads, and original-only folder-to-topic uploads.
- Automatically prepare validated FLAC + FLAME MP3 pairs for the music upload profile; existing MP3 is not re-encoded and other formats are untouched.
- Fill missing metadata, genres, artwork and lyrics from MusicBrainz, Cover Art Archive and LRCLIB with strict matching, bounded requests and a small in-memory cover cache.
- Calculate track ReplayGain and peaks independently, write shared recording IDs, and support local enriched exports.
- Add configurable NTP, reconnect/read timeouts, cancellation of read-only queries, live diagnostics, and ForumClone upload progress.

## 0.1.0

- Initial native Rust/egui desktop application and Windows build workflow.
- Two-pane file browser with local and Telegram tabs, TDL chat/topic discovery, remote listing and downloads.
- Persistent manually dispatched transfer queue with per-job settings, TDL and ForumClone upload backends, automatic binary parts via ForumClone, and incremental remote forwarding.
- FFprobe JSON inspection and FLAC-to-MP3 conversion through external FFmpeg and FLAME.
- Tool discovery checks, bounded activity log, queue recovery and unit tests for persistence and transfer arguments.
