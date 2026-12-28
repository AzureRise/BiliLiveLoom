# Phase 0 — in-process FLV engine feasibility spike

Date: 2026-12-28. Scope: prototype only; the original spike added only `native/` and no Rust/Tauri/desktop
files or docs outside it. Later rounds are in §15 and §16; the Rust host integration was done separately
by the lead (it consumes the ABI documented here).

## 1. Verdict

**In-process embedding is feasible and the core behaviour is proven on this machine** — with the .NET
runtime hosted in-process (hostfxr), not as a CLI.

* A trimmed copy of the kira1928 BililiveRecorder `downloader` engine (only the downloader/flv-fix files;
  no room polling, API, danmaku, scripting, config, Web/Kestrel, CLI or ToolBox) builds as a normal
  .NET library against the private .NET 10 SDK and records from a local HTTP-FLV URL in-process.
* **Round 2 update (see §15):** the hardened ABI is **version 2** (`BililiveFlvEngine/blf_engine.h`).
  The managed + ABI harness now passes **122/122 checks** and all **30** FLV outputs pass `ffprobe` and a
  complete `ffmpeg -f null -` decode. (The original spike was 54/54 checks and 20 outputs.)
  The round-2 work adds handle/refcount-style lifetime safety, Stop/release during connect, configurable
  connect timeout, leak fixes, output-base validation, an empty-part flag policy, bounded repair comments,
  and tracked upstream patch files. Real part paths/sizes in events, graceful stop, time and size
  segmentation, manual cut, error callback and repair of clean/damaged/truncated FLV remain covered.
* **Round 3 update (see §16):** the ABI stays **version 2** (the Rust host pins 2) with additive
  event fields; the harness now passes **203/203 checks** and all **38/38** FLV outputs pass ffprobe +
  full decode. The reachable reflection paths are removed or guarded and an ILCompiler probe (up to
  the link step) reports **0 IL/AOT warnings**; the upstream patch set is 10 patches. NativeAOT is
  **still not linked or run on this machine** (no MSVC) — the new Windows CI workflow is the pending
  proof. A local bundled-runtime layout (`dist/engine/win-x64/hostfxr`, 212 files, 78.8 MiB) loads and
  records with no installed .NET runtime, through the C host.
* A plain native **C host** loads the same engine DLL through **hostfxr**, calls the native ABI, and both
  repairs and records in-process (C host exit 0). With ABI v2 it also verifies version=2, stop/cut are
  no-ops after completion with no further callbacks, release frees the handle, and a second release/stale
  stop are rejected.
* **NativeAOT shared library could not be produced here**: it fails at the link step because this machine
  has no MSVC linker / C++ Build Tools. Restore and IL compilation succeed. See §6 for the exact error,
  prerequisites and remaining AOT risks.
