# How Apple's host batches a Music sync: sending and removing tracks

This chapter describes how Apple's own Windows host, the "Apple Devices" application, structures one Music sync: how many ATC sessions it opens, how it splits the operations, the order in which additions, updates and removals go into a session, and how it schedules uploads and conversions. Section 12 compares it with `rustunes`, which sends a sync as a sequence of sessions and verifies each before the next. The protocol itself (messages, the operation plist, signing, completion) is in chapter 02. The receiver's behaviour is in chapter 05, and the tool's design is in chapter 07.

## Contents

1. Scope and provenance
2. Evidence labels and conventions
3. Summary
4. One sync is one session
5. The operation file: at most 500 operations per file
6. Order of operations inside a session
7. How removals are chosen and sent
8. How uploads and conversions are scheduled
9. Waiting, keep-alives and failure
10. Reset is not a clear
11. Wi-Fi and USB
12. Comparison with `rustunes`
13. Open questions
14. Evidence

## 1. Scope and provenance

The findings come from static analysis of the disassembly, along two paths: how the host sends new tracks and how it removes tracks. The two were checked against each other, against a second reading of the key addresses and against the two Apple reference sessions, the reset reference session and the delta reference session (section 14.2). No Apple code was run. No phone was used, except for the tool's own sessions that section 12 cites from chapters 05 and 07.

The main build is Apple Devices 1.1540.23042.0. Every function on the paths below was mapped to the newer build 1.1540.24088.0 by instruction shape, and constants were spot-checked there (section 14.3). AirTrafficHost.dll was read only as far as the message send path.

## 2. Evidence labels and conventions

| Label | Meaning |
| --- | --- |
| CONFIRMED | Seen in disassembled or decompiled code and data flow, or in a captured Apple session. |
| INFERRED | Follows from confirmed facts, or from names, strings or analogy, but was not shown directly. A log string on its own is INFERRED. |
| OPEN | Not answered by the available evidence. |

Addresses are virtual addresses in `AMPDevicesAgent.exe` 1.6.4.90 (ImageBase `0x140000000`) unless marked otherwise. String addresses are virtual addresses too. In `.rdata` they are `0x1400` above the file offsets that chapter 02 uses: the format string `Sync_%08X.plist` is at file offset `0x9a4538` and virtual address `0x1409a5938`. Chapter 02 also quotes some functions by their 1.1540.24088.0 RVA (for example `0x468fbc` for the writing fiber, `0x140468e94` here). Section 14.3 maps the two builds.

## 3. Summary

| Question | What Apple's host does | Label |
| --- | --- | --- |
| Sessions per sync | One. A sync sends one `RequestingSync` and puts every pending operation of the sync in that session. | CONFIRMED |
| Cap per session | None by count, bytes or time. The only size rule is free space on the phone, computed over the whole pending set. | CONFIRMED |
| Count limit anywhere | At most 500 operations per operation file. Several files go into the same session, with one `revision`. | CONFIRMED in code; never observed on the wire |
| Additions and removals together | The same operation array and session. Order inside the sync pass: removals, additions, playlist copies, and the metadata updates of matched tracks last, when the pass's change transaction ends (section 6). | CONFIRMED in the code of 1.1540.24088.0 (not exercised on a phone); the earlier reading that updates come first was wrong |
| Removal operation | One `delete_track {operation, pid}` per track. Never `delete_album` or `delete_artist` for this phone. | CONFIRMED |
| Removed files | The host never touches them over AFC. The phone removes them. | CONFIRMED on the removal path |
| Upload concurrency | One file at a time through a single worker. No wait on the phone between files. | CONFIRMED |
| Upload order | Audio-bearing manifest entries first, in the phone's manifest order, then artwork-only entries. | CONFIRMED |
| Conversion | Starts once the manifest arrives, on a thread pool that works ahead of the file being uploaded. Nothing is converted before the session. Pool size: the preference `max-transcode-threads` (default 3, at least 1), cut to the processor count minus one. | CONFIRMED |
| Verification between batches | None. The host sees only session success or failure. | CONFIRMED |
| Retry | None inside a sync. A failed file gets `FileError` and the session goes on, except for the error codes of section 9, which end the whole queue. A failed session sends `SyncFailed` and keeps its pending operations for the next sync. | CONFIRMED; the absence of a retry is bounded by what was searched (section 9) |
| Wi-Fi vs USB | No separate session or upload path. | CONFIRMED |

## 4. One sync is one session

CONFIRMED. `ATHostConnectionSendSyncRequest` (import at `0x140823798`) has exactly one call site in the agent, `0x14046d37e`, inside the request-sync function `0x14046cfec`. That function has two callers:

- `SynchronizeDevice` (`0x14056fc74`), the sync master, at `0x140570155`, before the sync pass;
- the operation-writing fiber `0x140468e94`, at `0x140468fd8`, only when no session is active (`[handler+0xf210] == 0`). This is the background sync path.

A request that arrives while a session is in states 2 to 6 cancels the running session first (log "canceling previous sync", `0x14046d1ca`). At most one session is active per device. The session states (`0x140455cac`) are 0 Unknown, 1 Idle, 2 RequestingSync, 3 ReadyForSync, 4 SyncingMetadata, 5 FinishedSyncingMetadata, 6 TransferringAssets, 7 Finished, 8 Failed and 9 Canceled.

The master drives one session in a fixed order. It requests the sync and waits for `ReadyForSync`, runs the reverse-sync and housekeeping steps ("updating play counts from device", "copying playlists from device"), runs the sync pass ("syncing tracks", `0x14056577c`), album artwork and autofill, starts the writing fiber and waits for it (`0x14046dd80`), then sends `FinishedSyncingMetadata` and waits for `AssetManifest` or `SyncFinished` (`0x14046d73c`). None of these steps loops over batches.

