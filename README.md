# Enricher

A lightweight native desktop workspace for organizing personal Telegram media libraries, designed alongside Replay and Relay. Windows x64 is the initial target.

## Current version (0.1.11, experimental)

- Two-pane local/Telegram explorer with independent local or Telegram tabs on either side, persistent expandable trees, breadcrumb navigation, Explorer-style selection and drag-to-queue. Classic navy/mint/amber colors and embedded VGA font; the older dark color scheme remains selectable.
- Browse channels and groups through the existing TDL login; select exact forum topics by ID.
- On-demand remote media listing and selected-file download, without scanning every chat history.
- Persistent, manually started queue; batches freeze their destination, namespace, engine and transfer settings.
- TDL uploads or ForumClone uploads with native binary splitting, configurable thread count and concurrency.
- Remote-to-remote copying of selected messages with current TDL forwarding, or an entire channel/topic to a forum topic using ForumClone's incremental checkpoint. Queued topic creation resolves the exact topic ID before dependent transfers.
- Automatic music uploads: FLAC is copied with tags without re-encoding, plus a FLAME MP3 variant (default 128 kbps); existing MP3 is tag-enriched without re-encoding. Other formats are sent unchanged. Both variants are validated before uploading.
- Missing metadata, official genres, cover and lyrics are searched conservatively using MusicBrainz, Cover Art Archive and LRCLIB. Existing metadata, artwork and lyrics take precedence. Track ReplayGain/peak are measured separately for each variant, with no sample normalization. A shared `replay_recording_id` identifies generated pairs for Replay catalog integration.
- FFprobe inspection reports, local export of enriched copies, and manual MP3-only conversion. Originals are never modified.
- Activity panel, per-file/batch ForumClone upload progress, average speed/ETA, tool checks, configurable NTP and read timeouts, and cancellable read-only requests.

- Replay catalog v1: collect metadata from confirmed local audio uploads, scan selected existing music sources, and publish compressed incremental catalogs with shared cover art and variant identities. No extra per-track documents or Saved Messages traffic. Replay's Android importer is a separate update.

## Download and setup

Download the Windows x64 ZIP from GitHub Actions (or Releases for tagged versions). Extract, then launch `Enricher.exe`. No Java, Python, Electron or Go runtime is needed to launch the GUI. The bundled PxPlus IBM VGA8 font is attributed in FONT-LICENSE.txt (CC BY-SA 4.0).

