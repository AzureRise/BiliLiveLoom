# Upstream attribution (prototype snapshot)

The sources under `native/upstream/` are derived from
[kira1928/BililiveRecorder](https://github.com/kira1928/BililiveRecorder),
`mod` branch at commit `952a7da9c1004482696062672c7f9c745cf7ebf4`.
BililiveRecorder is Copyright © 2018-2025 Genteure and contributors
(and the relevant fork authors) and is distributed under GPL v3; see
`LICENSE-BililiveRecorder`. BiliLiveLoom is also GPL-3.0-or-later.

`BililiveRecorder.Flv` is vendored in full (retargeted to `net10.0` for the
prototype); the 24 downloader-related files under
`BililiveRecorder.Downloader` are extracted from the fork's Core project.
The authoritative per-file patch set and update procedure live in `patches/MANIFEST.md`
(summary in `SNAPSHOT.md`). Every upstream-content modification is recorded there as a patch file
under `patches/` (10 patches as of round 3), generated and `git apply`-verified by
`scripts/generate-upstream-patches.ps1`. The generator refuses to run unless the upstream checkout
HEAD equals the pinned commit.
The `Directory.Build.props` file is a trimmed derivative and retains the
upstream Authors/Company/Copyright metadata.

Round-3 changes worth knowing for attribution/redistribution:

* `DownloaderFactory` and `Downloader` now construct the downloader/record task explicitly instead
  of through `ActivatorUtilities` (patches 0002/0003); `IProcessingPipelineBuilderExtensions`
  constructs the built-in pipeline rules explicitly (patch 0008).
* `ScriptTagBody` JSON conversion was rewritten with `System.Text.Json` reader/writer calls instead
  of Newtonsoft.Json/JsonSubTypes reflection (patch 0009). Newtonsoft.Json and JsonSubTypes remain
  NuGet dependencies for type/attribute references in the vendored code, but the engine no longer
  calls their serializer.
* `XmlFlvFile` (which constructs an `XmlSerializer`) is annotated as unreferenced/dynamic-code
  dependent and is not reachable from the engine (patch 0010); it is trimmed from NativeAOT builds.
* The Flv project now references Microsoft.Extensions.DependencyInjection 10.0.16 and Serilog
  4.4.2 (patch 0006), both released under their original licenses (MIT / Apache-2.0).

## Third-party dependencies and licenses

The full package inventory, versions, copyright lines, update procedure and the StructLinq license
text are in `DEPENDENCIES.md`. The runtime payload uses MIT-licensed Microsoft.Extensions.* /
Newtonsoft.Json / JsonSubTypes / FastHashes / StructLinq / Microsoft.Bcl.HashCode components,
Apache-2.0 Serilog, BSD-3-Clause Polly, and the MIT-licensed .NET runtime (hostfxr layout). The
build script copies `NOTICE.md`, `DEPENDENCIES.md`, `LICENSE-BililiveRecorder` and the repository's
GPL-3.0-or-later `LICENSE` into every built layout under `licenses/`.

**StructLinq** (NuGet 0.28.1, used by `BililiveRecorder.Flv`): the NuGet package metadata declares
no license and the package contains no license file. The upstream repository
https://github.com/reegeek/StructLinq (NuGet author `Reegeek`) is MIT-licensed; its LICENSE text
("MIT License, Copyright (c) 2019") is reproduced in `DEPENDENCIES.md`. Until upstream publishes a
license, treat StructLinq as MIT with that attribution and keep its license text in redistributed
notices.