Between the request and the first Music step the master runs two stages that are not part of the Media dataclass. In 1.1540.24088.0 the order is: the request (`0x140570291`, whose failure is logged as "NotifyAirTrafficSyncStarted failed"), a backup ("BackupMobileSyncDevice", `0x14057044e`), the crash-report copy (logged as "SynchronizeMobileSyncDevice", `0x1405704f0`), then "updating play counts from device" (`0x14057057a`) and the steps above, with "syncing tracks" at `0x140570c3b`. CONFIRMED in the code of 1.1540.24088.0: the order, and what the two stages do. The backup stage (`0x14056e624`) runs a "BackupThread" (`0x14056e1f4`) that calls `AMSArchiveBackup` when option bit 25 is set and `AMSBackupWithOptions` when bit 24 is set (chapter 10, section 7.1). It is a device backup. The second stage is not a sync of contacts and calendars, as its log name suggests, and an earlier version of this chapter said so. Its thread (`0x14056ea1c`) does one thing when option bit 26 is set: it copies crash reports off the phone (`AMSConnectToCrashReportCopyTarget`, `AMSGetNumberOfCrashReportsToCopy`, `AMSCopyCrashReportsFromTarget`, in `0x14056d66c`). Neither stage builds an ATC message or touches the operation arrays. The Media session does not use their results. It does wait for them: when either stage returns an error the master logs it and ends its pass without running the sync pass (the error labels at `0x140570463` and `0x1405710fc`), so no operation is written for that pass. The capture of chapter 10, section 8.2 shows the backup question right after `RequestingSync`.

CONFIRMED: no count cap. The sync pass `0x14056577c` walks the whole library difference once. Its only limits are byte budgets: "required free bytes", "minimum free bytes", "copying exceeded free bytes" and `remainingFreeBytes > 0`. A search of the sync pass, the writing fiber, the manifest worker, the copy fiber, the sort comparator, the track handler and the queue functions for comparisons with 100, 500, 1000 and 10,000 found only the 500 of section 5. After the operation files are written and before `FinishedSyncingMetadata` is built, the writing fiber sums the size of every track still to copy and logs "total bytes to copy = %llu, available free bytes = %lld, required purge bytes = %llu" (`0x1404693ed` to `0x140469500`; in 1.1540.24088.0 the sum follows the write loop of `0x140468fbc`, for a new session only). The purge figure is passed into `FinishedSyncingMetadata`. An earlier version of this chapter said the sum came before the writing. That is the whole-session size check, and nothing splits the session by size or count.

CONFIRMED in the reference sessions. The reset reference session staged 401 operations in one session (`update_db_info`, 399 `insert_track`, one `insert_playlist`) and the phone asked for 54 assets in one manifest. The delta reference session staged 402 operations in one file. Each had one `RequestingSync` and one `FinishedSyncingMetadata`.

A second session follows the first only when another sync request arrives during it. CONFIRMED: calling the fiber starter `0x1405712cc` while a sync fiber runs (`[handler+0x6aa9]`) only sets a restart flag (`[handler+0x6aaa] = 1`, at `0x140571502`). When the running fiber ends, the master logs "not sending SyncFinished due to sync restart" and "restarting sync fiber" and starts a fresh fiber. The number of pending tracks never starts a second session.

The per-session counts of the Linux sessions in chapter 02, section 12.6, are the batch sizes of `rustunes` (`--batch-size`), not a limit of Apple's host.

## 5. The operation file: at most 500 operations per file

CONFIRMED in code, both builds. The file-set writer `0x140466bc4` compares the 16-bit device word at `[handler+0x64]` with `0x700` (`0x140466bfe`):

- At `0x700` or above, it loops. Each pass takes `min(500, remaining)` operations (`mov r14d,0x1f4` at `0x140466c1f`, `cmovl` at `0x140466c31`). It calls the per-file writer with chunk index 0, 1, 2 and so on, and stops when nothing remains.
- Below `0x700`, it makes one call with index -1 and the whole array.

The per-file writer `0x1404666f0` builds `{operations, revision, timestamp}`. It names the file `Sync_%08X.plist` after the chunk index when the index is 0 or more, and after the revision otherwise (`cmovns` at `0x1404668c9`). It serialises the file as a binary plist, stages it over AFC, signs it with `GrappaHostSign` and writes `<name>.cig` beside it. Every chunk has its own sidecar, and every chunk carries the same `revision`, the sync anchor. The anchor goes up once per write round (`0x14046914d`), not once per chunk.

`FinishedSyncingMetadata` (built at `0x14046d620`) carries `SyncTypes`, `DataclassAnchors` and `PurgeDataBytes` but no file count. CONFIRMED in the code of 1.1540.24088.0: the two senders, the builder at `0x14046d748` (with the purge figure) and `ATHostConnectionSendMetadataSyncFinished` (`AirTrafficHost.dll` RVA `0x31a60`, without it), put these keys into the message and no others. The phone finds the files by listing the staging folder, not by a count: chapter 02, section 8.2 (CONFIRMED in the code of iOS 27.2, not exercised on a phone).

The device word gates three things: chunked files at `0x700` and above, a branch in the upload completion callback at `0x600` (`0x14045baaf`), and album and artist operations below `0x800` (`0x140468387`, `0x14046a184`). Chapter 10, section 7.1 adds two more gates, `0x500` and `0x840`.

CONFIRMED in the code of 1.1540.24088.0 (not exercised on a phone): the word is the phone's OS version. The device-record loader `0x14051c964` reads a table (`0x1409184e0`) whose row for `ProductVersion` (`0x140918720`) puts that string at offset `0x16` of the 0x6650-byte device record. The packer `0x14051c64c` parses it as "%u.%u.%u" and returns `major << 8 | (minor & 0xf) << 4 | (patch & 0xf)`, stored at record offset `0x14` (the call is at `0x14051cadf`). The setup function `0x1404af174` builds the record with `0x14051f380` (call at `0x1404af214`) and copies it to `handler+0x50` (`memcpy`, call at `0x1404af262`), so the word at `handler+0x64` is record offset `0x14`. The `ProductVersion` entry comes from the phone's own lockdown value: the routine that collects the device dictionary (`0x1405bbd50`) copies `ProductVersion` into it from the phone's lockdown values. The gates are therefore OS versions: `0x500` is 5.0, `0x600` is 6.0, `0x700` is 7.0, `0x800` is 8.0 and `0x840` is 8.4. A phone on iOS 27 gives `0x1b00` plus the minor and patch nibbles, so it is above every gate: chunking is on, and album and artist operations are never sent. The reference sessions agree: Apple's full reset of this phone carried no album or artist operations, and the delta reference session's file was named `Sync_00000000.plist` with revision 10, which is the chunked naming. The function `0x14051f380` builds the record that holds the word, and then reads it: it compares the word with `0x600`, `0x700`, `0x800`, `0x840`, `0x900`, `0x930`, `0xa00`, `0xb00`, `0xc00`, `0xf40` and `0x1a00` to set the device's capability flags in the record (chapter 09, section 7.2).