* Hostfxr fallback needs a .NET runtime present. A self-contained publish was built (78.5 MiB) but
  `hostfxr_initialize_for_runtime_config` **rejects self-contained components** ("Initialization for
  self-contained components is not supported", 0x80008093). So "fallback" means *installed runtime* or
  *a bundled runtime in standard `DOTNET_ROOT` layout* (validated by the lead, see §13), unless NativeAOT is completed.
* Both BililiveRecorder and BiliLiveLoom itself are GPL v3, so the license is compatible; GPL v3
  redistribution obligations apply to the combined work.

**Recommendation for phase 1:** keep the native ABI/facade; the Rust host can use the bundled-runtime
hostfxr layout today or the AOT shared library once the CI job proves it. Install VS Build Tools C++
(or use the CI machine with it) to link and run NativeAOT before promising a single-DLL deliverable.
NativeAOT is the single-DLL, runtime-free route; its reflection/trim work is now done and the
ILCompiler warning probe is clean, but the first real link+run is still pending.

> Upstream note: the `downloader` engine exists **only in the kira1928 fork** (`mod` branch, pinned commit
> `952a7da9c1004482696062672c7f9c745cf7ebf4`). Official BililiveRecorder (`a27640a3…`) has no downloader.
> Several upstream fork bugs had to be patched to get the required callbacks (§4.4, full manifest in
> `upstream/SNAPSHOT.md`). Treat the fork as the update source and consider upstreaming the patches.

## 2. What was built

```
native/
  PHASE0.md                        this report
  BililiveFlvEngine/               engine facade + native ABI (net10.0 class library)
    Engine.cs                      RecordingOptions, EngineEvent, FlvRecording
    FlvFixer.cs                    FLV repair pipeline (file -> file)
    FlvFileProbe.cs                detects parts with no media frames (HasMedia flag)
    NativeEngineRegistry.cs        handle registry, lifetime/closing/in-flight state machine (ABI v2)
    EngineNative.cs                [UnmanagedCallersOnly] C ABI exports (version 2)
    blf_engine.h                   public C ABI + lifetime/calling-convention contract
    EngineJsonContext.cs           System.Text.Json source-generated context
  BililiveFlvEngine.Harness/       console harness (HTTP-FLV server, managed scenarios, AbiTests.cs)
  hostfxr-harness/hostfxr_host.c   native C hostfxr proof (repair + recording)
  upstream/
    BililiveRecorder.Flv/          vendored Flv project (all files; 2 patched/new files + csproj retarget)
    BililiveRecorder.Downloader/   24 files trimmed from BililiveRecorder.Core
    Directory.Build.props          trimmed upstream props incl. attribution
    LICENSE-BililiveRecorder       upstream GPL v3 text
    NOTICE.md                      attribution / GPL note
    patches/*.patch, MANIFEST.md   tracked upstream-content patches (round 2), git-apply verified
    SNAPSHOT.md                    provenance, patch list, update procedure
  fixtures/tiny.flv, sample20s.flv generated here with ffmpeg (no third-party fixture)
  scripts/run-phase0.ps1           full reproduction (build -> harness -> ffprobe -> hostfxr C host)
  scripts/generate-upstream-patches.ps1  regenerates/verifies patches/*.patch + MANIFEST.md
  artifacts/                       logs + generated FLVs from the last run (git-ignored)
```

Engine assembly = facade + trimmed downloader files + project reference to the vendored Flv assembly. The
Core project is **not** referenced as a project; only the 24 files listed in `SNAPSHOT.md` are compiled.

## 3. Runner / environment

* Windows x64 (OS build 10.0.26300), only Windows PowerShell 5.1 available (use `-ExecutionPolicy Bypass`).
* Private SDK: `D:\Documents\deepseek-harness\default-workspace\.dev-toolchains\dotnet-sdk\dotnet.exe`
  — .NET SDK **10.0.405** (MSBuild 18.9.25), runtime **10.0.16**.
* NuGet packages restored from nuget.org into the private cache
  `…\default-workspace\.dev-toolchains\tmp\nuget-packages` (network available).
* No MSVC `cl.exe`/`link.exe`, no vswhere, no `Windows Kits\10\bin`. Available native toolchain:
  MinGW-w64 gcc 16.2.0 (msys2) + Rust stable gnu — used only for the phase-0 C host, not for NativeAOT.
* No ffmpeg on PATH; used `…\.dev-toolchains\ffmpeg-bundled\ffmpeg.exe` / `ffprobe.exe` (n7.1.1).

Reproduce everything:

```powershell
cd D:\Documents\deepseek-harness\default-workspace\BiliLiveLoom\native
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\run-phase0.ps1
# -> 54/54 harness checks, 20/20 FLV validation, hostfxr C host exit 0, "PHASE-0 REPRODUCTION OK"
```

Script sets `PATH`, `DOTNET_CLI_HOME`, `NUGET_PACKAGES`, builds, runs the harness with `fixtures/` and
`artifacts/phase0`, validates every FLV with ffprobe + full decode, compiles and runs the C host. Switches
`-SkipHostFxr`, `-SkipFfprobe` exist. No network port is left listening by the harness (ephemeral loopback
port, server disposed per test).

## 4. Upstream APIs used and behaviour observed

### 4.1 Downloader API (BililiveRecorder.Core, kira fork)

Public surface (`IDownloader.cs`), used through DI because `Downloader`/`DownloaderFactory` are `internal`:

```csharp
public interface IDownloader : IDisposable {
    DownloaderConfig DownloaderConfig { get; }
    Task StartRecord(IServiceProvider sp);   // returns only when the session ENDS
    void StopRecord();                        // cts.Cancel() -> FillPipe/RecordingLoop unwind
    void SplitOutput();                       // SplitRule.SetSplitBeforeFlag()
    event RecordSessionStarted, RecordSessionEnded, RecordFileOpening, RecordFileClosed;
    event IOStats, RecordingStats;
}
public interface IDownloaderFactory { IDownloader CreateDownloader(DownloaderConfig downloaderConfig); }

public DownloaderConfig(string url, string outputPath, string? cookie, IEnumerable<string>? downloadHeaders,
    double? maxSize = null, double? maxDuration = null, bool useSystemProxy = false, string? proxy = null,
    uint timingWatchdogTimeout = 10000, bool splitOnScriptTag = false,
    bool disableSplitOnH264AnnexB = false, bool audioOnly = false);
```

Mapping in the facade / observed semantics:

| DownloaderConfig | Facade (`RecordingOptions`) | Meaning / behaviour |
|---|---|---|
| `Url` | `Url` | Already-resolved FLV URL; the engine does no room resolution/polling |
| `OutputPath` | `OutputBasePath` | **Base file path**, not a directory. Parts are `<dir>\<name>_PART000<ext>`, `_PART001`, … (WriterTargetProvider, `FileMode.Create` → reusing a base overwrites from `_PART000`; host must pick a unique base per session) |
| `Cookie`, `DownloadHeaders` | `Cookie`, `Headers` | Sent on the FLV GET |
| `MaxSize` | `MaxSizeMegabytes` | MiB. Split when `(CurrentFileSize + OutputVideoBytes*1.1 + OutputAudioBytes) / 1048576 > MaxSize`; checked on each `RecordingStats` update |
| `MaxDuration` | `MaxDurationMinutes` | Minutes. Split when `FileMaxTimestamp > MaxDuration * 60000` ms |
| `TimingWatchdogTimeout` | `TimeoutWatchdogMs` | No-data watchdog; cancels the session |
| `UseSystemProxy`, `Proxy`, `SplitOnScriptTag`, `DisableSplitOnH264AnnexB`, `AudioOnly` | same names | Passed through; not exercised in phase 0 |

DI services the downloader needs (the facade registers only these; upstream `AddRecorder()` registers many
more that are not needed): `Serilog.ILogger`; `IProcessingPipelineBuilder` (Flv's `AddFlv()`);
`IMemoryStreamProvider` (`DefaultMemoryStreamProvider` is sufficient; upstream uses a recyclable provider);
`IFlvProcessingContextWriterFactory`, `IFlvTagReaderFactory`, `ITagGroupReaderFactory`
(`FlvProcessingContextWriterWithFileWriterFactory`, `FlvTagReaderFactory`, `TagGroupReaderFactory`);
`IDownloaderFactory` (`DownloaderFactory`). The downloader pipeline is:
`ProcessingPipelineBuilder.ConfigureServices(settings)` + `StatsRule` + `SplitRule` + `AddDefaultRules()` +
`AddRemoveFillerDataRule()` + `AddAudioOnlyRule(AudioOnly)`.

Facade lifecycle: `FlvRecording.Start(options, onEvent)` is non-blocking; `Completion` finishes when
upstream `StartRecord` ends (EOF, stop, watchdog, or error). `Stop()`, `Cut()`, `WaitAsync(timeout)`,
`DisposeAsync()`. Upstream `StartRecord` catches start failures and only logs a warning; the facade maps
Serilog Warning+ to `Error` events, so a failed start ends with `Error` + `stopped` and **no**
`SessionEnded`. The facade catches exceptions thrown by the host callback.

**Correction after review:** callbacks are NOT all on upstream worker threads. `starting` is emitted
synchronously inside `FlvRecording.Start` (before `blf_engine_start` returns its handle), `stopping` is
emitted by whichever thread calls `Stop` (including `release` after completion, which is a lifetime bug),
and progress can arrive before `PartOpened`/`recording`. Rust must use a lock-free/channel callback and
must not call stop/cut/release re-entrantly from a callback.

### 4.2 Event mapping

| Upstream | Facade `EngineEvent` | Notes |
|---|---|---|
| `RecordFileOpening` | `PartOpened` (type 2): `Path` = `FullPath`, `RelativePath`, `SessionId`, `FileOpenTime` | **Not raised by the fork upstream**; our patch emits it *after* the FileStream is created. `RelativePath` is only the file name in the fork's WriterTargetProvider |
| `RecordFileClosed` | `PartClosed` (type 3): `Path`, `FileSize`, `DurationSeconds` (= upstream `Duration`, already seconds), open/close times, `SessionId` | Wiring was commented out upstream; patched. `FileSize` verified equal to on-disk length for every part in every scenario |
| `RecordSessionEnded` | `SessionEnded` (type 6) | Upstream didn't raise it because `OnRecordSessionEnded` was commented out and `SessionId` threw; both patched |
| `RecordingStats` | `Progress` (type 5): `CurrentFileSize`, `TotalOutputBytes`, `TotalInputBytes`, `FileTimestampMs`, `SessionTimestampMs`, output frame/audio counters | Fires once per processed tag group, i.e. roughly once per keyframe interval (not per tag). Not throttled in the facade |
| `IOStats` | — | Available upstream; intentionally not mapped in phase 0 |
| `RecordSessionStarted` | `StateChanged` "recording" synthesized | Upstream fork declares the event but never raises it. Facade emits `StateChanged` starting / recording / stopping / stopped (type 1); state events carry the facade `EngineSessionId`, part/session events carry the upstream `SessionId` |

### 4.3 FLV repair API

`FlvFixer.FixAsync(inputPath, outputBasePath, logger, ct)` follows upstream `ToolBox.Tool.Fix.FixHandler`
but only for plain `.flv` → `.flv` (no XML/GZip/Zip input, no ToolBox/Spectre/CLI):

```
FileStream -> FlvTagPipeReader(PipeReader.Create(input), DefaultMemoryStreamProvider, skipData:false)
  -> TagGroupReader
  -> ProcessingPipelineBuilder().ConfigureServices(ProcessingPipelineSettings)
        .AddDefaultRules().AddRemoveFillerDataRule().Build()
  -> FlvProcessingContextWriter(FlvTagFileWriter(IFlvWriterTargetProvider, ...),
                                allowMissingHeader: true, disableKeyframes: false)
  -> per group: context.Reset; pipeline(context); collect context.Comments; writer.WriteAsync(context);
                dispose tag.BinaryData
```

Outputs are `<outputBase>.fix_p001.flv`, `…p002…` (upstream naming). It always rewrites an FLV, even a
clean input. `context.Comments` → `FixResult.Comments` with `CommentType`, `ActionRequired`. Upstream
`FixHandler` additionally adds `StatsRule` + `FfmpegDetectionRule` purely for its response; omitted here
(add if full CLI parity is wanted). `FixResult` exposes output paths/sizes, action-required/unrepairable and
per-type counts. Native `blf_engine_repair` returns the output count and emits `RepairFinished` (type 7)
with the full `FixResult` JSON in `EngineEvent.Message`.

### 4.4 Upstream defects worked around (all in `upstream/SNAPSHOT.md`)

1. `DownloaderRecordTask.SessionId` threw `NotImplementedException`; `Downloader.RecordTask_RecordSessionEnded`
   reads it, so session end failed. Now returns a generated Guid.
2. `RecordFileOpening` was never raised → patched to emit the real part path as writer state.
3. `writer.FileClosed` wiring was commented out → `RecordFileClosed` never fired; restored.
4. `OnRecordSessionEnded` call was commented out → `Downloader.RecordSessionEnded` never fired and
   `recordTask` stayed non-null; restored.
5. Downloader-only extraction removed the `IRoom`/`RoomConfig` dependency from event args (room-derived
   fields keep defaults); dropped `ForContext<Room>()` and the unused `Config.V3` using.

## 5. Native ABI, hostfxr fallback and hostfxr findings

### 5.1 Managed facade and exported ABI (ABI version 1)

> **Superseded by §15 / `BililiveFlvEngine/blf_engine.h` (ABI v2):** handles are now monotonic
> `uint64_t` ids (never GC handles/pointers), stop/cut/release return status codes, release has
> busy/pending semantics and a registry enforces callback lifetime. The v1 description below is kept
> only as the record of the original spike.

`EngineNative` exports (all `[UnmanagedCallersOnly]`, managed names equal the export names so hostfxr and
NativeAOT use the same identifier):

| Export | Signature (C) | Notes |
|---|---|---|
| `blf_engine_version` | `int (void)` | returns 1 |
| `blf_engine_start` | `int (const char* url, const char* outputBase, const char* optionsJson, cb, void* user, void** outHandle)` | non-blocking; `optionsJson` = camelCase `RecordingOptions` (url/base args override it). Returns 0 or negative; errors are also sent as an Error event |
| `blf_engine_stop` / `blf_engine_cut` | `void (void* handle)` | graceful stop / manual cut |
| `blf_engine_wait` | `int (void* handle, int timeoutMs)` | 0 completed, 1 timeout, <0 invalid |
| `blf_engine_release` | `void (void* handle)` | stop, wait up to 5 s, free handle |
| `blf_engine_repair` | `int (const char* input, const char* outputBase, cb, void* user)` | synchronous; return output count or negative; emits RepairFinished |

Callback: `void (*cb)(int eventType, const char* json, int jsonLen, void* userData)` — UTF-8 JSON, explicit
length (not assumed NUL-terminated), `eventType` = `EngineEvent.Type`. JSON is produced by a
source-generated `JsonSerializerContext` (AOT-friendly). Strings: only url/output/options use UTF-8.

### 5.2 Hostfxr fallback — proven

`BililiveFlvEngine` has `EnableDynamicLoading=true`, so the build output contains
`BililiveFlvEngine.runtimeconfig.json`, `.deps.json` and all dependency DLLs (no `.NET` runtime).

```
gcc -O2 -municode -I<sdk-pack>\runtimes\win-x64\native -lpsapi -lws2_32 \
    -o hostfxr-harness\hostfxr_host.exe hostfxr-harness\hostfxr_host.c
set DOTNET_ROOT=…\.dev-toolchains\dotnet-sdk
hostfxr_host.exe <sdk>\host\fxr\10.0.16 <native>\BililiveFlvEngine\bin\Release\net10.0 \
    <native>\fixtures\tiny.flv <out>\tiny
```

C host sequence: `LoadLibraryW(hostfxr.dll)` → `hostfxr_initialize_for_runtime_config(runtimeconfig)` →
`hostfxr_get_runtime_delegate(hdt_load_assembly_and_get_function_pointer)` →
`load_assembly_and_get_function_pointer(assembly, "BililiveFlvEngine.EngineNative, BililiveFlvEngine",
method, UNMANAGEDCALLERSONLY_METHOD, …)` → call exports. It also embeds a one-shot Winsock HTTP-FLV
server for the recording self-test.

Result (`artifacts/hostfxr-run.log`): exit 0;
`blf_engine_version() = 1`; `blf_engine_repair` returned 1 part and event 7;
`blf_engine_start` returned 0; events received: type 2 PartOpened, type 3 PartClosed with
`fileSize=121949, durationSeconds=2.048`, type 6 SessionEnded, plus states/progress; `blf_engine_wait`
returned 0; `<out>\tiny_record_PART000.flv` exists; peak working set **43.6 MiB** (repair + recording).
`stop`/`cut` exports exist but the C host does not call them; the managed harness covers stop/cut (same
exports share the facade code).

Gotchas found:

* hostfxr resolves `[UnmanagedCallersOnly]` methods by **managed method name**; `EntryPoint` only matters
  for NativeAOT symbols. Fix: managed method names are `blf_engine_*`.
* `hostfxr_initialize_for_runtime_config` does **not** support self-contained components. Our self-contained
  publish (202 files, 82,332,696 bytes = 78.5 MiB, built successfully) fails with
  `Initialization for self-contained components is not supported` (0x80008093). To avoid a prerequisite
  .NET install, a runtime distribution must be bundled in standard `DOTNET_ROOT` layout (`host/fxr/...` +
  `shared/Microsoft.NETCore.App/...`) — not tested — or NativeAOT must be used.

### 5.3 Artifact sizes / memory (measured)

| Item | Value |
|---|---|
| Framework-dependent engine payload (engine DLL + Flv DLL + dependency DLLs + deps/runtimeconfig; 13 files, no .NET runtime) | **1,803,973 bytes ≈ 1.72 MiB** |
| Engine DLL / Flv DLL | ~120 KB / ~123 KB |
| `hostfxr_host.exe` (C proof host) | 342,880 bytes |
| Self-contained publish | 82,332,696 bytes / 202 files (78.5 MiB) — **not usable via `hostfxr_initialize_for_runtime_config`** |
| NativeAOT shared library | not produced (linker missing) |
| Managed harness peak working set (all scenarios, HTTP server + engine) | **61.9–63.6 MiB** (runs); managed heap ~8.8 MiB after run |
| C hostfxr host peak working set (repair + record) | **43.6 MiB** |
| Recorded 2 s fixture | in 8,489 B → out 121,949 B (see metadata spacer below) |

Memory numbers are process-level working sets including the .NET runtime; not a long-run leak test.
NativeAOT sizes/memory could not be measured.

## 6. NativeAOT result

Command (private SDK in PATH, same env as above):

```powershell
dotnet publish .\BililiveFlvEngine\BililiveFlvEngine.csproj -r win-x64 -c Release `
    -p:PublishAot=true -p:NativeLib=Shared -o .\artifacts\aot-publish
```

Outcome (`artifacts/aot-publish.log`), exit 1:

1. First attempt: `error NETSDK1207: 目标框架不支持提前编译` for the vendored Flv project, which was
   `netstandard2.0`-only. **Fix applied in the snapshot:** Flv now targets `net10.0` (target `net8.0` if the
   host runtime is .NET 8).
2. Restore succeeded (downloaded `Microsoft.DotNet.ILCompiler` 10.0.16 + runtime pack). IL compilation ran
   with warnings:
   * `IL2026` / `IL3050`: `Flv/Xml/XmlFlvFile.cs` uses `XmlSerializer` (not on our repair path; trimmable /
     can be excluded, but it is compiled into the assembly).
   * `IL2091`: `AddRule<T>` generic doesn't satisfy `ActivatorUtilities.GetServiceOrCreateInstance<T>`
     constructor annotation — DI reflection under AOT is a real risk.
3. Link step failed:
   `error : Platform linker not found. Ensure you have all the required prerequisites documented at
   https://aka.ms/nativeaot-prerequisites, in particular the Desktop Development for C++ workload in
   Visual Studio. For ARM64 development also install C++ ARM64 build tools.`

Environment check: no `cl.exe`/`link.exe`, no vswhere, no `Windows Kits\10\bin`. MinGW gcc/lld is **not** a
supported substitute for the MSVC linker here. So the failure is environmental, and the linker stage is the
only thing not reached.

**Prerequisites to complete this test elsewhere (VS 2022 x64):** install Visual Studio 2022 or Build Tools
with the **Desktop development with C++** workload, MSVC v143 x64/x86 toolset and a Windows 10/11 SDK;
then rerun the command with a net8.0+ target. No other prerequisite was missing. In addition, before
claiming AOT support, fix the remaining runtime risks: replace the reflection-based DI construction of
`Downloader`/`DownloaderRecordTask` (`ActivatorUtilities.CreateInstance/CreateFactory`) with direct
constructors or add appropriate `DynamicallyAccessedMembers`/`DynamicDependency` annotations, and confirm
Serilog/Newtonsoft/StructLinq behave under trimming/AOT (build warnings were only the three above).
NativeAOT would give a single native DLL (attractive for Tauri/Rust) but its size/memory are unmeasured.

## 7. Verification results (managed harness)

`artifacts/harness-run.log` (54 PASS / 0 FAIL). Fixtures are generated locally with ffmpeg:
`tiny.flv` 2.064 s / 8,489 B (32×32 H.264 + AAC), `sample20s.flv` 20.023 s / 715,999 B (160×120 H.264 + AAC,
keyframes every 2 s). Test server: raw loopback TCP HTTP/1.1, `Connection: close`, body pulled from a
channel so the harness controls exactly when bytes arrive (deterministic cut/stop).

| Scenario | Result |
|---|---|
| 1. Record tiny.flv | 1 part opened at `<out>\stream_PART000.flv`; `PartClosed.FileSize` 121,949 = on-disk length; duration 2.05 s; opened precedes closed; SessionEnded ×1; Progress includes non-zero size; states starting/recording/stopped; output FLV valid |
| 2. Time split, `MaxDurationMinutes=0.05` | 6 parts opened/closed, paths identical in order, every size equals disk. Parts: 255,188 / 260,291 / 252,973 / 256,328 / 260,103 / 113,881 bytes. Due to 2 s keyframe groups, parts are ~4 s (threshold 3 s). The 6th part is **metadata-only** (no media packets) — an upstream "empty trailing split" edge case |
| 3. Size split, `MaxSizeMegabytes=0.2` | 6 parts, same boundaries/sizes as above (keyframe granularity); non-final parts > 150 KB; all closed sizes match disk |
| 4. Manual cut | push first 25 % while stream open; after first PartOpened call `Cut()`; remaining bytes produce a second part. 2 parts: 255,188 + 688,132 bytes; all closed sizes match disk. Cut takes effect at the **next keyframe-aligned tag group** (here 4.02 s), not at an arbitrary frame |
| 5. Graceful stop with idle/open stream | `Stop()` → completion in ~2 ms; PartClosed for the open part with `FileSize == on-disk length` (255,188); SessionEnded ×1; partial file still valid FLV |
| 6. Error path (closed port) | start completes without hanging; `Error` event raised (upstream Serilog warning mapped); no part opened; no SessionEnded (documented) |
| 7. FLV repair | clean tiny.flv → 1 output (121,949 B), 0 action-required comments; deliberately damaged (tag body duplicated) → 2 outputs, 2 action-required `RepeatingData` comments, 0 unrepairable; truncated tail → 1 output (121,529 B), 0 action-required. Outputs decode cleanly |

`ffprobe-validation.log`: 20 output FLVs (recorded parts + repair outputs), all `probe=0 decode=0`.
Manual-cut part 1 duration 15.99 s is the remaining stream; tiny recorded duration 2.048 s. The 6th
time/size-split part has no packets (empty trailing part noted above).

Two important upstream output properties observed:

* **Fixed ~111–113 KB `onMetaData` spacer per part.** `KeyframesScriptDataValue` pads the `keyframes` table
  with a "spacer" so the script tag can be rewritten in place (`MaxDataCount`). Every part/file therefore
  carries roughly 113 KB of metadata regardless of content (clean 8.5 KB fixture → 122 KB output). Hosts
  must account for this in size thresholds/UX; ffmpeg reports the file duration normally.
* **Auto split thresholds are approximate and can create an empty final part** (metadata-only, no
  packets), which still gets PartOpened/PartClosed events. The host should tolerate/clean such parts, or a
  small upstream patch should suppress file creation when no media is written.

## 8. Dependencies, target frameworks, and what was deliberately left out

Direct engine packages: `Microsoft.Extensions.DependencyInjection` 6.0.0 (MIT),
`Newtonsoft.Json` 13.0.3 (MIT), `Polly` 7.2.3 (BSD-3-Clause), `Serilog` 2.12.0 (Apache-2.0).
Flv project: `FastHashes` 2.5.0 (MIT), `JsonSubTypes` 2.0.1 (MIT), `Microsoft.Bcl.HashCode` 1.1.1 (MIT),
`Microsoft.Extensions.DependencyInjection`(+`.Abstractions`) 6.0.0 (MIT), `Newtonsoft.Json` 13.0.3 (MIT),
`PolySharp` 1.13.2 (build-only), `Serilog` 2.12.0 (Apache-2.0), `StructLinq` 0.28.1 (nuspec has no license
metadata — verify upstream before shipping), `System.IO.Pipelines` 7.0.0 and `System.Memory` 4.5.5
(`NU1510` says these two are redundant on net10). `System.Text.Json` is in-box.

Not brought in: Jint, Fluid.Core, Flurl, HierarchicalPropertyDefault, Microsoft.IO.RecyclableMemoryStream,
Nerdbank.Streams, Polly.Caching.Memory, Spectre.Console, System.CommandLine, ASP.NET Core/Kestrel, Serilog
sinks, GitVersion, BannedApiAnalyzers, and all room/API/danmaku/config/scripting/Web/CLI/ToolBox/WPF code.

Target frameworks: engine + vendored Flv are **net10.0** (upstream Core targets `net472;net8.0`, Flv
`netstandard2.0`). Keep the product on **net10.0 LTS** (net8 LTS ended 2026-11-10); NativeAOT requires
net8.0+. Language version: latest for the engine, C# 11 for the vendored Flv (via
`upstream/Directory.Build.props`).

## 9. Licensing

* Upstream BililiveRecorder (kira fork and official) is **GNU GPL v3** (`LICENSE`), copied to
  `native/upstream/LICENSE-BililiveRecorder`. The fork's added downloader files carry no separate license
  header; they are part of the GPL-covered work. No "or later" wording was found; treat as GPLv3.
* BiliLiveLoom itself is **GPL v3**. Embedding this engine is compatible, but any redistribution of the
  combined application must satisfy GPL v3 (provide corresponding source, keep notices/license text, no
  additional restrictions). Internal-only use does not trigger distribution obligations. Not legal advice.
* The vendored snapshot is not pristine: see `SNAPSHOT.md` for the exact modified files and reasons. Keep
  modifications marked and offer them upstream if possible.
* Third-party NuGet licenses are permissive as listed above; `StructLinq` metadata is missing and should
  be verified.

## 10. Update strategy

Pinned fork commit `952a7da9c1004482696062672c7f9c745cf7ebf4` (branch `mod`), line-by-line manifest and
copy/patch/update procedure in `upstream/SNAPSHOT.md`. Summary: copy Flv tree + the 24 Core files, re-apply
the small documented patches (all marked `BiliLiveLoom patch`), update the manifest, run
`scripts/run-phase0.ps1`, and review API diffs because the facade compiles against internal Core types.
Recommended next step: add a CI drift check against the pinned upstream commit (round 2 added tracked
patch files and a generator, see §15.4). The critical maintenance question is whether the kira fork keeps
the downloader alive; official upstream has none, so this snapshot is fork-dependent.

## 11. Known gaps / recommended phase-1 work

1. **Hosting choice:** implement the Rust host via hostfxr (framework-dependent) first; treat NativeAOT as a
   follow-up gated on MSVC Build Tools availability and the trim/reflection fixes. Do not promise a single
   DLL before AOT is actually linked and run.
2. **AOT hardening:** replace `ActivatorUtilities` reflection for `Downloader`/`DownloaderRecordTask`,
   exclude/annotate `XmlFlvFile`, re-run publish on a machine with the C++ workload, then test recording,
   repair, and memory; measure artifact size.
3. **Runtime packaging for hostfxr:** decide between requiring the .NET 10 runtime on user machines and
   bundling a `DOTNET_ROOT`-layout runtime (the flattened self-contained publish does not work with
   `hostfxr_initialize_for_runtime_config`).
4. **Naming policy:** upstream hardcodes `<base>_PARTnnn<ext>` and `FileMode.Create`; production needs a
   unique output base per session or a patched provider that lets BiliLiveLoom choose part names.
5. **Empty trailing parts / metadata spacer:** filter zero-media parts if the host should not surface them;
   account for ~113 KB per part. Consider a small upstream patch.
6. **Not exercised:** HTTPS/redirects, cookies/custom headers, proxies, watchdog timeout, mid-stream errors,
   concurrent sessions, long-running memory/disk tests, non-Windows, Native ABI `stop`/`cut` from a native
   host (managed harness covers the underlying facade paths), and Rust FFI integration. After the runs,
   `dotnet build-server shutdown` was executed; no harness, C-host or dotnet processes remain.
7. **API polish:** map `IOStats`, expose an upstream session id on state events, surface errors from
   upstream log levels more precisely, and decide whether `Downloader` should expose a public facade rather
   than relying on DI-registered internal types.

## 12. Evidence index (`native/artifacts/`)

| File | Content |
|---|---|
| `harness-run.log` | full harness transcript, 54 PASS / 0 FAIL |
| `ffprobe-validation.log` | all 20 FLV outputs, probe + full decode OK |
| `hostfxr-run.log` | C host: version=1, repair event 7, recording events 2/3/6, sizes, peak WS 43.6 MiB |
| `hostfxr-selfcontained.log` | self-contained hostfxr rejection message |
| `aot-publish.log` | final NativeAOT attempt: IL warnings + "Platform linker not found" (exit 1) |
| `phase0/` | generated parts and repair outputs for every scenario |
| `hostfxr/` | repair output and recorded part from the C host |

Key source entry points: `BililiveFlvEngine/Engine.cs`, `FlvFixer.cs`, `EngineNative.cs`;
`upstream/SNAPSHOT.md`; `hostfxr-harness/hostfxr_host.c`; `scripts/run-phase0.ps1`.

Round-2 evidence and current counts are in §15.6.

## 13. Follow-up check (2026-12-28, lead agent): bundled runtime layout

The untested `DOTNET_ROOT` layout from §5 was verified after the initial spike:
copying the private SDK's `host/fxr/10.0.16` and `shared/Microsoft.NETCore.App/10.0.16`
to an app-local layout (76.7 MiB total), setting `DOTNET_ROOT` to that directory with
`DOTNET_MULTILEVEL_LOOKUP=0`, and launching the same hostfxr C host works. It repaired
`tiny.flv` to a 121,949-byte FLV, recorded a 121,949-byte `_PART000.flv`, delivered
part/session/path events, and reported 43.8 MiB peak working set. So hostfxr can avoid
requiring a user-installed runtime at the cost of shipping the runtime files; NativeAOT
remains preferable if the MSVC linker prerequisite can be met. This machine's user is not
an administrator and no MSVC toolchain is installed, so NativeAOT could not be linked here.

## 14. Review findings to fix before Rust/product integration

The independent phase-0 review confirmed the evidence but listed these blockers; treat the current
`native/` code as an isolated prototype, not production ABI:

1. **Callback/userData lifetime (critical).** `Stop()` emits `stopping` even after completion, and
   `blf_engine_release` always calls `Stop()` then frees the GCHandle after at most 5 s. A host that frees its
   callback context after `wait` returns can receive a late callback (use-after-free); release can also run
   while connect/read is still in progress. Fix with a real handle/refcount/state machine, no events after
   `stopped`, release that guarantees no future/in-flight callbacks (or returns busy without freeing), and
   forbid/handle re-entrant calls. Define a C header and keep the callback context valid past release.
2. **Connection phase cannot be cancelled.** The fork awaits `GetStreamAsync` before registering its
   cancellation token; `HttpClient.Timeout` is a fixed ~10 s and stop during connect takes up to that long.
   Pass a token into connect/headers/read, make timeouts configurable, dispose HttpClients/timers, and test
   stop during DNS/connect plus release-while-connecting.
3. **No runtime independence yet.** hostfxr requires .NET 10 installed or a bundled standard-layout runtime;
   the flattened self-contained publish is rejected. NativeAOT did not link here because MSVC Build Tools
   are absent. A bundled `DOTNET_ROOT` layout was subsequently validated by the lead agent (§13). Prefer
   NativeAOT once a Windows CI/build machine with MSVC C++ tools can produce and test it.
4. **AOT reflection paths are unproven.** Newtonsoft `JsonConvert`/JsonSubTypes in `ScriptTagBody.ToJson`
   runs on real duplicate-metadata/reconnect and damaged-repair paths (no trim warning), `ActivatorUtilities`
   constructs downloader/rules, `XmlFlvFile` uses XmlSerializer, and Serilog Debug destructuring is active.
   Replace/annotate these, set minimum log level Warning, and run AOT tests for reconnect/repair/malformed
   input before claiming AOT readiness.
5. **Event semantics need definition.** Errors currently include recoverable warnings; there is no end
   reason/severity/code; progress can precede `recording`; callbacks can be concurrent; `starting` occurs
   before the native call returns. Define an ordered event contract and error taxonomy for the Rust host.
6. **Output/repair behaviour.** Parts use `<base>_PARTnnn<ext>` with `FileMode.Create`; the host must pass a
   unique absolute base per session or overwrite old files. Timed/size splits and damaged repairs can emit
   zero-media trailing parts (~113 KB metadata spacer); decide to suppress/flag them. Repair comments and the
   nested JSON `Message` can grow without bound; cap/structure them and add cancellation/partial-output
   cleanup. Repair output naming is `<base>.fix_pNNN.flv`.
7. **Supply-chain/licensing and update process.** Preserve upstream copyright/Authors metadata (now added to
   `upstream/Directory.Build.props` and `NOTICE.md`), record StructLinq MIT attribution, update
   `docs/THIRD_PARTY.md` before shipping, convert the manual snapshot procedure into tracked patch files
   plus a pinned-source update/verification CI job, and evaluate replacing the fork downloader glue with a
   thin HTTP→FLV pipeline over the maintained official Flv project.

## 15. Round 2 — ABI v2 hardening, cancellation and patch tracking (2026-12-28)

Second pass after the independent review (§14). The current ABI is **version 2**; the public contract is
`BililiveFlvEngine/blf_engine.h`. All results below come from `scripts/run-phase0.ps1` on this machine.

### 15.1 ABI lifecycle, release and reentrancy (addresses §14.1)

* **Handles are monotonic `uint64_t` ids**, looked up in a registry; they are no longer `GCHandle`/pointers
  and are never reused. `blf_engine_start` writes 0 on failure. A stale handle can never alias a new
  session; after successful release every call with it returns `BLF_ERR_INVALID_HANDLE` (-2).
* **State machine** (`NativeEngineRegistry.cs`): per-handle `recording`, `closing`, `freed`, `completed`,
  `inFlight` guarded by one lock. A callback is admitted only when not freed/closing/completed and the
  recording task is not complete; `inFlight` is incremented *before* invoking the host callback and
  decremented after it returns. `completed` is set by a continuation on the facade `Completion` task.
* **`blf_engine_release`** marks closing (suppresses all new callbacks), stops the session if needed, then
  waits up to ~2 s for completion and `inFlight == 0`. Returns `BLF_OK` only after removing the handle from
  the registry in the same critical section; at that point no callback is executing and none can start.
  Otherwise returns `BLF_BUSY` and **keeps the handle alive** (no new callbacks; retry wait/release later).
  Called from inside a callback it never waits (would self-deadlock): marks closing, stops, returns
  `BLF_BUSY`. Concurrent releases: one gets `BLF_OK`, the others get invalid-handle.
* **`blf_engine_stop` / `blf_engine_cut`** do not wait for the session to finish, return status codes, are
  safe from any thread (including callbacks and a second thread), and are no-ops returning `BLF_OK` after
  completion. They return `BLF_ERR_INVALID_HANDLE` for stale handles. `stop` emits the "stopping" event
  synchronously and therefore may briefly wait for a callback that is already executing on another thread
  (callbacks must be short/non-blocking); `cut` only sets a split flag. Release uses a separate internal
  stop path that emits no events, so release never waits on the event-delivery gate.
* **`blf_engine_wait`** returns 0 completed / 1 timeout / negative error; negative timeout = infinite.
  After wait returns 0 the facade has already emitted its final "stopped" callback and no callback is in
  flight (the event gate cannot complete while a callback holds it).
* **No events after completion.** The managed facade serializes callback delivery with a per-session gate,
  emits `StateChanged "stopped"` as the last event, and sets `eventsClosed` in the same critical section
  before the `Completion` task can finish. `FlvRecording.Stop()/Cut()` also become no-ops after
  completion/closure. The ABI registry adds the closing/completed gate on top.
  Calling `Stop()` from inside the final "stopped" callback is covered by test 11b: no nested "stopping"
  event is emitted after "stopped".
* **Managed callback exceptions** are caught in `FlvRecording.InvokeCore`, so a throwing .NET event handler
  cannot break recording or leave the event gate locked (test 11). **Native callbacks that throw/unwind**
  cannot be caught safely across the unmanaged boundary; that remains forbidden by the C contract in
  `blf_engine.h` and is not tested (see §15.7).
* **Every export catches managed exceptions** and returns a status (or negative repair result); no managed
  exception should cross the boundary. Exports now use explicit `CallConvCdecl`.
* **Header** `blf_engine.h` documents: UTF-8 JSON length-delimited and valid only for the callback (not
  NUL-terminated); input strings copied by callee; callbacks may fire on any thread and before start
  returns; callbacks are serialized except for same-thread nested events caused by calling stop from a
  callback; `user_data` must stay alive until release returns `BLF_OK`; calling conventions; status codes.
* ABI tests in `BililiveFlvEngine.Harness/AbiTests.cs` invoke the real exports through unmanaged function
  pointers and receive events through an `[UnmanagedCallersOnly]` callback. They cover: stop from another
  thread; cut from another thread; release while awaiting response headers; release while streaming;
  reentrant release from a callback (returns BUSY, no deadlock); double release; stale handle rejection;
  no callbacks after completion/release; handle id not reused; start validation error. All pass.

### 15.2 Downloader cancellation, timeouts and leaks (addresses §14.2)

Patched in the vendored snapshot (patches 0001, 0003, 0004):

* `DownloaderConfig.ConnectTimeoutMs` (new last optional ctor parameter, default 10000; 0/negative =
  infinite). It drives `HttpClient.Timeout` for the connect/TLS/response-header phase.
* `GetStreamAsync` now receives the record task's `CancellationToken` and passes it to `SendAsync` and
  `ReadAsStreamAsync`; streaming reads already used the session token. `StopRecord` therefore completes
  during a pending connect/response-header wait instead of waiting for a fixed timeout.
* One `HttpClient` per record task, disposed in `StartAsync`'s `finally` on every exit path (success,
  connect failure, cancellation); the `System.Timers.Timer` and the `CancellationTokenSource` are disposed
  there too. `RequestStop` tolerates a late call after CTS disposal. Non-200 responses are disposed before
  throwing. `Downloader.Dispose` requests stop of an in-flight record task.
* Evidence: test 9 holds the connection in the response-header phase; `Stop` completes in 1 ms and does
  not wait for the 10 s timeout. Test 10 with `ConnectTimeoutMs=300` ends the session in 306 ms with no
  part opened. ABI release-while-connecting returns `BLF_OK` immediately (0 ms) and rejects the handle
  afterwards. These tests exercise the post-TCP/pre-header phase; raw DNS resolution timing was not
  measured separately (the token is passed to HttpClient, but .NET cannot always interrupt OS DNS lookup
  instantly). TLS/HTTPS and redirects remain untested.

### 15.3 Output-base safety, empty parts and repair bounds (addresses §14.6)

* **Output base validation:** `FlvRecording.Start` now requires `OutputBasePath` to be absolute and rejects
  (before starting any network work) a base whose directory already contains `<stem>_PART*<ext>` files,
  because upstream `WriterTargetProvider` uses `FileMode.Create` and would overwrite them. The check is
  best-effort against concurrent starts; the helper below avoids collisions by construction.
  `FlvRecording.CreateOutputBasePath(directory, stem)` returns a unique absolute path
  `<stem>_yyyyMMdd-HHmmss-<32 hex>.flv`; tests cover rejection of relative bases, collision rejection and
  uniqueness of the helper.
* **Empty trailing part policy: FLAGGED, not suppressed or deleted.** Each `PartClosed` event (managed and
  JSON) now carries `hasMedia` (bool?, null if the probe fails). `FlvFileProbe` walks tag headers and only
  counts real media frames (AVC NALU / AAC raw; any non-AVC/non-AAC A/V tag counts). A trailing split part
  can still contain FLV header + onMetaData + AVC/AAC sequence headers + an end-of-sequence tag; those do
  **not** count as media. Test 2 asserts the final time-split part is `hasMedia=false` while the five media
  parts are `hasMedia=true`. Hosts should ignore or remove flagged parts; the engine leaves the file on
  disk and still emits PartOpened/PartClosed for it.
* **Repair comments are bounded and structured:** `FixResult.Comments` retains at most
  `maxRetainedComments` (default 100) comments, each truncated to 512 characters; `TotalCommentCount` and
  `CommentsTruncated` expose the full total. Counts by type (action-required, unrepairable, timestamp jump,
  repeating data) still cover every comment. Test 7 calls `FixAsync(..., maxRetainedComments: 2)` on the
  damaged input and checks truncation metadata. The `RepairFinished` native event's `message` (bounded
  FixResult JSON) is therefore bounded too.
* **Repair cancellation cleanup:** `FixAsync` throws immediately if the token is already cancelled, and if
  cancellation occurs mid-run it deletes the partial `.fix_pNNN.flv` files it created before rethrowing
  (not exercised by an automated test yet). The synchronous native repair exposes no cancellation.

### 15.4 Tracked upstream patches, Serilog level and attribution (addresses §14.4/§14.7)

* `native/upstream/patches/` now contains seven explicit patches plus `MANIFEST.md` (generated by
  `scripts/generate-upstream-patches.ps1`): 0001 IDownloader timeout, 0002 DownloaderFactory using,
  0003 Downloader logger/eventargs/dispose, 0004 DownloaderRecordTask lifecycle/cancel/events,
  0005 event args drop IRoom, 0006 Flv csproj retarget, 0007 Flv VersionStub. The generator creates a
  temporary git repo from the pinned upstream content, overlays the vendored files, writes each patch with
  `git diff --cached --output=...`, then resets and verifies every patch with `git apply --check` and
  `git apply` in numeric order. Current run: **7/7 patches verified**.
* `SNAPSHOT.md` and `NOTICE.md` point at the patch set and manifest; upstream copyright/Authors metadata
  and the GPL v3 license text remain in `upstream/Directory.Build.props`, `LICENSE-BililiveRecorder` and
  `NOTICE.md`. The vendored files still carry `BiliLiveLoom patch` comments at each change.
* Serilog logger minimum level is now **Warning** (was Debug); the warning/error sink remains.

### 15.5 NativeAOT without admin/MSVC — quick investigation (addresses §14.3/§14.4)

> **Superseded in part by §16.1/§16.2 (round 3).** The reflection paths described below are now
> removed or guarded and the ILCompiler warning probe is clean; the MSVC linker prerequisite is
> unchanged, so NativeAOT is still unlinked here. The text below is the round-2 record.

* The .NET 10 ILCompiler Windows targets (`Microsoft.NETCore.Native.Windows.targets` in
  `microsoft.dotnet.ilcompiler/10.0.16`) are still MSVC-specific: `CppLinker` is set to
  `$(_CppToolsDirectory)link.exe` from the output of `findvcvarsall.bat`; there is no `lld-link`/clang
  alternate property. The error is gated on that discovery (`_VCVarsAllFound`). There is an internal
  `IlcUseEnvironmentalTools=true` switch that skips VS discovery, but linking still requires a
  `link.exe`-compatible linker plus MSVC/Windows SDK import libraries (`ucrt`, `kernel32`, runtime libs,
  etc.); MSYS2 here has no `lld-link` at all. So an lld-only, non-admin local toolchain is **not feasible
  quickly**.
* A refreshed `dotnet publish -r win-x64 -c Release -p:PublishAot=true -p:NativeLib=Shared` run still
  reaches IL compilation and fails at the same "Platform linker not found" error; IL warnings remain
  `IL2026`/`IL3050` (`XmlFlvFile` XmlSerializer) and `IL2091` (`AddRule<T>`/ActivatorUtilities).
  Required build prerequisite remains: VS 2022/Build Tools with **Desktop development with C++**
  (MSVC v143 + Windows SDK), x64; target net8.0+; then resolve/verify the reflection paths:
  `ActivatorUtilities` for downloader/rules, `XmlFlvFile`, and the Newtonsoft `JsonConvert`/JsonSubTypes
  paths (`ScriptTagBody.ToJson`) used by duplicate-metadata/reconnect/repair. Those reflection paths are
  **still unaddressed**; AOT is not claimable yet.

### 15.6 Verification (round 2)

`scripts/run-phase0.ps1` from `native/`:

* managed + ABI harness: **122 PASS / 0 FAIL**, exit 0; logs in `artifacts/harness-run.log`.
* ffprobe + full ffmpeg decode: **30/30** FLV outputs OK (`artifacts/ffprobe-validation.log`).
* hostfxr C host: exit 0; `blf_engine_version() = 2`; repair returned 1 output; recording
  `start=0`, `wait=0`, opened=1 closed=1 sessionEnded=1; after completion `stop=0 cut=0` with callback
  count unchanged (9 -> 9); `release=0 doubleRelease=-2 staleStop=-2`; recorded part exists; ABI lifecycle
  checks PASS; peak working set 44.8 MiB (44–45 MiB across runs). Log: `artifacts/hostfxr-run.log`.
* managed harness peak working set 70.9 MiB in the final run (70–72 MiB across runs; all scenarios,
  including 7 ABI scenarios and 30 output FLVs); managed heap ~6 MiB at the end. More than round 1
  because of added scenarios; not a long-run test.
* New files: `EngineNative.cs`/`NativeEngineRegistry.cs` (v2 ABI), `FlvFileProbe.cs`, `blf_engine.h`,
  `AbiTests.cs`, `upstream/patches/*`, `scripts/generate-upstream-patches.ps1`.
* Round-2 ABI checks specifically: stop from another thread OK; cut from another thread produced 2 parts;
  release while awaiting headers OK in 0 ms; release while streaming OK; reentrant release returned
  BLF_BUSY (1) and completion still happened; double release and stale stop returned -2; no callbacks
  after completion (events unchanged); handle ids never reused.

### 15.7 Remaining gaps after round 2

> **Round-3 status is in §16.6.** Item 1 and 3 are partly closed (reflection removal, event taxonomy,
> CI); item 6 gained cookie/header/redirect/watchdog/TLS-rejection tests but successful trusted HTTPS,
> proxy and the other items remain open as noted there.

1. **NativeAOT remains unlinked here.** Still requires MSVC C++ Build Tools/Windows SDK on a build/CI
   machine; AOT reflection/trim work (`ActivatorUtilities`, `XmlFlvFile`, Newtonsoft JsonSubTypes in
   `ScriptTagBody.ToJson`) is not done. No AOT artifact size/memory.
2. **Native callback throwing:** managed callbacks that throw are caught and tested; a native/C++
   callback unwinding an exception across the boundary is not caught and is explicitly forbidden by the
   header. That is the only "callback throws" case not exercised by ABI tests.
3. **Event taxonomy:** callbacks are now serialized and the start/stop/completion ordering is defined
   (starting -> recording -> progress/part events -> session-ended -> stopped), but there is still no
   formal severity/end-reason/error-code taxonomy; upstream recoverable warnings still surface as Error
   events. A host should key off `state`/`message`. (Review §14.5 not fully closed.)
4. **Empty parts are flagged, not removed** (by design); the host must ignore/delete `hasMedia=false` parts.
   The ~113 KB onMetaData spacer remains per part, and split thresholds are still keyframe-granular.
5. **Naming:** parts remain `<base>_PARTnnn<ext>` with `FileMode.Create`; the host must pass a unique
   absolute base. The collision check is best-effort (a concurrent start could race); use
   `CreateOutputBasePath` for GUID-based uniqueness. Custom part naming is not implemented.
6. **Not tested:** HTTPS/TLS, redirects, cookies/custom headers, proxy, idle watchdog, mid-stream errors,
   multiple concurrent ABI sessions, long-running memory/disk behaviour, non-Windows, raw DNS lookup
   interruption timing, NativeAOT runtime, Rust FFI/production integration, and the repair
   cancellation/partial-output cleanup path. The C host exercises start/wait/stop/cut/release and double
   release, but not the reentrant or cross-thread cut paths (the managed ABI test harness does).
7. **Outside `native/`:** `docs/THIRD_PARTY.md` still needs the StructLinq license audit/attribution, and
   the patch generator is a manual step (no CI job yet). GPL v3 obligations are unchanged.

## 16. Round 3 — NativeAOT reflection removal, event taxonomy, CI and distributable layouts (2026-12-28)

Third pass on `native/`, done while the Rust host was being landed. **The ABI stays version 2.** The
Rust host (`crates/bililiveloom-core/src/native_engine.rs`) pins `ABI_VERSION = 2` and rejects any
other value, so the new event data is additive optional JSON and the refined event semantics are
documented in `blf_engine.h` without a version bump. (An interim version-3 bump was reverted once the
host appeared; the C functions, handle semantics and event-type numbers never changed.)

### 16.1 NativeAOT readiness — reachable reflection removed; ILCompiler warning-clean

* `DownloaderFactory.CreateDownloader` now calls `new Downloader(scope, downloaderConfig,
  sp.GetRequiredService<ILogger>())` (the scope is disposed if construction throws) instead of
  `ActivatorUtilities.CreateInstance<Downloader>`. Patch 0002.
* `Downloader.CreateAndStartNewRecordTask` resolves the record task's dependencies from the scope and
  calls the `DownloaderRecordTask` constructor explicitly instead of
  `ActivatorUtilities.CreateFactory(typeof(DownloaderRecordTask), ...)` (that factory took a
  `System.Type`, which trimming cannot preserve). Patch 0003.
* `IProcessingPipelineBuilderExtensions`: `AddDefaultRules`/`AddRemoveFillerDataRule`/
  `AddAudioOnlyRule` now instantiate the built-in rules directly; `ProcessingPipelineSettings` is
  still resolved from the pipeline's `IServiceProvider` (and a missing settings registration still
  throws). `AddRule<T>()` (generic, reflection-based) remains for external callers and now annotates
  `T` with `DynamicallyAccessedMemberTypes.PublicConstructors`; nothing in the engine calls it.
  Patch 0008.
* `ScriptTagBody` JSON conversion was the real reachable Newtonsoft path: `HandleNewScriptRule`
  calls `data.ToJson()` to build diagnostics for duplicate `onMetaData`
  (`HandleNewScriptRule.cs` line 103) and non-`onMetaData` script tags (line 130). `ToJson`/`Parse(string)`
  are now implemented with `Utf8JsonWriter`/`JsonDocument` only (patch 0009), keeping the tagged
  `{"Type":"<ScriptDataType>","Value":...}` shape, the AMF `Value` nesting and compact output;
  nesting depth is capped at 64 (deeper values become `<max-depth>` in diagnostics, never an
  exception/recursion). Direct round-trip/escaping/depth tests are in test 12. Newtonsoft.Json and
  JsonSubTypes stay as package references and type/attribute metadata (`JObject` property type,
  JSON attributes on AMF types) but no Newtonsoft serializer entry point is reachable any more.
* `XmlFlvFile` (static `new XmlSerializer(typeof(XmlFlvFile))`) is annotated
  `[RequiresUnreferencedCode]`/`[RequiresDynamicCode]` (patch 0010). XML export/import is not
  reachable from the engine; the type and serializer are trimmed from the AOT graph.
* Microsoft.Extensions.DependencyInjection 6.0.0 → **10.0.16** and Serilog 2.12.0 → **4.4.2** in
  both csproj files (patch 0006). These cleared the remaining ILCompiler findings: IL3050 in DI's
  open-generic/`IEnumerable` call-site paths and IL2070/IL2075 in Serilog's property finder. The only
  Serilog destructuring call is `{@Comments}` at Debug level while the engine logger's minimum level
  is Warning, so destructuring never executes; the upgraded Serilog also no longer produces IL
  warnings.

Evidence without MSVC — the final ILCompiler probe (`artifacts/aot-il-probe.log`):

```powershell
dotnet publish native\BililiveFlvEngine\BililiveFlvEngine.csproj -r win-x64 -c Release `
  -p:PublishAot=true -p:NativeLib=Shared -p:IlcUseEnvironmentalTools=true `
  -p:IlcGenerateStackTraceData=false -p:TrimmerSingleWarn=false -o native\artifacts\aot-il-probe
```

`IlcUseEnvironmentalTools=true` bypasses only Visual Studio discovery so ILCompiler/ILC can run;
there is still no linker on this machine, so publish stops at the final link. The log contains
`Generating native code` and **0 lines matching `warning IL####|warning AOT####`**. With
`TrimmerSingleWarn=false` every analyzer/ILC warning would be listed individually (the first
round-3 probe had 127 warning lines: XmlSerializer, `AddRule<T>`, Newtonsoft, DI and Serilog); all
are gone. The IL2091 (`AddRule<T>`) finding disappeared with the annotation; no warning was
suppressed with `NoWarn`/`UnconditionalSuppressMessage`.

Residual **non-IL** warnings are unchanged upstream/build noise and were not suppressed: NU1510
(System.IO.Pipelines/System.Memory are already in the framework), SYSLIB0051 (obsolete serialization
constructors in `AmfException`/`FlvException`), CA2022 (`H264Nalu`), CS0067/CS0169 (unused
`Downloader.RecordSessionStarted`/`streaming`).

**This is still not a linked library.** NativeAOT has not been linked or executed on this machine
(no MSVC, non-admin). The new CI job is where a real shared library gets linked and run for the
first time; until that run is green, NativeAOT must not be claimed as working. Local sizes/memory
for AOT do not exist.

### 16.2 Event semantics for the Rust host (ABI 2, additive JSON fields)

`EngineEvent` gained `severity` (present on every event: `info` | `warning` | `error`), `fatal`
(Error events only) and `endReason` (final `stopped` event only). `FixResult` gained
`outputHasMedia` (see 16.3). All are serialized by the existing source-generated
`EngineJsonContext`; old hosts that ignore unknown fields keep working.

| Situation | Events (beyond part/progress/session events) | Meaning |
|---|---|---|
| Normal stream EOF | `stopped`: `endReason=upstream-ended`, `severity=info`; no Error | clean completion |
| Host `stop` (connecting or streaming) | `stopping`, then `stopped`: `endReason=user-stop`; **no Error** | intentional cancellation; cancellation exceptions and shutdown IOException/ObjectDisposedException from upstream logs are suppressed once stop was requested |
| Connect timeout / unreachable URL / upstream exception | `Error(state=upstream-log, severity=error, fatal=true)`, then `stopped`: `endReason=error` | session failed (upstream logs Warning-with-exception or Error; `StartRecord` swallows it and returns) |
| Idle watchdog | `Error(state=upstream-log, severity=warning, fatal=false)` with the "录制卡住" warning, then `stopped`: `endReason=watchdog` | upstream-initiated idle stop, not a host stop; the warning explains why |
| Start rejected | `Error(state=engine-start-failed, severity=error, fatal=true)`; negative return | no handle/Completion and no `stopped` event exist |
| Repair failure / success | failure: `Error(state=engine-repair-failed, severity=error, fatal=true)` + negative return. Success: `RepairFinished(severity=info, message=<FixResult JSON>)`, return = output count; never a StateChanged | |
| `StartRecord` threw | `Error(state=recording-error, severity=error, fatal=true)`, then `stopped`: `endReason=error` | |

`stopped` remains the final event, `wait == 0` still means the final `stopped` callback has returned
and no callback is in flight, and release still suppresses all further callbacks
(`closing=true`, `wait/release` contract unchanged). Host-requested cancellation is never an Error
event; tests 5, 9 and the ABI EOF test assert this, and test 9 asserts the old bogus
`upstream-log` Error on Stop-during-connect is gone.

The Rust host was updated after the first round-3 report and reads `severity`/`fatal`/`endReason`
(`EngineEvent::severity()`, `is_fatal_error()`, `end_reason()`) and `FixResult.outputHasMedia`.
It now **requires the hardened event semantics**: an Error event without a `fatal` field fails
closed (treated as fatal), so engine and Rust host ship as a pair; the earlier legacy fallback that
could misclassify fatal upstream-log failures was removed. The integration test
`stop_while_waiting_for_headers_is_not_a_fatal_error` asserts that an intentional stop emits no
fatal error. The watchdog now has its own `endReason=watchdog`; a fatal failure takes precedence
over a later cleanup stop; and recoverable file-close warnings carrying exceptions are not marked
fatal. The watchdog property is structured (`LoomWatchdog`) rather than inferred from localized
 message text. See §16.4/§16.5 for the Rust-host CI gate and local 8/8 result.

### 16.3 New tests (managed harness `Program.cs`, ABI harness `AbiTests.cs`)

Managed (in-process) additions:

* Tests 1/5/6/9/10: severity on every event, final `endReason` for EOF/user-stop/error, no Error
  events on normal EOF or host stop (including Stop during connect: `stopping` + `user-stop`), fatal
  Error for unreachable URL and for the 300 ms connect timeout.
* Test 10b: a cleanup stop issued from inside the fatal-error callback still ends with
  `stopped(endReason=error)` and the `stopping` state; the failure is not rewritten as user-stop.
* Test 12: `ScriptTagBody` `ToJson → Parse → ToJson` round-trip (strings with quotes/backslashes,
  numbers, booleans, Null, StrictArray, Object/EcmaArray, Date, Reference, LongString), tagged
  shape, compact output, 100-level nesting truncated with `max-depth` without throwing, and
  NaN/±Infinity serialized as strings instead of throwing.
* Test 13: repair cancellation — a 33,904,013-byte input (FLV header + 4000 copies of tiny's tag
  body); the test waits until `.fix_p001.flv` exists while the task is still running, cancels, gets
  `OperationCanceledException`, and asserts zero leftover `cancel*.flv` parts. Final run: saw partial
  output, still running, canceled, leftovers=0 (4 ms). An already-cancelled token throws with no
  output created.
* Test 14: repair of a header-only input yields 0 outputs and an empty, aligned `outputHasMedia`;
  not reported unrepairable. `FixResult.outputHasMedia` is aligned with `outputPaths` and is
  `true` for clean/damaged repairs with media.
* Test 16: configured `Cookie`, `Referer` and `User-Agent` are observed by the test server; the
  recording completes with a media part and no Error.
* Test 17: a 302 from one origin to a second origin is followed (HttpClient auto-redirect) and the
  target recording completes with a media part and no Error.
* Test 18: idle watchdog — after a part opens and the stream goes silent with
  `TimeoutWatchdogMs=1200`, the session ends on its own (3981 ms), emits the upstream warning as
  `severity=warning`, `fatal=false`, and ends with `stopped(endReason=watchdog)`.
* Test 19: HTTPS with the current user's **untrusted** `CN=localhost` dev certificate fails the
  handshake, emits a fatal `upstream-log` Error whose exception contains
  `AuthenticationException`, opens no part and ends with `endReason=error`. (Successful trusted
  HTTPS is still untested; see 16.6.)

ABI (through unmanaged function pointers, `[UnmanagedCallersOnly]` callback) additions:

* Final `stopped` carries `endReason=upstream-ended`/`severity=info`; every event has severity;
  normal EOF emits no Error; start-validation and repair failures carry `severity=error`,
  `fatal=true`, and the right `state`.
* Release while a host callback is blocked: release returns `BLF_BUSY` (measured 2001 ms while a
  `PartOpened` callback was held); the recording completes once the callback returns; a later
  release returns `BLF_OK`; no callbacks arrive after the rejected release.
* Three concurrent sessions: three handles, three distinct `engineSessionId`s, each with its own
  recording state, part events and exactly one final `stopped`; releasing one handle does not
  disturb the others; no Error events.
* Repair over the ABI: success returns the output count, emits `RepairFinished(severity=info)` with
  bounded `FixResult` JSON containing `"outputHasMedia":[true]`, and emits no StateChanged; a missing
  input returns negative and emits a fatal `engine-repair-failed` Error.

### 16.4 Distributable layouts, scripts, C-host proof and CI

`scripts/build-engine.ps1` (new) produces `native/dist/engine/<rid>/<mode>/` (`dist/` is
gitignored):

```text
dist/engine/win-x64/aot/                  BililiveFlvEngine.dll, blf_engine.h, engine.json, licenses/
dist/engine/win-x64/hostfxr/engine/       managed engine + deps + runtimeconfig + runtime/
  runtime/host/fxr/<ver>/hostfxr.dll
  runtime/shared/Microsoft.NETCore.App/<ver>/...
  ../blf_engine.h, engine.json, licenses/
```

* `-Mode Auto` (default) checks for MSVC C++ tools via vswhere: builds AOT when present; otherwise
  builds the bundled hostfxr layout. `-Mode Aot` / `-Mode HostFxr` force one. `-FailOnAotWarnings`
  fails the build on any `warning IL####|warning AOT####`.
* AOT publish is exactly `dotnet publish ... -r win-x64 -c Release -p:PublishAot=true
  -p:NativeLib=Shared -p:IlcGenerateStackTraceData=false`. HostFxr mode publishes the
  framework-dependent engine and copies the SDK's `host/fxr` and
  `shared/Microsoft.NETCore.App` (10.0.16 here) under `engine/runtime`. The runtime is nested there
  so the Rust host's `find_hostfxr` auto-discovers it when `BILILIVELOOM_NATIVE_ENGINE_DIR` is
  `<layout>\engine` (its candidates include `engine_dir/runtime`); with an explicit runtime root,
  `DOTNET_ROOT=<layout>\engine\runtime` and `DOTNET_MULTILEVEL_LOOKUP=0` also work.
* `engine.json` records mode, ABI version, RID, configuration, UTC build time, SDK, source commit
  (`git describe --always --dirty`), runtime/hostfxr versions, load instructions, Rust-host env
  hint and a SHA-256/size list of every payload file. `licenses/` gets the GPL v3 texts, NOTICE,
  SNAPSHOT, DEPENDENCIES (incl. StructLinq MIT) and BiliLiveLoom's LICENSE.
* Local `-Mode Auto` result (no MSVC): hostfxr layout, 212 files, 82,598,999 bytes (~78.8 MiB),
  ABI 2, runtime/hostfxr 10.0.16; console log `artifacts/build-engine-auto.console.log`. The manifest
  reports `verifiedByThisScript=false` — the script builds, it does not claim a run.
* Validated bundled layout with the C host: `run-phase0.ps1 -SkipHarness -SkipFfprobe -SkipPatches
  -HostFxrEngineDir native/dist/engine/win-x64/hostfxr/engine -HostFxrRuntimeRoot
  native/dist/engine/win-x64/hostfxr/engine/runtime` → exit 0, `blf_engine_version()=2 (header=2)`,
  events opened=1/closed=1/sessionEnded=1, before/after 9/9, release=0, doubleRelease=-2,
  staleStop=-2, `ABI lifecycle checks PASS`, peak working set 43.6 MiB
  (`artifacts/hostfxr-run-bundle.log`). No user-installed runtime is used; only the copied runtime.
* `scripts/verify-aot-host.ps1` (new) compiles `hostfxr-harness/hostfxr_host.c` with MSVC
  (`/DBLF_AOT`, via vswhere + vcvars64) and runs it against the AOT DLL, requiring the same ABI
  lifecycle PASS. On this machine it exits 1 with "NativeAOT library not found: ..." as expected.
* `hostfxr-harness/hostfxr_host.c` now supports two compile-time modes: default hostfxr (JIT) and
  `-DBLF_AOT` (`LoadLibraryW` + `GetProcAddress` of the same exports). It now also fails on an
  ABI-version mismatch. Both modes compile with MinGW gcc locally; the hostfxr mode run passes.
* `scripts/run-phase0.ps1` now auto-detects tools (private `.dev-toolchains` first, then PATH),
  accepts `-Dotnet/-Ffprobe/-Ffmpeg/-Gcc`, `-SkipHarness`, `-RequireFfprobe`, `-UpstreamRepo`, and
  `-HostFxrEngineDir/-HostFxrRuntimeRoot` to validate a built layout. C-host header discovery falls
  back from SDK packs to the NuGet apphost package so CI (setup-dotnet) works.
* `scripts/generate-upstream-patches.ps1` refuses to run unless the upstream HEAD equals
  `-ExpectedCommit` (default the pinned `952a7da…`), and its MANIFEST no longer records the branch
  name, so regeneration in a detached-HEAD CI checkout is byte-identical. Patches 0008/0009/0010 are
  new; 0002/0003/0006 were extended. Current run: **10/10 patches apply cleanly**; two consecutive
  regenerations produce identical SHA-256 sets.

`.github/workflows/native.yml` (new) has three jobs on `windows-latest`:

1. `engine-aot`: setup-dotnet 10.0.x; install FFmpeg via Chocolatey only if absent (the Windows
   runner does not ship it; FFmpeg is an extra download in this job);
   `build-engine.ps1 -Mode Aot -FailOnAotWarnings`; `run-phase0.ps1 -SkipHostFxr -SkipPatches
   -RequireFfprobe`; `verify-aot-host.ps1`; upload `dist/engine/win-x64/aot` (DLL + header +
   manifest + licenses); install Rust and run the Rust-host gate against the AOT layout; upload
   logs. Requires the MSVC C++ workload that windows-latest has. There is no fallback and no
   `continue-on-error`: if the AOT link fails on the runner, this job fails at the build step.
2. `engine-hostfxr`: `build-engine.ps1 -Mode HostFxr`; validate the bundled layout via
   `run-phase0.ps1 -SkipHarness -SkipFfprobe -SkipPatches -HostFxrEngineDir ... -HostFxrRuntimeRoot ...`
   (gcc is on the runner); upload the 78.8 MiB bundle; install Rust and run the Rust-host gate
   against the bundle.
3. `upstream-patch-set`: fetch the pinned kira1928/BililiveRecorder commit, regenerate patches and
   fail on `git diff` drift. This job needs network access to GitHub for the pinned fork; the layout
   jobs use the runner's Rust toolchain/crates.io/NuGet (and Chocolatey FFmpeg in the AOT job), not
   the fork checkout.

**Rust-host gate (round-3 follow-up, `.github/workflows/native.yml`).** Both layout jobs now install
`dtolnay/rust-toolchain@stable` and run `scripts/verify-rust-host.ps1` against their freshly built
layout. The script sets `BILILIVELOOM_NATIVE_ENGINE_DIR` (and, for hostfxr,
`BILILIVELOOM_NATIVE_RUNTIME_DIR=<layout>\engine\runtime`; for AOT it removes that variable), runs
`cargo test -p bililiveloom-core --test native_engine_host -- --nocapture`, and fails unless every
`#[test]` in `native_engine_host.rs` actually ran: it derives the expected count from `#[test]`,
rejects the tests' `skipped: native engine artifacts not built` early-return marker, requires the
`test result: ok. N passed; 0 failed; 0 ignored; ...` summary and N `test … ok` lines. A `-Cargo`
override exists for toolchain tests. For AOT the script copies only `BililiveFlvEngine.dll` into
`artifacts/rust-host-gate/aot-engine` (no `BililiveFlvEngine.runtimeconfig.json`), so the Rust
auto-loader must take the NativeAOT path; for hostfxr the env dir is `<layout>\engine` and the
runtime dir is `<layout>\engine\runtime`. The workflow now also triggers on
`crates/bililiveloom-core/{src/native_engine.rs,tests/native_engine_host.rs,Cargo.toml}`,
`Cargo.toml` and `Cargo.lock`, so Rust-host changes re-run this gate. Locally the gate was
 validated against the hostfxr bundle (8/8), with a missing AOT layout (fails clearly) and with a
stub cargo that prints the skip marker plus a passing summary (the gate exits 1).

CI has **not been executed from this machine** (no push). Both workflow files parse with PyYAML;
the AOT link, `verify-aot-host.ps1`, artifact upload and the AOT leg of the Rust-host gate are
therefore the first real proof to be produced by the first CI run. Rust host wiring without code
changes: set `BILILIVELOOM_NATIVE_ENGINE_DIR=<repo>\native\dist\engine\win-x64\aot` (AOT) or
`...\hostfxr\engine` (bundle; runtime auto-discovered).

### 16.5 Final verification for round 3

`powershell -NoProfile -ExecutionPolicy Bypass -File native/scripts/run-phase0.ps1` (from repo
root), final successful run:

* managed + ABI harness: **203 PASS / 0 FAIL**, exit 0 (round 2: 122). Log
  `artifacts/harness-run.log`; peak working set 83.3 MiB, managed heap 5.9 MiB at the end (more
  scenarios than round 2; not a long-run test).
* ffprobe + full ffmpeg decode: **38/38 FLV outputs OK** (round 2: 30), log
  `artifacts/ffprobe-validation.log`.
* hostfxr C host (SDK runtime): exit 0; `blf_engine_version()=2 (header=2)`; repair returned 1;
  events 1/1/1; before/after 9/9; release=0, doubleRelease=-2, staleStop=-2; recorded part exists;
  ABI lifecycle PASS; peak working set 43.7 MiB (`artifacts/hostfxr-run-sdk.log`).
* upstream patch set: **10/10** generated and apply-verified (`Verified 10 patch(es)`), MANIFEST
  rewritten; second run identical hashes.
* ILCompiler probe: 0 IL/AOT warnings; stops at the link step (`link` not found) — see 16.1.
* bundled hostfxr layout: built (`-Mode Auto`, no MSVC) and run via the C host with only the copied
  runtime; ABI lifecycle PASS, 43.6 MiB — see 16.4.
* Rust in-process host (`crates/bililiveloom-core/tests/native_engine_host.rs`) through
`scripts/verify-rust-host.ps1 -Mode HostFxr`: **8/8 passed, 0 failed, 0 ignored** against the
  bundled hostfxr layout (`cargo test -p bililiveloom-core --test native_engine_host -- --nocapture`,
  0.26 s). Log `artifacts/rust-host-hostfxr.log`; no skip guard fired. The AOT leg of the gate was
  not run locally (no AOT DLL); it is wired into the `engine-aot` CI job.

Environment note: Windows PowerShell on this machine intermittently crashed inside AMSI scanning
(`System.AccessViolationException` in `AmsiUtils.AmsiScanBuffer`, exit `0xC0000005`) when a script
was launched; retrying the same command succeeded. One `run-phase0.ps1` invocation aborted this way
before building anything; the counts above are from the immediate successful retry. No engine or
test failure was involved.

New files: `scripts/build-engine.ps1`, `scripts/verify-aot-host.ps1`, `scripts/verify-rust-host.ps1`,
`upstream/DEPENDENCIES.md`, `upstream/patches/0008-Flv-AOT-safe-pipeline-rules.patch`,
`0009-Flv-AOT-safe-script-json.patch`, `0010-Flv-guard-XmlSerializer.patch`,
`.github/workflows/native.yml`. Updated: `Engine.cs`, `EngineNative.cs`, `FlvFixer.cs`,
`blf_engine.h`, both harness files, `hostfxr_host.c`, `run-phase0.ps1`,
`generate-upstream-patches.ps1`, both csproj files, the vendored Flv/Downloader files,
`upstream/NOTICE.md`, `SNAPSHOT.md`, `patches/*` + `MANIFEST.md`, `native/.gitignore`.
No commit was made (lead commits); no Rust or other repository docs were touched.

### 16.6 Remaining blockers and gaps after round 3

1. **NativeAOT is still unlinked/unrun on this machine.** No MSVC, non-admin. The IL warnings are
   clean and the CI job now exists, but the first real link + `verify-aot-host.ps1` run (and the
   AOT leg of the Rust-host gate) must happen on GitHub Actions (or a build machine with MSVC). If
   the link fails there, the `engine-aot` job fails at the build step (no fallback). Do not ship
   AOT until that run is green. AOT artifact size/memory remain unmeasured.
2. **TLS success / proxies.** The untrusted-certificate rejection path is tested; a successful
   trusted-HTTPS recording is not. The user's `CN=localhost` dev certificate exists but is not in
   a Root store, and trusting it would modify the machine's trust store (not done). The
   `Proxy`/`UseSystemProxy` paths are untested. The redirect test is HTTP. Raw DNS-lookup
   interruption timing is still unmeasured.
3. **Rust host gate.** The Rust host now reads `severity`/`fatal`/`endReason`/`outputHasMedia`
   (ABI 2) and its 8 integration tests (including the product `embedded_engine` adapter path,
   the embedded FLV repair task and the embedded manual-cut test) pass locally against the bundled
   hostfxr layout (8/8).
   CI runs the same gate against both layouts and fails on skip guards; the AOT leg cannot run
   locally (no linked AOT DLL) and is pending the first CI run. The host still needs one of the
   new layout env vars in CI, or its existing `bin/Release/net10.0` + `artifacts/runtime-bundle`
   setup has to be kept in sync.
4. **CI not run here.** The workflow's AOT job depends on the runner's MSVC workload, on
   Chocolatey FFmpeg and (like the hostfxr job) on installing Rust/crates.io dependencies for the
   Rust-host gate; the `upstream-patch-set` job depends on fetching the pinned fork commit from
   GitHub (network beyond NuGet). If an external dependency is undesirable, the AOT job can drop
   the FFmpeg install by running without ffprobe validation, and the patch job can be removed; the
   AOT build itself only needs NuGet restore + the runner's MSVC/.NET, while the Rust gate needs
   the Rust toolchain and crate downloads (the existing `ci.yml` Rust job already needs those).
5. **Native repair** stays synchronous, exposes no cancellation, executes its callback on the
   caller's thread and emits no StateChanged; managed `FixAsync` cancellation cleanup is tested.
   `outputHasMedia` is inside the `RepairFinished` JSON; output with `hasMedia=false` (metadata-only
   repair, not produced by the header-only case, which yields 0 outputs) must be ignored by hosts.
6. **Empty parts** are still flagged (`hasMedia=false`), not suppressed/deleted; part naming is
   still `<base>_PARTnnn<ext>` with `FileMode.Create` (host must pass a unique absolute base;
   collision check is best-effort, helper `CreateOutputBasePath`/GUID base recommended).
7. **XML schema support** remains out of scope: `XmlFlvFile` compiles behind its annotations but is
   unreachable and trimmed. Newtonsoft.Json/JsonSubTypes packages remain in the output (attributes
   /`JObject` typing); they could be pruned in a later pass.
8. **Repo-wide docs:** `docs/THIRD_PARTY.md` still needs the StructLinq attribution (outside
   `native/`). It is now recorded in `native/upstream/NOTICE.md` +
   `native/upstream/DEPENDENCIES.md` and copied into each layout's `licenses/`.
9. Everything from §15.7 not explicitly closed above still applies: native callback
   throwing/unwinding is forbidden and untested, raw DNS timing, long-run memory/disk behavior,
   non-Windows platforms, and Rust production integration outside the scope of `native/`.
