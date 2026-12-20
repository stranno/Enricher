# Changelog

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