The host-side loop is CONFIRMED (chapter 02, section 8.1; re-read in 1.1540.24088.0, where the writer is `0x140466ce8`: the comparison at `0x140466d22`, the `0x1f4` chunk size at `0x140466d43`, one timestamp for all chunks). What the phone does with more than one operation file is known from its code only (chapter 02, section 8.1, CONFIRMED in the code of iOS 27.2): it lists the folder, keeps the `Sync_*.plist` names in name order, checks every file against its `.cig`, then reads all of them in order inside one import session and one transaction, and applies the playlist operations after the last file. It was not exercised on a phone, because no recorded session, Apple's or Linux's, staged more than 500 operations. Apple's largest is the delta reference session's 402.

A second write round inside one session reuses the first file name. CONFIRMED in the code of 1.1540.24088.0: the writing fiber (`0x140468fbc`) re-reads its pending mask (`0x14046674c`, true for a dataclass whose array is longer than its written count) after each round and loops while any dataclass has more. Each round writes only the operations added since the previous one (the slice starts at the written count), increases the anchor, and calls the file-set writer with chunk index 0 again. For a phone at `0x700` or above that is `Sync_00000000.plist` again, so a second round replaces the first round's file and `.cig` while the phone has not yet read them (it reads them after `FinishedSyncingMetadata`). Whether a library change can arrive during a write in practice was not shown.

## 6. Order of operations inside a session

CONFIRMED (the append model). The change handler `0x140469b04` is the host library's synchronous notification callback (dispatched through `[library+0x1e40]` at `0x140367736`). Each library change posts a code, and the handler appends the matching operation to the end of the dataclass's array (`0x14046a646`):

| Code | Operation |
| --- | --- |
| `atri` | `insert_track` |
| `mtri` | `update_track` |
| `dtri`, `htri` | `delete_track` |
| `tdap`, `tdpd`, `atmp` | `insert_playlist`, `update_playlist` |
| `tdrp` | `delete_playlist` |

So the order inside a session is the order in which the host changes its copy of the phone's library. Merging looks only at the last element:

- A new `insert_track` replaces an immediately preceding `update_track` of the same pid (`0x14046a5f7` to `0x14046a624`).
- An `update_track` after an `insert_track` or `update_track` of the same pid is merged into it (`0x14045b018`, "mergedOperation").
- An `update_track` with no keys besides `operation` and `pid` is dropped (`0x14046a0a0`, "skipping update_track operation").
- A `delete_track` is appended and prunes nothing.
- Only playlist, album and artist operations prune earlier inserts or updates of their pid (`0x140469838`, `0x14046a96a`, `0x14046a9cc`).

`update_db_info` is put at index 0 of a non-empty Media array (`0x140468654`), so it lands in the first file. An empty array skips staging and the anchor step (chapter 02, section 8.3). Arrays are kept per dataclass: Media at `[handler+0xf248]`, Ringtone at `+0xf280`, VoiceMemo at `+0xf2b8` and Book at `+0xf2f0`. Music tracks go to Media.

The sync pass changes the library in this order. Its addresses and those of the steps are 1.6.4.90's (the pass is `0x14056577c`; in 1.6.4.94 it is `0x1405658b8`, section 14.3):

1. It marks every device-side track the selection no longer wants (bit `0x80` at `[track+0xc2]`, loop `0x140567633` to `0x14056788d`, log "marking track for delete").
2. It walks the matched source and device pairs (`0x140567b03` to `0x140567f85`). For each pair it keeps the device track ("library version is older"), leaves it marked for replacement ("replacing track ... on device since library version is newer"), or syncs its metadata and clears the mark. The metadata change does not post `mtri` at once (see below).
3. It deletes every marked track: `call 0x140564b08` at `0x140568297`.
4. It copies the new tracks ("copying track"), each posting `atri`.
5. It copies playlists, then deletes playlists and empty playlists ("copying playlist", "deleting playlist", "deleting empty playlist").

Removal before addition (steps 3 and 4) is CONFIRMED by code order. A replaced track therefore becomes `delete_track` followed by `insert_track` in the same session, as chapter 05 found on the receiver.

The metadata updates of step 2 do not come first. They come after the removals and the additions. CONFIRMED in the code of 1.1540.24088.0 (not exercised on a phone; the delta reference session contains no removal to show it). This corrects an earlier reading from code order alone.

The next four points were read in 1.6.4.94 (Apple Devices 1.1540.24088.0), so every address in them is that build's, not the 1.6.4.90 addresses of the steps above.

- The sync pass (`0x1405658b8`) opens a change transaction on the track data at its start (the opener `0x140366a00`, call at `0x140565c65`) and closes it at its end (the closer `0x14036717c`, call at `0x140566ade`). Nested openers and closers inside the pass only count up and down.
- Step 2 writes the matched track's fields through `0x140356de4` and `0x140356fa4` (calls to the marking routine `0x140390a08` at `0x140356e7f` and `0x14035789e`). The marking routine sets a pending bit on the track (`0x4` of `[track+0xc6]`) and a pending flag on the track data (`0x10` of `[trackdata+0x1df0]`). It posts nothing.
- `mtri` is posted by one routine only, `0x140390d20`, for a track whose pending bit is set. Its single caller (`0x140366dca`) is the flush in `0x140366c34`, which the closer reaches when the transaction count falls to 0 (`0x140367291`). The only other caller of the flush is an idle handler (`0x14036aa54`, call at `0x14036ae8d`), which checks that the transaction count is 0 first.
- `delete_track` and `insert_track` are not deferred. The removal chain and the track copy call the library's synchronous dispatch (`[library+0x1e40]`, section 6 above) as they run, so `dtri` and `atri` enter the array during steps 3 and 4, and the pending `mtri` of step 2 enters it when the pass ends.

So the order inside a session is: operations posted before the sync pass (the play-count stage), removals, additions, the metadata updates of matched tracks (all at the end of the pass), and then whatever the later master steps post. Playlist operations of step 5 are posted while the transaction is open. Whether an `update_playlist` is deferred in the same way as `mtri` was not traced.

The master's own steps add their operations around the sync pass. The delta reference session shows the result: index 0 `update_db_info`, index 1 an `update_track` with play and skip counts read from the device, index 2 the new track's `insert_track`, then 399 `update_track` carrying artwork cache fields from "syncing album artwork". Operations are not sorted by kind.

## 7. How removals are chosen and sent

