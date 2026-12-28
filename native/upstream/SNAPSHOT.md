# Vendored upstream snapshot

| Field | Value |
|---|---|
| Upstream repo | https://github.com/kira1928/BililiveRecorder (fork) |
| Branch | `mod` |
| Commit | `952a7da9c1004482696062672c7f9c745cf7ebf4` ("revert unexpected webui change", 2026-01-18) |
| License | GNU GPL v3 (see `LICENSE-BililiveRecorder`, copied from the upstream repo root) |
| Authoritative patch set | `patches/*.patch` + `patches/MANIFEST.md` (generated and `git apply`-verified by `../scripts/generate-upstream-patches.ps1`) |
| Official upstream for comparison | https://github.com/BililiveRecorder/BililiveRecorder at `a27640a33bcc35e09c76111c14e1d3627805e483` — **does not contain the `downloader` engine** |

The generic FLV downloader (`IDownloader` / `Downloader` / `DownloaderRecordTask`) exists only in
the kira1928 fork's `mod` branch. Official BililiveRecorder has no downloader command. Therefore the
snapshot tracks the fork, not the official repository.

## What was copied

### `BililiveRecorder.Flv/` — complete project

All 82 source/project files of `BililiveRecorder.Flv` at the pinned commit, minus `bin/`/`obj/`.

Changes to the snapshot:

1. `BililiveRecorder.Flv.csproj`: `<TargetFramework>netstandard2.0</TargetFramework>` →
   `<TargetFramework>net10.0</TargetFramework>`. Upstream's `netstandard2.0` target is rejected by
   NativeAOT (NETSDK1207). Retarget to `net8.0` instead if the production host runs .NET 8.
2. `VersionStub.cs` (new): upstream generates `GitVersionInformation` with the `GitVersion.MsBuild`
   package. The snapshot drops that build-time dependency; only
   `GitVersionInformation.FullSemVer` is used, by `FlvTagFileWriter`.
3. `../Directory.Build.props` (new): a trimmed derivative of upstream's repo-root props. It keeps
   `LangVersion 11.0`, `Nullable enable`, and the upstream `Authors`/`Company`/`Copyright` metadata;
   `GitVersion.MsBuild`, analyzer references and `BannedSymbols.txt` are intentionally not vendored.

No other Flv source file was edited.

### `BililiveRecorder.Downloader/` — trimmed subset of `BililiveRecorder.Core`

Copied files (24, re-linked into the engine assembly at build time):

```
IDownloader.cs  IDownloaderFactory.cs  DownloaderFactory.cs  Downloader.cs
LoggingContext.cs  RoomStats.cs
ProcessingRules/SplitRule.cs  ProcessingRules/StatsRule.cs
Recording/DownloaderRecordTask.cs  Recording/IRecordTask.cs
Recording/IFlvTagReaderFactory.cs  Recording/ITagGroupReaderFactory.cs
Recording/IFlvProcessingContextWriterFactory.cs  Recording/FlvTagReaderFactory.cs
Recording/TagGroupReaderFactory.cs  Recording/FlvProcessingContextWriterWithFileWriterFactory.cs
Event/RecordEventArgsBase.cs  Event/IRecordSessionEventArgs.cs  Event/RecordFileOpeningEventArgs.cs
Event/RecordFileClosedEventArgs.cs  Event/RecordSessionStartedEventArgs.cs
Event/RecordSessionEndedEventArgs.cs  Event/IOStatsEventArgs.cs  Event/RecordingStatsEventArgs.cs
```

Everything else in Core (Room, API client, danmaku, config, scripting/Jint, templating, webhooks,
`RecyclableMemoryStreamProvider`, `StandardRecordTask`, `RawDataRecordTask`, ...) is **not** copied.
`BililiveRecorder.Web`, `.Cli`, `.ToolBox`, `.WPF` are not copied at all.

Changes to the copied Core files (all are GPL v3 snapshots, not pristine upstream). The table is a
human summary; **`patches/MANIFEST.md` and the `.patch` files are authoritative** for round 2:

