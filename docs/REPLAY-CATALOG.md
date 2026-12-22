# Replay catalog protocol v1

Enricher 0.1.6 is the **producer**. Replay 0.6 (Android) must implement the
consumer. This format is independent of the local SQLite schemas of either
application. Do not copy Enricher's SQLite file to Telegram.

## Producer workflow

* Upload new music normally. ForumClone 0.3.6+ emits an exact acknowledged
  MTProto channel, topic and message ID; Enricher retains metadata for each
  confirmed unsplit audio document while the local file is still available.
  This does not send an extra document per song or modify original files.
* For an existing library, select a channel or an individual forum topic in
  the Telegram tree, then **Replay catalog → Scan source incrementally**.
  Selected audio and a full verification are also available. Scans inspect
  embedded metadata only, temporarily downloading missing/changed audio
  documents (up to 512 MiB each). Already indexed matching document IDs,
  sizes and names do not need another audio download. Files with missing
  metadata still need Replay's native fallback. Verification does not
  produce deletion records or change audio messages.
* **Publish pending catalog** queues publication to that exact source.
  A durable outbox and a confirmation lookup on interrupted sends minimize
  duplicate batches. An unchanged entry does not produce a new batch.
  Published documents are retained; do not delete them until a consumer
  no longer needs them. No catalog goes to Saved Messages.
* Only use an authorized source. The catalog is readable by all members
  with access to that source, like its audio; it is not end-to-end encrypted.

## Wire format

A normal Telegram document within the same source:
`replay_catalog_v1_<chat>_<topic>_<first 24 hex digits of SHA256>.json.gz`.

Caption, space-separated and case-sensitive:
`ReplayCatalogV1 <chat> <topic> <64 lowercase hex SHA256> <entry count> <unix seconds>`.

SHA256 is over the exact **decompressed UTF-8 JSON bytes**, not compressed
bytes, not a parsed/reserialized object. The timestamp is informational;
it is not a trusted revision clock. The gzip is a single JSON object.

See [replay-catalog-v1.example.json](replay-catalog-v1.example.json).
Fields:

* `schema`: exactly `ReplayCatalogV1`; `version`: integer 1.
* `source.peer`: exactly `channel` (includes supergroups).
* `source.chat`: positive MTProto channel ID; `source.topic`: raw MTProto
  forum topic ID, or 0 for a non-forum source. General is topic 1.
* `entries`: up to 128 entries. Each references a confirmed message ID in
  this source. `message`: positive MTProto server message ID, **not TDLib ID**.
  `document`: optional signed 64-bit MTProto document ID as a decimal
  string; `file`: exact Telegram filename; `bytes`: exact document bytes.
* `recording_id`: optional `sha256:<64 hex>` identifying an explicitly
  related recording. Generated variants carry the same ID; it comes from
  the source FLAC bytes or a previously embedded valid ID. A standalone
  untagged FLAC can reconstruct its ID from its bytes. This is not a
  decoded audio fingerprint, nor a duration/title heuristic.
* `duration_ms`, `sample_rate`, `channels`, `bitrate`: numeric, zero when
  unavailable; bitrate in bits/second; `codec`: FFprobe codec name.
* `tags`: whitelisted strings (when present): title, artist, album,
  album_artist, genre, track, disc, date, musicbrainz_trackid,
  musicbrainz_albumid, musicbrainz_releasegroupid, lyrics (plain or
  timestamped, canonical lyrics tag), replaygain_track_gain,
  replaygain_track_peak, replaygain_album_gain, replaygain_album_peak.
  Preserve original values and parse gain/peak with finite range checks.
* `artwork`: optional per-entry SHA256 key into the top-level `artwork`
  object (hash → standard Base64 JPEG). Maximum dimension 600 pixels,
  maximum decoded JPEG size 512 KiB; shared images stored once per batch.
  `embedded_art_complete` is false if extraction failed, true if a cover
  was extracted or FFprobe reported no attached cover.
* Limits: 8 MiB uncompressed JSON, 128 entries, 512 KiB per decoded JPEG;
  lyric strings ≤256 KiB UTF-8, other tag strings ≤4096 bytes.

## Replay integration checklist

1. Discover documents by caption in **selected sources only**, with an
   incremental cursor on server message ID; never search every chat or
   interpret arbitrary files as catalogs. Verify actual posting chat/topic
   and filename, bounded gzip decoding, SHA256, schema, version and sizes.
   The hash detects corruption, not authenticity; source membership is
   not proof a sender is trusted. Only import catalogs from the account
   owner or a sender the user explicitly trusts.
2. Map positive MTProto channel ID to TDLib supergroup chat ID
   `-1000000000000 - chat`, and normal server message ID to TDLib message ID
   `message << 20`, using checked 64-bit arithmetic. Confirm against a
   real indexed TDLib message (never blindly insert guessed IDs).
   Resolve raw topic IDs against TDLib's actual topic/thread API, including
   its legacy shifted thread IDs. Do not compare raw topic integers to
   legacy message_thread_id values without normalization.
3. Join by account, actual chat, normalized topic and actual message ID.
   Validate the live audio document, exact filename, size and document ID
   where available. Bind to the message's current TDLib unique file
   identity; invalidate imported metadata if the document changes.
   Never store or infer a per-device TDLib file ID from the protocol.
4. Save catalog cursor/imported entry digest and server catalog message ID
   transactionally. For multiple valid records of the same audio, prefer
   the latest actual catalog message ID (not the PC wall clock). Ignore
   stale/duplicate records. Reject mismatched scope, malformed or
   untrusted entries. Do not import arbitrary comments, access hashes,
   local filesystem paths, credentials or URLs.
5. Apply tags, verified JPEG art, lyrics and measured ReplayGain through the
   existing Library, ArtCache and Lyrics paths; do not overwrite user
   edits or personal history/favorites. Keep the existing autonomous
   metadata indexer for missing/invalid fields and files without catalogs.
   Mark the existing metadata state ready only when appropriate. Prefer
   indexed tags over fetching metadata from the audio again.
6. Group explicit recording IDs within the current account/chat/topic;
   distinct message IDs remain valid quality alternatives. Never group
   different versions on title alone. Keep the native grouping fallback
   for files without explicit identity. Only Replay chooses Wi-Fi/mobile
   playback quality. Validate duration compatibility before grouping.
7. Test a new FLAC/MP3 pair, duplicate names, different topics, wrong
   source, corrupted/oversized gzip, shared artwork, legacy topics,
   repeated imports, replacement audio and offline fallback. Test with
   a real TDL and TDLib export before enabling automatic import by default.

No catalog record authorizes playback of an inaccessible message. Catalogs
are advisory library metadata; Telegram remains the source of audio and
the account's access controls. No catalog document needs to be downloaded
again after a successful validated import.