CONFIRMED (mechanism). The host computes the removal set against its own saved copy of the phone's library (`[handler+0x30]`), not against a live listing. The phone sends no track inventory: its startup messages carry `AssetMetrics` (in the delta reference session: a music count of 399 and a size) and `InstalledAssets`, but no list of tracks. The only resynchronisation test is the anchor comparison of section 10. CONFIRMED in the code of 1.1540.24088.0, bounded to the host's inbound messages: the dispatcher (`0x1404614e0`) has a table of twelve commands (`SyncAllowed`, `RequestingSync`, `ReadyForSync`, `AssetManifest`, `SyncFinished`, `SyncFailed`, `Progress`, `Ping`, `FileError`, `AssetMetrics`, `InstalledAssets`, `ConnectionInvalid`), and none carries a track list. The `AssetMetrics` handler (`0x140460b6c`) reads only the three disk sizes (`_PhysicalSize`, `_FreeSize`, `_PurgeableSize`) and a count and size per media kind. The `InstalledAssets` entry points at a one-instruction return (`0x1401e3130`), so the host ignores that message. What the phone could send but the host never reads is a question for the phone's code (chapter 02, section 6.2).

A host-synced track whose instance is no longer selected for the device gets its mark set (`or [track+0xc2],0x80`, `0x1405676c6`). The selection predicate is `0x140496c8c`, which calls `0x140496be4` and `0x14049562c`. Device-origin tracks, autofill tracks and similar special classes have their own predicates (`0x1404c3a28`, `0x1404c38b8`, `0x140588a6c`). What each flag byte at `[track+0xc5]` means is INFERRED. The code of 1.1540.24088.0 narrows it. Bit `0x4` is set by the routine `0x140493150` (`0x14049329d`), on a track it has matched to an entry found through `0x14033be84`, and it is the bit that makes the change handler skip the track's `delete_track` and `insert_track`. Bit `0x40` is set where a track is created from device data: in `0x14035ead8` (`0x14035ebfd`, the reverse-sync path) and in `0x1405335e8` (`0x1405339b2`). So `0x40` looks like "created from the phone". The other bits were not followed. The meaning of the bits stays INFERRED.

The delete step `0x140564b08` collects the marked tracks into a list and, for each one, logs "deleting track", calls `0x140564a68`, then calls `0x140560070`.

- `0x140564a68` adds the track's size to a "pending delete bytes" counter (`[ctx+0x3d8]`) and tail-calls `0x14038f7f4`, which removes the track from the in-memory library. The library marks it deleted (`[track+0xc3] |= 1`) and posts `dtri` (`0x14038e6c1`). The change handler builds `delete_track {operation, pid}` through `0x140461900`, if the track belongs to the synced library and `[track+0xc5] & 4` is clear (`0x140469de2`).
- `0x140560070` is a time-throttled progress and cancel poll. Every 5 ms it yields, and it returns `0xffffff80` if the sync was stopped. It never waits for the phone.

So every removed track is one bare `delete_track`, with no per-track wait. Playlists the sync pass deletes become `delete_playlist`. `delete_album` and `delete_artist` exist but need the device word below `0x800`, which is false for this phone, so the host never sends them. Chapter 05 found that the phone ignores both.

CONFIRMED: no file work for a removal. None of the functions on the removal chain (`0x140564b08`, `0x140564a68`, `0x140560070`, `0x14038f7f4`, the library dispatch and `0x140469b04`) calls AFC. The agent does import `AFCOperationCreateRemovePath` and `AFCOperationCreateRemovePathAndContents`, but they sit in generic AFC wrappers reached through function pointers, and no link from the track-removal path to them was found. In 1.1540.24088.0 the two wrappers are `0x1405aa7c4` (remove path) and `0x1405acdf0` (remove path and contents). Nothing calls them directly. The one reference to each is a store into a table of AFC file operations that `0x1405ae8cc` fills (`0x140b9c290` and `0x140b9c328`, entries 14 and 33 of the table at `0x140b9c220`). The users of that table call through its entries, so their callers are not named in the code, and which of them can run during a Music sync is OPEN. The phone removes the audio file itself (chapter 05).

No Apple capture contains a `delete_*` operation. Everything in this section comes from static code.

## 8. How uploads and conversions are scheduled

### 8.1 The manifest becomes one sorted queue

CONFIRMED. The `AssetManifest` worker `0x14045ef4c` deep-copies each entry and stamps it with `Dataclass` and a running `AssetManifestIndex` (counter `[handler+0xf318]`). It appends the entry to one array (`[handler+0xf320]`) and sorts the array with `CFArraySortValues` and the comparator `0x14045d9e8`. If the copy fiber is idle (`[handler+0xf348] == 0`), the worker starts it as `AirTrafficAssetCopyFiber` (body `0x14045ddc0`). Photo entries go to a separate queue.

The comparator orders entries by asset class first (`0x14045649c`; Media, Book, Application, Photo and Data differ). Within Media, an entry whose `AssetParts` has bit 0 (audio) set comes before one with only bit 1 (artwork). Ties keep ascending `AssetManifestIndex`. A normal Media manifest is therefore uploaded as its audio-bearing entries in the phone's order, then its artwork-only entries in the phone's order. The host does not reverse it. The Linux observation that "files go up in reverse operation order" is the order of the phone's manifest, not a sort by the host.

The completions of the reset reference session agree with this order: an audio-plus-artwork entry at index 46 completed before an artwork-only entry at index 1, and the lyrics entry at index 0 completed later (chapter 02, section 12.2).

### 8.2 One worker copies one file at a time

CONFIRMED. The copy fiber loops. On each pass it checks the abort flag (`[handler+0xf381]`) and the cancel bit, takes element 0 of the sorted array and hands it to the per-class handler. For a Media track to download, that is `0x14045bc30`. On error it sends `FileError`. Then it yields. The track handler only queues the copy ("copy>  queueing track"), records the request in a pending-assets dictionary keyed by `AssetID` (`[handler+0xf328]`) and returns at once. The whole manifest is therefore queued within moments of its arrival.

The queue is drained by one worker, `CopyFiles` (`0x140228904`), which takes items by index (`[trackdata+0x2d38]`) and runs each one to completion: "copy>  starting track", `JRCopyFiles` (`0x1402264dc`, call at `0x140229399`), "copy> completed track", then the item's completion procedure (`call rax` at `0x140229bba`). When the queue runs dry while the session is in state 6, the worker sleeps and checks again (`0x140229c84` to `0x140229cdf`), because the copy fiber may still be appending.

