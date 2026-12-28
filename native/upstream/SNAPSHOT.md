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
   Round 3 also bumps `Microsoft.Extensions.DependencyInjection`/`.Abstractions` to 10.0.16 and
   `Serilog` to 4.4.2 (AOT-annotated releases) — see patch 0006.
2. `VersionStub.cs` (new): upstream generates `GitVersionInformation` with the `GitVersion.MsBuild`
   package. The snapshot drops that build-time dependency; only
   `GitVersionInformation.FullSemVer` is used, by `FlvTagFileWriter`.
3. `../Directory.Build.props` (new): a trimmed derivative of upstream's repo-root props. It keeps
   `LangVersion 11.0`, `Nullable enable`, and the upstream `Authors`/`Company`/`Copyright` metadata;
   `GitVersion.MsBuild`, analyzer references and `BannedSymbols.txt` are intentionally not vendored.
4. `Pipeline/IProcessingPipelineBuilderExtensions.cs` (round 3): the default rule helpers construct
   the built-in rules explicitly instead of calling `ActivatorUtilities.GetServiceOrCreateInstance<T>`
   (reflection-based); `AddRule<T>()` keeps that path for external callers and annotates `T` with
   `DynamicallyAccessedMemberTypes.PublicConstructors`. Patch 0008.
5. `Amf/ScriptTagBody.cs` (round 3): JSON conversion no longer uses Newtonsoft.Json/JsonSubTypes
   reflection; it uses `System.Text.Json`'s `Utf8JsonWriter`/`JsonDocument` only. This path is
   reachable during recording (duplicate `onMetaData` and non-`onMetaData` script tags build
   diagnostic messages in `HandleNewScriptRule`). Tagged `{"Type","Value"}` shape is kept; nesting
   is capped at 64. Patch 0009.
6. `Xml/XmlFlvFile.cs` (round 3): annotated `[RequiresUnreferencedCode]` /
   `[RequiresDynamicCode]`; XML export/import is not reachable from the engine and the serializer
   type is trimmed from NativeAOT builds. Patch 0010.

No other Flv source file was edited. The round-3 changes above are covered by patches
0006/0008/0009/0010; `patches/MANIFEST.md` remains authoritative.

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
human summary; **`patches/MANIFEST.md` and the `.patch` files are authoritative** for round 3:

| File | Change | Why |
|---|---|---|
| `DownloaderFactory.cs` | removed unused `using BililiveRecorder.Core.Config.V3;`; round 3: construct `Downloader` explicitly with the scope's `ILogger` instead of `ActivatorUtilities.CreateInstance<Downloader>` (scope disposed if construction throws) | config namespace is not vendored; `ActivatorUtilities` is reflection-based and not trim/NativeAOT-safe |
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
| `Downloader.cs` | round 1+2: `ForContext<Downloader>`; parameterless session-ended args; `Dispose` requests stop of an in-flight record task; round 3: construct `DownloaderRecordTask` explicitly from the scope's `ILogger`/`IProcessingPipelineBuilder`/reader+writer factories instead of `ActivatorUtilities.CreateFactory(typeof(DownloaderRecordTask), ...)` | downloader-only extraction; safe disposal; remove the reflection factory that ILCompiler cannot make trim/NativeAOT-safe |

These are functionally necessary for the requested callbacks; they should be offered upstream (or
carried as a small patch set if the fork is not maintained). The round-2 hardening patches are
`patches/0001-IDownloader-connect-timeout.patch`, `patches/0003-Downloader-logger-eventargs-dispose.patch` and
`patches/0004-DownloaderRecordTask-lifecycle-cancel-events.patch`. Round 3 adds
`patches/0008-Flv-AOT-safe-pipeline-rules.patch`, `0009-Flv-AOT-safe-script-json.patch` and
`0010-Flv-guard-XmlSerializer.patch` (and extends 0002/0003/0006). Packages/licenses are inventoried
in `DEPENDENCIES.md`.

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
3. Update `-ExpectedCommit` in `scripts/generate-upstream-patches.ps1` (the generator refuses to run
   on any other HEAD; pass the new pin only when intentionally moving the snapshot). Record the new
   commit/branch/date in this file and in `PHASE0.md`.
4. Run `native/scripts/run-phase0.ps1`; require all harness/ABI/ffprobe/C-host checks to pass.
   Re-run the ILCompiler probe (`PHASE0.md` §16.1) and require zero IL/AOT warnings; on a machine
   with MSVC run `scripts/build-engine.ps1 -Mode Aot -FailOnAotWarnings` and
   `scripts/verify-aot-host.ps1`.
5. Re-check the Flv/ Core API diff manually — the engine links against internal Core types
   (`Downloader`, `DownloaderRecordTask`, factories), so upstream signature changes are breaking.

The CI guard is `.github/workflows/native.yml` (`upstream-patch-set` job): it fetches the pinned
fork commit, re-runs the generator and fails on `git diff` drift under `native/upstream/patches`.
The same workflow builds the NativeAOT library on `windows-latest`, runs the managed harness +
ffprobe validation + a C-host AOT proof, and builds/validates the bundled hostfxr layout.

Upstream movement is detected by `.github/workflows/upstream-watch.yml` (weekly schedule and
manual dispatch). It compares this pinned commit with the fork's `mod` head and the newest stable
mesio release with `tools.lock.json`, then opens or updates one tracking issue. It never changes
the pins or the vendored sources; when the pins catch up, it closes the issue again.

License note: BililiveRecorder (both fork and official) is GPL v3; BiliLiveLoom's own `LICENSE` is
also GPL v3. Redistribution of BiliLiveLoom with this engine therefore needs to satisfy GPL v3 for
the combined work (source availability, notices, etc.). This is a project-level compliance matter,
not legal advice.
