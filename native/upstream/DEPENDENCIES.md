# Native engine dependency inventory and licenses (round 3, 2026-12-28)

Scope: code linked into `BililiveFlvEngine` in either shipped layout (`dist/engine/<rid>/aot` or
`dist/engine/<rid>/hostfxr`), plus build/test-only tools. Version and license data were read from
the restored NuGet metadata (nuspec) and the upstream repositories on 2026-12-28.

When a layout is produced by `scripts/build-engine.ps1`, `NOTICE.md`, this file,
`LICENSE-BililiveRecorder` (GPL v3) and the repository's BiliLiveLoom `LICENSE` (GPL-3.0-or-later)
are copied into `<layout>/licenses/`. The hostfxr layout also contains the unmodified .NET runtime
from the SDK used to build it; the AOT layout statically links the managed dependencies below.

## Runtime packages

| Package | Version | Directly referenced by | License | Copyright / notes |
|---|---|---|---|---|
| Microsoft.Extensions.DependencyInjection | 10.0.16 | engine, Flv | MIT | © .NET Foundation and Contributors. Upgraded from 6.0.0 in round 3; 10.0.x carries the AOT annotations that keep the ILCompiler probe warning-free. |
| Microsoft.Extensions.DependencyInjection.Abstractions | 10.0.16 | Flv | MIT | © .NET Foundation and Contributors. Same upgrade. |
| Serilog | 4.4.2 | engine, Flv | Apache-2.0 | © Serilog Contributors. Upgraded from 2.12.0 in round 3 (trim/AOT-annotated release). The engine logger minimum level is Warning; the only `{@Comments}` destructuring call is Debug-level and disabled. |
| Newtonsoft.Json | 13.0.3 | engine, Flv | MIT | © James Newton-King. Still referenced by `Downloader` (`JObject` property type) and by AMF `[JsonProperty]`/JsonSubTypes attributes, but no Newtonsoft serializer entry point is reachable from the engine any more (round 3 replaced `ScriptTagBody` JSON conversion; see patches 0009). |
| JsonSubTypes | 2.0.1 | Flv | MIT | © Emmanuel Counasse. Attributes on `IScriptDataValue` only; unused at run time by the engine after patch 0009. |
| Polly | 7.2.3 | engine | BSD-3-Clause | © Michael Wolfenden, App vNext. Only `ExecutionRejectedException` is referenced by the extracted downloader. |
| FastHashes | 2.5.0 | Flv | MIT | © Tommaso Belluzzo. |
| StructLinq | 0.28.1 | Flv | MIT (upstream repository; **NuGet metadata declares no license and ships no license file**) | See "StructLinq attribution" below. |
| Microsoft.Bcl.HashCode | 1.1.1 | Flv | MIT | © Microsoft. |
| System.IO.Pipelines | 7.0.0 | Flv | MIT | © .NET Foundation and Contributors. `NU1510` notes it is already part of the .NET 10 framework; kept as an upstream reference. |
| System.Memory | 4.5.5 | Flv | MIT | © .NET Foundation and Contributors. Same `NU1510` note. |

These transitive/runtime components also appear in the hostfxr layout: the .NET 10.0.16 shared
framework (`Microsoft.NETCore.App`) and hostfxr, both MIT, © .NET Foundation and Contributors.
`System.Text.Json` comes from that shared framework in hostfxr mode and is linked from the runtime
pack in NativeAOT mode (MIT).

## Build-only packages (not part of the runtime payload logic)

| Component | Version | License | Notes |
|---|---|---|---|
| .NET SDK | 10.0.405 (local), 10.0.x in CI | MIT | Builds the engine; also supplies the runtime copied into the hostfxr layout. |
| Microsoft.DotNet.ILCompiler | 10.0.16 | MIT | Restored on demand for `PublishAot=true`; produces the NativeAOT object files and links the shared library. |
| PolySharp | 1.13.2 | MIT | Flv build-time source generator (`PrivateAssets=all`); not shipped. |
| MinGW-w64 gcc | private toolchain / runner gcc | GPL v3 with GCC Runtime Library Exception | Only used to compile the C proof host (`hostfxr_host.c`), which is not shipped. |
| FFmpeg / ffprobe | private toolchain (`ffmpeg-bundled`) / Chocolatey in CI | license of the chosen FFmpeg build (typically GPL/LGPL) | Test validation only (probe + full decode); never redistributed in the engine layouts. |
| Git, GitHub Actions | — | — | CI checkout, upstream patch verification. |

## Vendored upstream source

* **BililiveRecorder** (fork `kira1928/BililiveRecorder`, branch `mod`, commit
  `952a7da9c1004482696062672c7f9c745cf7ebf4`), Copyright © 2018-2025 Genteure and contributors /
  fork authors, **GNU GPL v3**. `BililiveRecorder.Flv` is vendored in full; 24 downloader files are
  extracted from `BililiveRecorder.Core`. The full license text is in
  `LICENSE-BililiveRecorder`. All modifications are tracked in `patches/` (10 patches, verified by
  `scripts/generate-upstream-patches.ps1`); see `NOTICE.md`, `SNAPSHOT.md` and `patches/MANIFEST.md`.
* **BiliLiveLoom** itself is GPL-3.0-or-later; see the repository root `LICENSE`.

GPL v3 obligations for the combined work are unchanged: source availability, notices, and the
corresponding-source requirements for the GPL-covered vendored code. This file is an inventory,
not legal advice.

## StructLinq attribution (MIT)

StructLinq is used by `BililiveRecorder.Flv`. Its NuGet package metadata has no license field and
the package contains no license file; the upstream repository is MIT-licensed (GitHub license API
reports `MIT`, LICENSE blob `8b23445f…`, default branch `master`). The upstream LICENSE text is:

```text
MIT License

Copyright (c) 2019

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

Source: https://github.com/reegeek/StructLinq (NuGet author `Reegeek`). The upstream copyright
line has no named holder, only the year; recorded here verbatim.

## Update procedure

1. Change package versions in `BililiveFlvEngine/BililiveFlvEngine.csproj` **and**
   `upstream/BililiveRecorder.Flv/BililiveRecorder.Flv.csproj`; keep the two projects on the same
   `Microsoft.Extensions.DependencyInjection`/`.Abstractions` and `Serilog` versions so NuGet
   unification and the AOT annotations stay consistent. Flv is vendored upstream content, so the
   csproj edit belongs in patch `0006` (regenerate with `scripts/generate-upstream-patches.ps1`).
2. `dotnet restore`, then run `scripts/run-phase0.ps1`; all harness/ABI/ffprobe/C-host checks must
   pass. Update `PHASE0.md` with the new counts.
3. Check trimming/NativeAOT warnings. Without MSVC the ILCompiler probe can be run up to the link
   step (see `PHASE0.md` §16.1); require zero `IL####`/`AOT####` warnings. On a machine with MSVC
   run `scripts/build-engine.ps1 -Mode Aot -FailOnAotWarnings` and `scripts/verify-aot-host.ps1`.
4. Record any new/changed package (version, license, copyright, why) in this file and in
   `NOTICE.md`; add license texts if the license is not already covered. Rebuild both layouts so
   `licenses/` in `dist` stays current.
5. Do not add a package without a declared license and a recorded attribution; packages used only
   by tests must be labelled as such here.