The upload engine is strictly serial. The concurrency is elsewhere: the copy fiber filling the queue while the worker drains it, the reader and writer threads inside `JRCopyFiles` for one file (chapter 03, section 7.3), and the conversion pool of section 8.4.

The only producers of this queue are the manifest path (`0x14045bf07`), a classic-iPod path (`0x14039dfe7`) and reverse sync (`0x14035eae0`, `0x14045d090`). Nothing copies or converts a file before the session.

### 8.3 FileComplete right after each file

CONFIRMED structure. The completion callback `0x14045b414` runs on the worker right after a copy. It does the following, in order:

1. It queues the asset's remaining parts, such as artwork, lyrics and Genius data (`0x14045a9e0`).
2. It builds the permanent path (`0x14045a6f0`) and renames the staged file (`0x1406b59dc`).
3. It sets the track's permanent location ("setting perm location of track").
4. It calls the completion gate `0x140456fe8`.

The gate sends `FileComplete` through `ATHostConnectionSendAssetCompleted` (`0x140456f00`) once every requested part of the asset is done. Otherwise it logs "not yet sending ... still need asset parts". On failure the callback turns the error into `FileError` (`0x140456a2c`). `FileComplete` therefore follows the end of its file's copy within the same worker step, with no batching and no wait on the phone.

The ancillary parts are queued by rank (`0x140223348`): track kinds 1 to 11, photo 12, artwork 13, lyrics 14, Genius 15 and other 16. A new ancillary item is inserted by walking back from the end of the queue past items of a higher rank. So artwork lands behind every queued track and ahead of lyrics and Genius. Audio items are appended. The bytes of artwork, lyrics and Genius items are "promised data", produced when the worker reaches the item ("failed to copy artwork data for track" is logged from that procedure, `0x1404589fc`). Artwork is not written ahead of time.

CONFIRMED in the code of 1.1540.24088.0: the rank function is `0x1402232c0` (artwork 13, photo 12, lyrics 14, Genius 15, other 16, and kinds 0 to 11 for tracks), and the queue-add routine `0x14022a4d0` places an ancillary item after every queued item whose rank is not higher than its own. So an artwork item goes behind all tracks and behind artwork items already queued, and ahead of lyrics and Genius. The two ways an artwork item is queued differ in time. For an artwork-only manifest entry (`AssetParts` without bit 0), the track handler (`0x14045bd54`, call at `0x14045be69`) queues the part when the copy fiber reaches the entry. For an audio-plus-artwork entry the handler queues only the audio. The artwork part is queued by the completion callback (`0x14045b538`, call at `0x14045b8b7`) when that audio file's copy ends, through the same function (`0x14045ab04`). The artwork of an audio-plus-artwork asset therefore sits behind every artwork-only entry that the copy fiber had queued by then, and ahead of the ones it queues later. The copy fiber takes entries in the sorted order of section 8.1, one per pass, and yields after each (`0x14045dee4`). Whether it has reached the artwork-only entries before the first audio file ends is a matter of timing that the code does not fix. The reset reference session's completion order (audio-plus-artwork entry 46 before artwork-only entry 1) means that in that session the fiber had not yet queued entry 1 when the audio file of entry 46 ended. Which order a given sync gets is OPEN.

### 8.4 Conversion works ahead of the upload

CONFIRMED. The `CopyFiles` loop calls a lookahead pump (`0x14022540c`) on every pass. The pump scans the queue from the next item to prepare (`[trackdata+0x2d3c]`) to its end. While fewer tasks are active than the limit, it creates a conversion task on a thread-pool queue (`0x1402255e8`). The limit is read from the preference `max-transcode-threads` (`0x1402289f0`) with a minimum of 1, and is clamped to the processor count minus one on a machine with more than one processor. The default is 3. CONFIRMED in the code of 1.1540.24088.0: the worker (`0x14022887c`) reads the preference through `0x1406d896c`, whose second argument is the value returned when the preference is absent or not a number, and it passes 3. The result is the smaller of the preference and the processor count minus one (the processor count itself when there is one processor). The pool is created with that many threads on the first conversion (`0x140225560`, log "perf> using %u thread(s) for transcoding"). The log lines are "perf> using %u thread(s) for transcoding", "perf> beginning transcode of track" and "perf> transcode of track ... took %.2f seconds".

When the head of the queue is still converting, the worker logs "perf> waiting for track ... to finish transcoding" (`0x140229063`), sleeps, pumps and tries again. No limit on finished conversions waiting for upload exists. CONFIRMED in the code of 1.1540.24088.0 (`0x140225384`, the pump): its loop runs while the next item to prepare is inside the queue and the number of tasks still running is below the thread limit. The step that counts tasks (`0x140225468`) drops every task that has stopped running, so a finished conversion that waits for its upload takes no part in the count.

Conversion therefore starts when the manifest is queued, runs on up to N threads ahead of the file being uploaded, and overlaps the uploads. Before the session the host computes only size estimates, for the free-space check of section 4.

## 9. Waiting, keep-alives and failure

The host waits for the phone in two places per session, and nowhere between files or between operations:

- **For `ReadyForSync`.** A 120.0 s argument (constant at `0x140a0e2e8`), polled every 0.05 s (`0x140a0e020`). CONFIRMED. In 1.1540.24088.0 (the request routine `0x14046d114`) the deadline is renewed: the Ping handler (`0x1404614c4`) stores the time of each Ping from the phone in `[handler+0xf358]`, and when the loop sees a newer value it logs "got Ping ... waiting for ReadyForSync" and sets the deadline to 120 s from now. So the 120 s are 120 s without a Ping. The phone Pings every 15 s (chapter 02, section 5.4), so the timeout can fire only when the phone has gone quiet. The same renewal applies to the second wait.
- **For `AssetManifest` or `SyncFinished` after `FinishedSyncingMetadata`.** No deadline. CONFIRMED: the wait is called with -1.0 (`0x140a0e610`), and the deadline helper `0x14046cbb4` turns a negative value into `DBL_MAX` (`0x14046cbc8`, `0x140a0e5c0`). The loop (`0x14046db19` to `0x14046dbc1`) polls the state every 0.05 s, records Ping and Progress activity (`[handler+0xf358]`) and treats state 6 or above as success. With no deadline it also has no time limit that a Ping could renew.