Install the external command-line tools separately, using their original distribution:
- [TDL](https://github.com/iyear/tdl): log in outside Enricher with the appropriate namespace. Enricher does not collect credentials.
- [ForumClone](https://github.com/stranno/tdl-forumclone) **v0.3.5 or later** (v0.3.6+ for automatic Replay catalog capture), already installed as a TDL extension. Required for automatic binary splitting, whole-location remote copies and topic creation. Selected-message remote copying also requires a TDL version supporting `forward --from --to --mode clone --single --continue`.
- [FFmpeg and FFprobe](https://ffmpeg.org/): required for media inspection/conversion.
- [FLAME](https://github.com/stranno/flame): use your Windows command-line encoder built from this fork; its executable may have a different name.

In **Settings**, choose the actual executable paths (not .bat wrappers), the TDL namespace and transfer settings. If the executables are already directly available in PATH, the defaults may work. Change the split size to **2000 MiB** if the account is not Premium. ForumClone and TDL have different upload capabilities: regular TDL uploads do not split files in Enricher. TDL and ForumClone remain separate projects and executables, with their own licenses; they are not bundled.

Click **Check tools**, then **Connect / refresh chats**. Start with a private test group and an empty topic. Queue a small file and review its destination before starting the queue.

## Using the workspace

1. Use **+** on either pane to open a local or Telegram tab. Close individual tabs with ×. Drag the center divider or tree/list divider to resize. Select by click, Ctrl+click, Shift+click or Ctrl+A; double-click directories to enter them.
2. Expand the Telegram tree and select a channel or an exact forum topic. IDs are always shown; selecting a location can automatically load recent media (configurable).
3. Select local files or directories, then **Queue copy [F5]** or drag the selection to the destination pane (including a specific folder/topic row). The Music auto profile is enabled by default; FLAC becomes an enriched FLAC copy and a FLAME MP3, while MP3 is tagged without encoding. For other file types the original is used. **More actions** offers three explicit per-selection profiles: **Transfer originals**, **Convert & transfer** (unchanged FLAC + a validated FLAME MP3, no online requests or new ReplayGain scans), and **Enrich, convert & transfer** (the complete music pipeline regardless of the automatic profile setting). Folder jobs resolve directory contents at execution; configure recursion in Settings. If matching FLAC and MP3 filenames in the same folder are both selected, the existing MP3 is omitted in the conversion/enrichment profiles and regenerated from the FLAC; it remains untouched locally.
4. Select one directory and a forum group root, then **More actions → Queue folder → topics (originals)** to use ForumClone's folder-to-topic mode (no music processing). The destination is explicitly confirmed.
5. To download, open a local tab opposite a Telegram tab and select remote files; press F5 or drag them to the destination local pane. To copy selected remote messages, open Telegram tabs in both panes, select a distinct destination and queue the selection in the same way. All drops enqueue work, never upload immediately.
6. To copy an entire location, open two Telegram tabs, select the source location and a destination forum topic, then in the source tab use **Copy location to…**. This explicitly copies all eligible media, not just the visible export or checked rows. ForumClone uses its own incremental checkpoints. Copy only material you are authorized to manage.
7. **More actions → Enrich copies locally** exports the enriched FLAC and MP3 pair (or an enriched MP3 copy) to a chosen folder without upload. **MP3 only** converts FLAC locally without online enrichment or new ReplayGain. Copy/export mode checks all output names before processing and never overwrites existing targets. **Enrich originals in place…** is an explicit, confirmed alternative: validate the new version before replacing the original, refuse existing companion MP3s, and keep a same-directory `.enricher-backup` if publishing fails. Do not edit the source concurrently. If interrupted, inspect the original, backup and any companion before retrying; two separate files cannot be committed atomically.
8. **Inspect with FFprobe** creates FFprobe JSON reports in the application data directory. The Activity panel displays the report.
9. Select a forum group/topic and press **F7** or **New topic** to queue the creation of a topic (reuse exact names). The pending topic becomes a selectable destination immediately. Later jobs receive its actual ID only after the creation confirmation. F7 in a local tab creates a directory; F2 renames a selected local item, without replacing an existing target. F9 toggles the queue.

**Start queue** starts queued transfers and conversions. **Pause after job** lets the active job finish. **Pause transfer now** terminates only the active transfer's own process tree and keeps its job in the queue. **Resume…** requires a destination check, then continues the queue. **Cancel** on a paused job removes its local checkpoint after confirmation, but never deletes messages already sent. Local music preparation may finish before a pause takes effect. An uncertain transfer blocks the queue until it is resumed or removed.

### Replay catalog

Use **Replay catalog…** on an individual channel or forum topic. New audio
uploads collect metadata locally when **Collect Replay catalog metadata for
confirmed audio uploads** is enabled and ForumClone 0.3.6+ supplies the
server receipts. No additional downloads or automatic catalog publications
are needed for those tracks.

For music that already exists in Telegram, use **Scan source incrementally**
(or select specific audio messages). A first scan downloads unmatched audio
temporarily; later scans skip known document IDs. **Verify all source
messages** checks for changes without re-downloading unchanged audio.
Choose **Publish pending catalog** in the same source to upload compact
metadata batches, not audio. Each batch contains up to 128 entries and
8 MiB of uncompressed JSON, with shared JPEG artwork. This is a manual
publication, and old batches are not automatically deleted. These documents
expose the embedded tags, lyrics and art to the members of that source.
Catalog analysis accepts unsplit audio documents up to 512 MiB; basic
groups are not supported. Select General explicitly in forums.

Existing source scans do not fetch external lyrics or other metadata or
measure missing gain; use the normal enrichment pipeline for new music.
Scanning uses TDL's single-document download and `--restart`; do not
run another TDL download in the same namespace during a scan.

The catalog download supervisor stops a read-only download after 60 seconds
without increasing transferred bytes (including waiting for the first byte).
It retries an individual document at most twice, then records it as deferred
and continues. Completed metadata is committed to SQLite as each track finishes;
later incremental scans revisit deferred IDs as well as new messages. Three
consecutive exhausted downloads pause the scan, as do explicit Telegram
authentication/access or flood-wait errors. The activity panel and queue show
compact progress and a scan summary. Successful entries may be published even
when some documents are deferred. Upload confirmation and recovery are unchanged.


The [Replay catalog protocol](docs/REPLAY-CATALOG.md) describes the format in
the distribution (in the repository, see
[`docs/REPLAY-CATALOG.md`](https://github.com/stranno/Enricher/blob/main/docs/REPLAY-CATALOG.md)).
Replay 0.6 must import this protocol separately.

### Refresh Telegram while transferring

The navigation and transfer workers are independent. Refreshing chats or media is always available during an upload. TDL uses an exclusive Bolt database per namespace: with the default single namespace, requests wait for the next eligible transfer batch and get priority before another batch begins. The status shows whether a query is waiting or running. Same-session batches are bounded to twice the configured concurrency (2–16 files), while independent sessions retain the larger batches. During media preparation they can run immediately. A single very large upload or folder-to-topic operation cannot be interrupted for a query unless you pause it.

For true simultaneous browsing, independently log in to the **same Telegram account** in another namespace (for example `enricher-read`) using TDL's standard login:

```powershell
tdl -n enricher-read --ntp pool.ntp.org login -T qr
```

Then enter `enricher-read` in **Settings → Read namespace (optional)**. Leave the main namespace unchanged. This optional login is used only for queries. Do not copy a session database or use a different account: Enricher does not compare the accounts automatically. The configured transfer concurrency still applies to files inside each transfer batch.

### Minimize to the notification area (Windows)

In the toolbar, select **Window → Minimize to tray**. The preference is off
by default and is saved independently of transfer settings. Minimize normally
or use **Window → Minimize now**. The Windows notification icon appears only
while minimized; the taskbar button is removed only after the icon is
registered. Click the icon to restore the window, or right-click for **Open
Enricher** and **Exit**. The usual close confirmation/protection remains in
effect, including for Exit from the tray.

This keeps the native window minimized rather than hiding or destroying it,
so the existing minimized queue processing and completion callbacks remain
active. If the tray/shell cannot be registered, normal minimization remains
available. Explorer restarts trigger icon recovery. The tray uses native
Windows APIs, without another rendering loop or a tray worker thread.

### UI performance diagnostics

**Memory snapshot**: open **DBG → Copy memory snapshot** to copy a one-off
report without starting performance recording. It includes process working set
and private commit, local directory/entry estimates, unique Telegram snapshots,
queue counts, Activity and DBG buffer allocations. Browser sizes are estimates,
not total heap or GPU memory. The shared Telegram browsing history holds at
most eight recent lists and an estimated 4 MiB; open tabs can retain additional
lists, and a cache miss reloads via the normal browse policy. Refreshing a
location updates other open tabs at that location. Local tabs load on first
display and collapsed tree branches release their cached listings, which are
read again when expanded. Cache eviction never changes queued work or durable
upload confirmations.


Enricher uses a static busy indicator and updates background progress at about
5 Hz (1 Hz while minimized, when the platform delivers updates). Mouse and
keyboard interactions and worker completion can still wake the UI immediately.
Only visible Activity rows are painted; **Copy** retains the original bounded
96 KiB log, and upload receipts are unaffected.

Use **DBG → Start recording** in the top toolbar to record UI performance in
two-second windows. Close the diagnostic window if desired; recording keeps
running. Compare idle, active transfers, F9, restored/maximized windows and
minimized operation, allowing several seconds per condition. Open **DBG** again
to stop recording and **Copy report**. Starting/resetting a recording clears
the previous samples; the last 120 completed windows are kept in memory only.
Reports include update callbacks per second (not GPU presentation FPS), update
and eframe CPU-time percentiles, event/log rates, app-triggered wake requests,
window state, and Windows process CPU/working set/private commit. The
diagnostic adds a one-second idle wake while recording; use Task Manager for
GPU utilization and stop recording when finished. No paths, filenames, account
details, or Telegram messages are included in this report.

### Music job summaries

FLAME disables its histogram and reports compact live progress. Expand **Music summary** on a job to see metadata/lyrics/artwork sources, ReplayGain and conversion results, validated variants and whether they were confirmed by Telegram or saved locally. **Copy music summary** copies all retained reports, independently of the bounded Activity log. Reports stay with their jobs until they are removed. Provider responses are cached briefly in memory for identical requests, remain subject to exact matching, and HTTP 429/503 triggers a cooldown without per-track retry delays.

### Clock and network recovery

New configurations use the Windows system clock (empty NTP host). Existing configured hosts are preserved. When clock fallback is enabled, a failed read-only connection can retry with alternate clock sources, with a brief cancellable backoff. Transfer retries are automatic **only** for the specific TDL client clock initialization failure before transfer activity. A successful alternative is preferred for up to ten minutes, avoiding repeated timeouts between batches. If a transfer may have begun, its normal review/checkpoint path remains unchanged. This does not change Windows time or retry authentication failures. Keep the system clock synchronized.

### Interrupted uploads

Normal uploads, automatic music uploads and recursive folder uploads keep a local frozen plan and append-only receipts in `transfers/<job-id>/`. ForumClone emits `Sent` only after Telegram confirms a file or binary part. Those confirmed entries are skipped on resume, including completed FLAC/MP3 variants. Prepared music copies are kept only until that source is fully confirmed. Standard TDL uploads record a batch only after a successful exit.

For a partially confirmed split file, the first normal upload still uses ForumClone's native streaming split. On resume Enricher stages just one pending byte range at a time (the exact `.001`, `.002`, etc. suffix), sends it as a binary document, then discards the temporary copy. This requires free space for up to one configured 2000/4000 MiB part. Source length and modification time must remain unchanged. No byte-level MTProto resume is attempted. If a send reached Telegram but its acknowledgement was lost, there is no reliable way to distinguish it from a missing file using the current CLI. Inspect unconfirmed entries shown in Activity before retrying. Folder-to-topic jobs, downloads and remote forwarding do not have this local upload journal; they keep the underlying engine's state and require manual review before retrying.

The queue and settings persist in `%LOCALAPPDATA%\Enricher\state.json`; probes are under `probes\` and forward checkpoints under `forumclone\`. Open local folders, expanded trees and remote tab selections persist, but Telegram message lists are cached only in memory (up to eight locations per tab). After connecting, invalid destinations are cleared. No session credentials are copied into Enricher. Interrupted jobs may temporarily retain their local music variants and checkpoint; completed or explicitly removed jobs clean up their transfer directory. Activity is kept in memory and can be copied to the clipboard.

## Important limitations

- Experimental desktop application; live Telegram operations and Windows behavior require user testing. It is not a full FTP replacement yet.
- Only channels and groups are shown; personal chats/Saved Messages are not exposed as destinations in this version. No automatic Telegram login, destructive actions, deletion, or background uploads at startup.
- Recent file browsing is bounded and optionally automatic; no full-history paging or continuous sync yet. Local-to-local copying supports files only, not directory trees. Remote rename/delete/edit is not exposed: the current backend has no standalone topic-renaming or existing-message editing command; full ForumClone topic synchronization is a separate operation. Local directory uploads skip symlinks/junctions for safety. Folder-to-topic jobs use ForumClone directly.
- On partial failure or unexpected termination a transfer is marked **Check destination**; a user-requested interruption is marked **Paused**. Confirmed upload receipts survive restarts, but an unconfirmed in-flight send is ambiguous. Do not retry blindly. Existing pre-0.1.2 interrupted jobs have no upload receipts. Read-only queries can be cancelled independently. The controlled transfer uses a private Windows Job Object to stop descendants with the parent; it fails closed if the process cannot be contained.
- The automatic music profile supports FLAC and MP3 initially. Online lookup sends textual track identifiers and duration to the selected services; disable these options in Settings for offline enrichment. Missing/ambiguous results remain missing. Existing embedded lyrics suppress all lyrics lookups, and matching downloaded LRC is preferred over plain lyrics. File tags are copied via FFmetadata; unusual ID3 frames and additional artwork beyond the first attached cover are not guaranteed. Each staged result is checked for codec, duration, key tags, artwork and lyrics before sending. The original source is unchanged.
- Track ReplayGain is measured with FFmpeg's replaygain filter; album gain is not calculated, and source album tags are not applied to derived MP3. The shared recording ID is written to both variants; automatic consumption of that ID by Replay and chat-level catalogs are future integration work.
- Online providers may decline or rate-limit requests. No provider result is uploaded automatically to a public metadata service; unknown/failed online lookups are skipped. Prepared music variants are retained until confirmed or the job is removed; if a send is ambiguous, verify Telegram before repeating.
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

- Additional remote file browsing and parallel queues, engine-level byte resume and fully checkpointed folder-to-topic transfers.
- Replay profile: album ReplayGain, more input containers, manual review of uncertain provider matches, richer synced lyric types, catalog export and explicit adoption of the shared recording ID in Replay.
- Versioned compact manifests compatible with Replay and Relay, with message IDs captured from successful uploads; incremental remote-library analysis rather than rescanning everything.
- Relay profile: probe video streams, enrich the manifest, binary splitting delegated to ForumClone; video conversion presets later.
- Generalized desktop workspace for future Recall/photo support; Linux after Windows validation.
