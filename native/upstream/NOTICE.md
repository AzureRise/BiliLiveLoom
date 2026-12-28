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
under `patches/`, generated and `git apply`-verified by `scripts/generate-upstream-patches.ps1`.
The `Directory.Build.props` file is a trimmed derivative and retains the
upstream Authors/Company/Copyright metadata.

NuGet dependencies used by the prototype include Serilog, Polly,
Newtonsoft.Json and StructLinq. StructLinq's package metadata does not
declare a license; its upstream repository is MIT-licensed. A license
audit is required before this prototype is shipped.