Between the last operation file and `FinishedSyncingMetadata` the writing fiber (`0x140468fbc` in 1.1540.24088.0) still does two things. CONFIRMED. First, after the dataclass loop wrote the files for Media, Ringtone, VoiceMemo and Book, it runs the Keybag step (`0x14046785c`) when the Keybag dataclass is requested and the device has the capability. The step reads `afsync.rq` and `afsync.rq.sig` from the AirFair sync folder, checks the signature with `GrappaHostVerify`, and writes the response as `afsync.rs`. Second, for a new session, it sums the bytes to copy (section 4).

`FinishedSyncingMetadata` is sent once, from state 4 (`ATHostConnectionSendMetadataSyncFinished`, call at `0x14046da00`). A second call finds state 5 and goes straight to the wait.

CONFIRMED: Ping. A timer runs while the session is in states 2 to 6 (callback `0x14045e82c`). It sends `ATHostConnectionSendPing` (`0x14045e8ed`) and does not wait for the Pong. A 15.0 s constant (`0x140a0e210`) is passed to the timer creation. CONFIRMED in the code of 1.1540.24088.0 that it is the repeat interval: the starter (`0x14045ea5c`, timer call at `0x14045eb01`, callback `0x14045e950`) creates a repeating run-loop timer with that interval and sets its first fire time to now (`0x1406f1924`). The callback logs "sending Ping" and calls `ATHostConnectionSendPing` while a session is in states 2 to 6, or `[handler+0x6aae]` is set. Otherwise it logs "stopping Ping timer" and stops the timer. The phone closes a link that has been silent for 45 s, or for 180 s for a host with `LocalCloudSupport` over Wi-Fi, and has no limit for such a host over USB (chapter 02, section 14.3). It counts a received Ping as activity, so the host's 15 s Ping keeps the link open through a long import. The host sends no Ping outside states 2 to 6.

CONFIRMED: messages during uploads do not wait for a reply. `ATHostConnectionSendAssetCompleted`, `FileError` (`0x140456fb9`) and `FileProgress` (`0x14046e3f2`, from the throttled progress callback `0x14046e174`) only queue the message. In AirTrafficHost.dll, `ATHostConnectionSendAssetCompleted` (RVA `0x310e0`) calls `ATHostMessageLinkSendMessage` (RVA `0x33670`), which hands the message to `dispatch_async_f` and returns.

CONFIRMED: no overlap between sessions. Before a new session writes its operations, the writing fiber checks the asset-transfer bit (`[trackdata+0x2cc8] & 0x20`). If a transfer is running it logs "airtraffic> aborting asset transfer for device", aborts it (`0x14022bca4`) and polls every 0.05 s until the bit clears (`0x140468f3e` to `0x140468fad`). Apple's host cancels an earlier transfer rather than overlap two sessions.

On success, meaning state 6 or 7 after the metadata phase, the host commits each dataclass (`0x14046ce50`, called from `0x14046dcc8` to `0x14046dcec`). It sets its last anchor to the next anchor, empties the pending array and zeroes the written count. The commit happens when the manifest or `SyncFinished` arrives, before any asset is copied. CONFIRMED.

Failure, CONFIRMED (the policy was INFERRED before 1.1540.24088.0 was read in full):

- **One file fails.** The worker logs "copy>    failed (%.3d)" (`0x1402297a0`), calls the completion procedure with the error, sends `FileError` (`0x140456a2c`, `0x140456c74`), cleans up the partial file (`0x140223b38`) and moves to the next file. No retry counter was found. Bounded: the worker (`0x14022887c` in 1.1540.24088.0), the master and the writing fiber were searched for a loop that tries a failed file or a failed session again, and none exists.
- **Which errors end the queue.** CONFIRMED in 1.1540.24088.0. After a copy error the worker (`0x14022887c`, the code from `0x140229353`) turns the code into a stop code. The loop ends when that stop code is not 0 (`0x140229b7e`, `0x140229e59`). These codes only fail the one file and the loop goes on: -35, 0x234b, -43, -120, -206 and -208. Code -36 does the same only for a classic iPod that has the device flag `0x20`. Codes -19 and -39 do it only when bit `0x8` of the item's kind flags is set. Every other code stops the queue, including -128 (a cancel: the worker also sets the abort bit `0x40` of the queue state) and -53 (which is also turned into `0x235c` or `0x235d`). The names of these codes were not resolved. Before each file `0x1403692e4` runs a check whose non-zero result stops the queue too; what it tests was not read.
- **The phone sends `FileError`.** The host only logs it (chapter 02, section 14.2).
- **The session fails, times out or is cancelled.** The host sends `SyncFailed` with a mapped reason (`0x14046cd0c`, `0x14046cdf4`) and reports the error code (`0x1404991c0`). The pending arrays stay as they are. The writing fiber zeroes the written count at its end (`0x14046937c` to `0x140469391`), so the next sync's session would resend the whole pending array.
- **No follow-up inside a sync.** No code starts a second session or re-plans after a failure. The `cmp r14d,0x468` in the master (`0x1405711a6`) belongs to an error report, not to a retry.

If the phone applied a session but the host never saw it succeed, the next `RequestingSync` finds the anchors different and takes Reset (section 10). The host half is CONFIRMED in the code of 1.1540.24088.0: the host's last anchor changes only in the commit routine (`0x14046cf78`), which runs when state 6 or 7 is reached after `FinishedSyncingMetadata`, and the selector (`0x14046d034`) compares that value with the phone's. The phone half, that it stores the anchor of the message when its import commits, is chapter 02, section 14.5 (CONFIRMED in the code of iOS 27.2). The whole scenario, a phone that applied a session while the host saw a failure, was not exercised, so it stays INFERRED.

## 10. Reset is not a clear

CONFIRMED. There is no operation that clears the library. The selector `0x14046cf0c` compares the host's last anchor with the device's (`[struct+0x14]` and `[struct+0x1c]`). If they match, it picks Delta. If they differ, it picks Reset (`SyncTypes` Media 2) and calls `0x140469a28`, which removes every pending operation except `upload_track`. While a dataclass is in Reset the change handler ignores library notifications (`cmp [struct+0x20],2` at `0x14046a46d`).

At write time `0x1404685b0` calls `0x14046823c`, which replaces the array with a fresh list built from the host's copy of the device library. The list holds album and artist inserts (only below device word `0x800`), then one `insert_track` per track (skipping `[track+0xc5] & 4`), then `insert_playlist`, with `update_db_info` first. No removals are sent. The reset reference session, Apple's reset of this phone, had exactly this shape: `update_db_info`, 399 `insert_track` and one `insert_playlist`.