| File | Change | Why |
|---|---|---|
| `DownloaderFactory.cs` | removed unused `using BililiveRecorder.Core.Config.V3;` | config namespace is not vendored |
| `Downloader.cs` | `ForContext<Room>()` → `ForContext<Downloader>()` | `Room` is not vendored |
| `Downloader.cs` | `new RecordSessionEndedEventArgs(null!)` → `new RecordSessionEndedEventArgs()` | event args no longer need `IRoom` |
| `Event/RecordEventArgsBase.cs` | constructor now parameterless; room-derived fields keep defaults | downloader-only engine has no `IRoom`/`RoomConfig` |
| `Event/RecordFileOpeningEventArgs.cs`, `RecordFileClosedEventArgs.cs`, `RecordSessionStartedEventArgs.cs`, `RecordSessionEndedEventArgs.cs` | constructors parameterless; removed `using ...SimpleWebhook` (only used by XML doc `<see>`) | same. (`IRecordSessionEventArgs.cs` was copied unchanged.) |
| `Recording/DownloaderRecordTask.cs` | `SessionId` now returns a generated Guid (upstream threw `NotImplementedException`) | upstream's `Downloader.RecordTask_RecordSessionEnded` read `SessionId`, so the session-end path threw |
| `Recording/DownloaderRecordTask.cs` | `WriterTargetProvider.CreateOutputStream` raises `RecordFileOpening` with the real part path and returns the event args as writer state | upstream never raised `RecordFileOpening` |
| `Recording/DownloaderRecordTask.cs` | `writer.FileClosed` is wired to raise `RecordFileClosed` (upstream block was commented out) | host needs actual part path + size on close |
| `Recording/DownloaderRecordTask.cs` | `OnRecordSessionEnded(EventArgs.Empty)` is called in `RecordingLoopAsync.finally` (upstream line was commented out) | lets `Downloader` clear `recordTask` and raise `RecordSessionEnded`; otherwise `StartRecord`'s task/`recordTask` state leaks |
| `Recording/DownloaderRecordTask.cs` | round 2: `GetStreamAsync` receives the session `CancellationToken` and uses `DownloaderConfig.ConnectTimeoutMs`; `SendAsync` / `ReadAsStreamAsync` observe the token; non-200 responses are disposed; `HttpClient`, timer and CTS are disposed in `StartAsync`'s `finally`; a late `RequestStop` is a safe no-op | Stop must win during DNS/TCP/TLS connect and response-header wait; configurable timeout; avoid HttpClient/timer/CTS leaks on every exit path |
| `IDownloader.cs` | round 2: `DownloaderConfig.ConnectTimeoutMs` added (last optional constructor parameter, default 10000 ms; 0/negative = infinite) | configurable connect/response-header timeout |
| `Downloader.cs` | round 1+2: `ForContext<Downloader>`; parameterless session-ended args; `Dispose` requests stop of an in-flight record task | downloader-only extraction; safe disposal |

These are functionally necessary for the requested callbacks; they should be offered upstream (or
carried as a small patch set if the fork is not maintained). The round-2 hardening patches are
`patches/0001-IDownloader-connect-timeout.patch`, `0003-Downloader-logger-eventargs-dispose.patch` and
`0004-DownloaderRecordTask-lifecycle-cancel-events.patch`.

## Update procedure

1. Pick a new fork commit (ideally one that still compiles against the same .NET SDK).
2. From a clean checkout of that commit:
   - copy `BililiveRecorder.Flv/**` (excluding `bin/`, `obj/`) over `native/upstream/BililiveRecorder.Flv/`;
   - recopy the 24 listed Core files over `native/upstream/BililiveRecorder.Downloader/`;
   - apply `patches/*.patch` in numeric order with `git apply -p1` (against the upstream paths), or
     regenerate/rebase the patch files and run `scripts/generate-upstream-patches.ps1` to refresh
     `patches/MANIFEST.md` and verify every patch against the pinned checkout;
   - re-apply any patch hunks that no longer apply (all modifications are marked `BiliLiveLoom patch`
     in the vendored sources);
   - copy the upstream `LICENSE` to `native/upstream/LICENSE-BililiveRecorder`.
3. Record the new commit/branch/date in this file and in `PHASE0.md`.
4. Run `native/scripts/run-phase0.ps1`; require all harness checks to pass.
5. Re-check the Flv/ Core API diff manually — the engine links against internal Core types
   (`Downloader`, `DownloaderRecordTask`, factories), so upstream signature changes are breaking.

Suggested CI guard for the future: regenerate `patches/MANIFEST.md` and verify the patch set applies
to the pinned upstream commit in CI, and diff the vendored tree against upstream so files cannot drift
outside the patch list.

License note: BililiveRecorder (both fork and official) is GPL v3; BiliLiveLoom's own `LICENSE` is
also GPL v3. Redistribution of BiliLiveLoom with this engine therefore needs to satisfy GPL v3 for
the combined work (source availability, notices, etc.). This is a project-level compliance matter,
not legal advice.