The sync pass stops with "not syncing because library is empty" (error `0x458`, `0x140565c4f`) when the selected source library has no tracks. That stops the track stage only. `SynchronizeDevice` treats the error as success (`0x140570c72` in 1.6.4.94) and the session still ends with `FinishedSyncingMetadata`. An earlier version of this section concluded that a sync cannot empty the phone. That is wrong for a Reset, for two reasons.

- **On the phone, a Reset removes what the host does not send again.** The import remembers every track, playlist, album and album artist that has a host-sync identity (`sync_id != 0`), and after the import removes those the host did not re-send (chapter 05, section 5). Items with no host-sync identity, such as purchases and cloud items, stay.
- **The host's copy of the device library can be empty.** It is rebuilt at each attach from the phone's `iTunesCDB`. With no such file the copy holds one new library playlist and no track, and the host's last anchor is 1 (chapter 10, section 5.3). If the phone then reports another anchor, the Reset list is `update_db_info` plus that playlist, and the phone removes every host-synced track. Chapter 10, section 9 describes when Apple's host reaches this.

`EraseDevice` and `AMSEraseDevice` belong to the whole-device restore path, not to Music sync.

## 11. Wi-Fi and USB

CONFIRMED. No branch in the master, the writing fiber, the manifest worker, the copy fiber or the `CopyFiles` worker depends on the interface. The differences are around the session:

- The sync-allowed check (`0x140492c80`) refuses to sync "via Wi-Fi because host is running on battery power".
- During a Wi-Fi sync the host sends the ATC `PowerAssertion` (`0x140557d8d`) and holds a wireless-sync power assertion.
- Interface switches (`0x14048e83c`, `0x14048e924`) swap the device's interface.

The AFC connection count and request sizes are in chapter 03, section 7.

## 12. Comparison with `rustunes`

Facts only. Chapter 07 gives the reasons behind the tool's choices.

| Aspect | Apple's host | `rustunes` |
| --- | --- | --- |
| Sessions for one sync of N additions and M removals | One | With batch size B (`--batch-size`, 1 to 499, default 499): `floor(M/B)` full removal sessions, then `ceil((M mod B + N)/B)` insert sessions, the first of which also removes the `M mod B` left before its additions. An insert batch holds at most 100 converted FLACs, fewer when their conversions would not fit in `TMPDIR`. At B = 1 each new ALAC goes through the single-insert session and each MP3 or converted FLAC in an insert batch of its own. Updates to tracks already on the phone go in metadata sessions of their own, as many as the phone's group rules need (chapter 07, section 4.7) |
| Anchor steps | One | One per session |
| Additions and removals | One array: removals, additions, playlists, with the metadata updates of matched tracks flushed at the end of the sync pass (section 6) | Removals first: full removal sessions alone, then the rest of the removals and the first additions in one session. A removal of a track in an ordinary playlist stays in a removal session |
| Operations per file | At most 500, several files in one session | One file per session, at most 500 operations with `update_db_info`: `--batch-size` counts operations, at most 499, and a metadata session holds at most 499 `update_track` |
| Check between batches | None. Trusts its saved copy of the phone's library and the anchors | Reads the phone's catalogue after every session and verifies it before the next |
| Concurrent uploads | One file at a time | One file at a time, with pipelined stats (chapter 03, section 10.3) |
| Conversion | During the session, up to N threads working ahead of the upload | FLAC to ALAC on up to three threads (processors but one) in member order: a batch's before its session starts, and the next batch's while that session runs (chapter 07, section 9.5). 16 FLACs in one batch took 16.5 s from the first conversion to the session |
| Removed files | Left to the phone | Left to the phone |
| Group removal operations | Never sent for this phone | Never sent (chapter 05 found them ignored) |
| Failure inside a session | `FileError` for that file and the session goes on. `SyncFailed` keeps pending operations for the next sync | Journal states and resume (chapter 07) |

What is known about the phone's side of larger sessions comes from Linux sessions only. Removal sessions of 4 to 499 and insert sessions of up to 499 with covers were applied as expected, each with one anchor step (chapter 05), and Apple's reset reference session put 399 inserts into one session. Sessions of removals followed by insertions were applied as one, with one anchor step: probes of up to 18 removals and 2 insertions, then the tool's own syncs of 5 and 2, and of 249 removals and 250 covered insertions in one 500-operation file (chapter 05, section 5). After a 200-track insert session the phone gave every prior track new sort-key orders, in the same relative order. No session of any kind has staged more than 500 operations, so the phone's handling of a multi-file session is untested.

## 13. Open questions

1. What the phone does with a session of more than one operation file when it runs. Its code reads the files in name order inside one import session and one transaction (section 5), but no session, Apple's or Linux's, has staged more than 500 operations, so this was never exercised. Needs a phone run with more than 500 operations.
2. Whether the phone ever sends two `AssetManifest` messages in one session. The host appends a later manifest to an active queue (section 8.1), but every capture shows one. The phone's code decides this and was not read for this chapter.
3. Where the artwork part of an audio-plus-artwork asset lands among artwork-only entries, and so when that asset's `FileComplete` goes out. The queue rule is known (section 8.3). The outcome depends on whether the copy fiber has queued the artwork-only entries before the first audio file ends, which is run-time timing.
4. Whether a second write round happens inside one session in practice, and how the phone treats the repeated `Sync_00000000.plist` (section 5). The code shows that a second round replaces the first file. Whether library changes arrive during a write is a run-time matter, and the phone's reaction needs a phone run.
5. Who calls the two AFC remove wrappers (`0x1405aa7c4`, `0x1405acdf0` in 1.1540.24088.0), and whether Music sync can reach them. They are entries of a table of AFC file operations; the callers go through the table (section 7).
6. Why the delta reference session waited 6.5 s between writing the operation file's sidecar and sending `FinishedSyncingMetadata`. The writing fiber does two things in that gap (section 9): the AirFair keybag exchange, when `Keybag` is in the request, and the sum of the bytes to copy. Neither is shown to take that long. It is a timing that needs a run.
7. What the bits of the flag byte at `[track+0xc5]` mean (section 7), and what the pre-file check `0x1403692e4` tests (section 9).
8. The whole path of a phone that applied a session while the host saw a failure (section 9). Each half is in code; the scenario was not exercised.

## 14. Evidence

Phone: iPhone17,2, iOS 27.0.1, build 24A446.

### 14.1 Static analysis

Disassembly (objdump), string extraction, a `.pdata` function-boundary parser and a shape-hash map between builds, with no code executed. The binaries are those of chapter 03, section 13.3:

| Binary | Version | SHA-256 |
| --- | --- | --- |
| AMPDevicesAgent.exe | 1.6.4.90 (Apple Devices 1.1540.23042.0) | `ad957f32107b7177969b3cb11b91e3922d27e622b53f9240b65cb457522111f9` |
| AirTrafficHost.dll | 4025.400.1.5 (1.1540.23042.0) | `0d38b01c21d57a9f3ca32c15d4b2b8aa0557d43a724b4745f1fb122322f4eecd` |
| AMPDevicesAgent.exe | 1.6.4.94 (1.1540.24088.0) | `f5e0f2115283e8719df383baf59d9b8a6f5a2ec39e566fbe802357f2d11e6fa9` |

Re-read in decompiled C of 1.1540.24088.0: the claims marked CONFIRMED in the code of that build in sections 3 to 13. They are: the two stages before the sync pass (section 4), the writer and the device word (section 5), the transaction around the sync pass and the place of the metadata updates (section 6), the host's inbound command table and the flag bits (section 7), the queue ranks, the artwork placement rule and the conversion pool (section 8), the wait loops, the Ping timer, the error table of the copy worker and the commit of the anchors (section 9). The message-send path of `AirTrafficHost.dll` was read for `Ping`, `FileComplete` and `FinishedSyncingMetadata`: each builds its message and calls `ATHostMessageLinkSendMessage` (RVA `0x33670`), which queues it with `dispatch_async_f` and returns. A claim about the phone's code in this chapter rests on chapter 02, which read the phone.

Re-checked after the analysis:

- the single `ATHostConnectionSendSyncRequest` call site, `0x14046d37e`;
- the `0x700` comparison and the `0x1f4` chunk loop in `0x140466bc4`;
- the call to the delete step at `0x140568297`;
- the deadline helper `0x14046cbb4`, together with the doubles 0.0, -1.0, 0.05, 15.0, 120.0 and `DBL_MAX`;
- the log strings quoted in sections 4 to 9.

### 14.2 Apple reference sessions

Captured with Apple Devices 1.1540.23042.0 in a Windows virtual machine, at the application level (chapter 02, section 19.2):

- **Reset reference session.** A Reset with 401 operations in one file and one session, a 54-entry manifest, and the completion order quoted in section 8.1. The collector's event cap cut the capture off before the session ended.
- **Delta reference session.** A Delta with 402 operations in one file named `Sync_00000000.plist`, revision 10. The event cap was reached before the manifest.

Neither session contains a removal, and neither shows the whole upload phase.

### 14.3 Build 1.1540.24088.0

Each function maps by shape hash to a unique match with the same instruction count. The small constants of the 18 functions checked are identical between builds.

| Role | 1.1540.23042.0 | 1.1540.24088.0 |
| --- | --- | --- |
| Sync master `SynchronizeDevice` | `0x14056fc74` | `0x14056fdb0` |
| Sync fiber starter | `0x1405712cc` | `0x140571408` |
| Sync pass | `0x14056577c` | `0x1405658b8` |
| Delete marked tracks | `0x140564b08` | `0x140564c34` |
| Track delete helper | `0x140564a68` | `0x140564b94` |
| Request sync | `0x14046cfec` | `0x14046d114` |
| Delta or Reset selector | `0x14046cf0c` | `0x14046d034` |
| Writing fiber | `0x140468e94` | `0x140468fbc` |
| File-set writer (500 per file) | `0x140466bc4` | `0x140466ce8` |
| Per-file writer | `0x1404666f0` | `0x140466814` |
| `update_db_info` insertion | `0x140468654` | `0x14046877c` |
| Reset array builder | `0x14046823c` | `0x140468364` |
| Change handler | `0x140469b04` | `0x140469c2c` |
| `FinishedSyncingMetadata` and wait | `0x14046d73c` | `0x14046d864` |
| Commit | `0x14046ce50` | `0x14046cf78` |
| `SyncFailed` and cancel | `0x14046cd0c` | `0x14046ce34` |
| Manifest worker | `0x14045ef4c` | `0x14045f070` |
| Sort comparator | `0x14045d9e8` | `0x14045db0c` |
| Copy fiber | `0x14045ddc0` | `0x14045dee4` |
| Track handler | `0x14045bc30` | `0x14045bd54` |
| `FileComplete` gate | `0x140456fe8` | `0x14045710c` |
| Completion callback | `0x14045b414` | `0x14045b538` (same calls, different register allocation) |
| Ping timer callback | `0x14045e82c` | `0x14045e950` |
| `CopyFiles` worker | `0x140228904` | `0x14022887c` |
| Lookahead pump and task creator | `0x14022540c`, `0x1402255e8` | `0x140225384`, `0x140225560` |

Spot checks in 1.1540.24088.0:

- `mov eax,0x700` and `cmp WORD PTR [rbp+0x64],ax` at `0x140466d1a`;
- `mov r14d,0x1f4` at `0x140466d43`;
- the `0x800` gate at `0x1404684aa`;
- the delete call at `0x1405683d3`;
- the anchor comparison at `0x14046d055`;
- the 15.0 s Ping constant at `0x140a0f210`.

Functions of 1.1540.24088.0 that the re-read added, with their roles. Their 1.1540.23042.0 addresses were not looked up.

| Role | 1.1540.24088.0 |
| --- | --- |
| Change transaction opener, closer, flush | `0x140366a00`, `0x14036717c`, `0x140366c34` |
| Track-field marking routine; `mtri` poster | `0x140390a08`; `0x140390d20` |
| Backup stage; backup thread | `0x14056e624`; `0x14056e1f4` |
| Second stage thread; crash-report copy | `0x14056ea1c`; `0x14056d66c` |
| Ping timer starter; Ping handler | `0x14045ea5c`; `0x1404614c4` |
| Inbound command table builder | `0x1404614e0` |
| Version packer; device-record loader; record builder | `0x14051c64c`; `0x14051c964`; `0x14051f380` |
| Queue rank function; queue-add routine | `0x1402232c0`; `0x14022a4d0` |
| Ancillary-part queuer (artwork, lyrics, Genius) | `0x14045ab04` |
| Pending mask of the writing fiber; Keybag step | `0x14046674c`; `0x14046785c` |
