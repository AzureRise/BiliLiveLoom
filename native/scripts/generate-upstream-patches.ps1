# Regenerates native/upstream/patches/*.patch and MANIFEST.md.
#
# The patches are standard `git apply -p1` patches against a clean checkout of the
# pinned upstream commit. They cover ONLY files whose content we changed (the
# vendoring layout, trimmed Core selection, Directory.Build.props, LICENSE and
# NOTICE are described in the manifest but are not upstream-content patches).
#
# Usage (Windows PowerShell 5.1+):
#   powershell -NoProfile -ExecutionPolicy Bypass -File native\scripts\generate-upstream-patches.ps1
#   ... -UpstreamRepo <path-to-kira-BililiveRecorder-checkout>
#
# Requires the read-only reference clone at reference/kira-BililiveRecorder (or -UpstreamRepo).
# The checkout must be at the pinned commit; pass -ExpectedCommit only when intentionally
# moving the snapshot (and update SNAPSHOT.md, Directory.Build.props docs and PHASE0.md).
[CmdletBinding()]
param(
    [string]$UpstreamRepo = '',
    [string]$ExpectedCommit = '952a7da9c1004482696062672c7f9c745cf7ebf4'
)

$ErrorActionPreference = 'Stop'
$native = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $native -Parent
$workspace = Split-Path $repo -Parent
if ([string]::IsNullOrWhiteSpace($UpstreamRepo)) {
    $UpstreamRepo = Join-Path $workspace 'reference\kira-BililiveRecorder'
}
if (-not (Test-Path (Join-Path $UpstreamRepo 'BililiveRecorder.Core'))) {
    throw "Upstream checkout not found: $UpstreamRepo"
}
$actualCommit = (& git -C $UpstreamRepo rev-parse HEAD 2>$null | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($actualCommit)) {
    throw "Not a git checkout (cannot read HEAD): $UpstreamRepo"
}
if ($actualCommit -ne $ExpectedCommit) {
    throw "Upstream checkout HEAD is $actualCommit but this patch set is pinned to $ExpectedCommit. Check out the pinned commit, or pass -ExpectedCommit when intentionally moving the snapshot."
}

$entries = @(
    [pscustomobject]@{
        Patch = '0001-IDownloader-connect-timeout.patch'
        Round = '2'
        Upstream = @('BililiveRecorder.Core\IDownloader.cs')
        Vendored = @('BililiveRecorder.Downloader\IDownloader.cs')
        Summary = 'Add ConnectTimeoutMs to DownloaderConfig so the DNS/TCP/TLS/response-header timeout is configurable (0 or negative = infinite).'
    },
    [pscustomobject]@{
        Patch = '0002-DownloaderFactory-drop-config-using.patch'
        Round = '1+3'
        Upstream = @('BililiveRecorder.Core\DownloaderFactory.cs')
        Vendored = @('BililiveRecorder.Downloader\DownloaderFactory.cs')
        Summary = 'Remove the unused BililiveRecorder.Core.Config.V3 using; construct Downloader explicitly instead of ActivatorUtilities.CreateInstance (trim/NativeAOT-safe).'
    },
    [pscustomobject]@{
        Patch = '0003-Downloader-logger-eventargs-dispose.patch'
        Round = '1+2+3'
        Upstream = @('BililiveRecorder.Core\Downloader.cs')
        Vendored = @('BililiveRecorder.Downloader\Downloader.cs')
        Summary = 'ForContext<Downloader> instead of Room; parameterless RecordSessionEndedEventArgs; Dispose requests stop of an in-flight record task; construct DownloaderRecordTask explicitly (resolve DI dependencies, no ActivatorUtilities.CreateFactory).'
    },
    [pscustomobject]@{
        Patch = '0004-DownloaderRecordTask-lifecycle-cancel-events.patch'
        Round = '1+2'
        Upstream = @('BililiveRecorder.Core\Recording\DownloaderRecordTask.cs')
        Vendored = @('BililiveRecorder.Downloader\Recording\DownloaderRecordTask.cs')
        Summary = 'SessionId fix; emit RecordFileOpening/RecordFileClosed/RecordSessionEnded; pass the session token into connect/headers/read; configurable connect timeout; dispose HttpClient/timer/CTS on every exit; dispose non-200 responses; late StopRecord is safe.'
    },
    [pscustomobject]@{
        Patch = '0005-Event-args-drop-IRoom.patch'
        Round = '1'
        Upstream = @(
            'BililiveRecorder.Core\Event\RecordEventArgsBase.cs',
            'BililiveRecorder.Core\Event\RecordFileOpeningEventArgs.cs',
            'BililiveRecorder.Core\Event\RecordFileClosedEventArgs.cs',
            'BililiveRecorder.Core\Event\RecordSessionStartedEventArgs.cs',
            'BililiveRecorder.Core\Event\RecordSessionEndedEventArgs.cs'
        )
        Vendored = @(
            'BililiveRecorder.Downloader\Event\RecordEventArgsBase.cs',
            'BililiveRecorder.Downloader\Event\RecordFileOpeningEventArgs.cs',
            'BililiveRecorder.Downloader\Event\RecordFileClosedEventArgs.cs',
            'BililiveRecorder.Downloader\Event\RecordSessionStartedEventArgs.cs',
            'BililiveRecorder.Downloader\Event\RecordSessionEndedEventArgs.cs'
        )
        Summary = 'Make downloader event args independent of IRoom/RoomConfig (parameterless constructors) and remove the unused SimpleWebhook using.'
    },
    [pscustomobject]@{
        Patch = '0006-Flv-csproj-retarget-net10.patch'
        Round = '1+3'
        Upstream = @('BililiveRecorder.Flv\BililiveRecorder.Flv.csproj')
        Vendored = @('BililiveRecorder.Flv\BililiveRecorder.Flv.csproj')
        Summary = 'Retarget the vendored Flv project from netstandard2.0 to net10.0 so NativeAOT does not fail with NETSDK1207; bump Microsoft.Extensions.DependencyInjection to 10.0.16 and Serilog to 4.4.2 (AOT-annotated releases; clear ILCompiler warnings).'
    },
    [pscustomobject]@{
        Patch = '0007-Flv-add-VersionStub.patch'
        Round = '1'
        Upstream = @('BililiveRecorder.Flv\VersionStub.cs')
        Vendored = @('BililiveRecorder.Flv\VersionStub.cs')
        Summary = 'New file replacing GitVersion.MsBuild-generated GitVersionInformation (only FullSemVer is used by FlvTagFileWriter).'
    },
    [pscustomobject]@{
        Patch = '0008-Flv-AOT-safe-pipeline-rules.patch'
        Round = '3'
        Upstream = @('BililiveRecorder.Flv\Pipeline\IProcessingPipelineBuilderExtensions.cs')
        Vendored = @('BililiveRecorder.Flv\Pipeline\IProcessingPipelineBuilderExtensions.cs')
        Summary = 'Construct the built-in pipeline rules explicitly instead of ActivatorUtilities.GetServiceOrCreateInstance (trim/NativeAOT-safe); ProcessingPipelineSettings is still resolved from DI; annotate AddRule<T> constructors for external callers.'
    },
    [pscustomobject]@{
        Patch = '0009-Flv-AOT-safe-script-json.patch'
        Round = '3'
        Upstream = @('BililiveRecorder.Flv\Amf\ScriptTagBody.cs')
        Vendored = @('BililiveRecorder.Flv\Amf\ScriptTagBody.cs')
        Summary = 'Replace the Newtonsoft.Json/JsonSubtypes reflection JSON conversion with a System.Text.Json reader/writer (used by duplicate-onMetaData and non-onMetaData diagnostics); tagged shape kept, nesting capped at 64.'
    },
    [pscustomobject]@{
        Patch = '0010-Flv-guard-XmlSerializer.patch'
        Round = '3'
        Upstream = @('BililiveRecorder.Flv\Xml\XmlFlvFile.cs')
        Vendored = @('BililiveRecorder.Flv\Xml\XmlFlvFile.cs')
        Summary = 'Annotate XmlFlvFile with RequiresUnreferencedCode/RequiresDynamicCode; XML export/import is not reachable from the engine and is trimmed from NativeAOT builds.'
    }
)

foreach ($entry in $entries) {
    if ($entry.Upstream.Count -ne $entry.Vendored.Count) {
        throw "Mapping count mismatch for $($entry.Patch)"
    }
    for ($i = 0; $i -lt $entry.Vendored.Count; $i++) {
        $src = Join-Path $native ('upstream\' + $entry.Vendored[$i])
        if (-not (Test-Path $src)) { throw "Vendored file missing: $src" }
    }
}

$patchesDir = Join-Path $native 'upstream\patches'
New-Item -ItemType Directory -Force -Path $patchesDir | Out-Null
Get-ChildItem $patchesDir -Filter *.patch -ErrorAction SilentlyContinue | Remove-Item -Force

$tmp = Join-Path $native 'artifacts\patchgen'
if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
New-Item -ItemType Directory -Force -Path $tmp | Out-Null

# The pinned reference checkout may be CRLF (core.autocrlf=true on Windows),
# while this repository stores vendored source as LF (.gitattributes eol=lf) and
# upstream's repository content is LF. Diffing a CRLF baseline against an LF
# overlay marks every line as changed; normalize both sides to LF in the temp
# repository so the generated patch set is checkout-independent. Byte-level
# CR removal preserves BOMs and all other content.
function Convert-ToLf([string]$Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    $converted = New-Object System.Collections.Generic.List[byte]
    for ($i = 0; $i -lt $bytes.Length; $i++) {
        if ($bytes[$i] -eq 13) {
            continue
        }
        $converted.Add($bytes[$i])
    }
    [IO.File]::WriteAllBytes($Path, $converted.ToArray())
}

try {
    & git -C $tmp init -q
    & git -C $tmp config core.autocrlf false
    & git -C $tmp config user.name 'BiliLiveLoom patch generator'
    & git -C $tmp config user.email 'patchgen@localhost'

    # 1. Baseline: pinned upstream content at the original paths.
    foreach ($entry in $entries) {
        for ($i = 0; $i -lt $entry.Upstream.Count; $i++) {
            $upstreamFile = Join-Path $UpstreamRepo $entry.Upstream[$i]
            if (Test-Path $upstreamFile) {
                $dst = Join-Path $tmp $entry.Upstream[$i]
                New-Item -ItemType Directory -Force -Path (Split-Path $dst) | Out-Null
                Copy-Item $upstreamFile $dst -Force
                Convert-ToLf $dst
            }
        }
    }
    & git -C $tmp add -A
    & git -C $tmp commit -q -m 'pinned upstream baseline'

    # 2. Overlay the vendored (patched) files at the upstream paths.
    foreach ($entry in $entries) {
        for ($i = 0; $i -lt $entry.Upstream.Count; $i++) {
            $src = Join-Path $native ('upstream\' + $entry.Vendored[$i])
            $dst = Join-Path $tmp $entry.Upstream[$i]
            New-Item -ItemType Directory -Force -Path (Split-Path $dst) | Out-Null
            Copy-Item $src $dst -Force
            Convert-ToLf $dst
        }
    }
    & git -C $tmp add -A

    # 3. One patch per logical change, relative to the upstream repo root (a/... b/...).
    $generated = @()
    foreach ($entry in $entries) {
        $patchPath = Join-Path $patchesDir $entry.Patch
        # Let git write the patch itself: piping through PowerShell would strip the
        # CR bytes from CRLF context lines and the patch would no longer apply.
        $diffArgs = @('diff', '--cached', '--no-color', "--output=$patchPath", '--') + $entry.Upstream
        $diff = & git -C $tmp @diffArgs
        if ($LASTEXITCODE -ne 0) { throw "git diff failed for $($entry.Patch)" }
        if ((-not (Test-Path $patchPath)) -or ((Get-Item $patchPath).Length -le 1)) {
            Remove-Item $patchPath -Force
            Write-Host "SKIP (no diff): $($entry.Patch)"
        }
        else {
            $generated += $entry
            Write-Host "WROTE $($entry.Patch)"
        }
    }

    # 4. Verify every generated patch applies cleanly to the baseline, in order.
    & git -C $tmp reset --hard -q HEAD
    foreach ($entry in $generated) {
        $patchPath = Join-Path $patchesDir $entry.Patch
        & git -C $tmp apply --check $patchPath
        if ($LASTEXITCODE -ne 0) { throw "git apply --check failed: $($entry.Patch)" }
        & git -C $tmp apply $patchPath
        if ($LASTEXITCODE -ne 0) { throw "git apply failed: $($entry.Patch)" }
    }
    Write-Host "Verified $($generated.Count) patch(es) apply cleanly to the pinned upstream tree."

    # 5. Regenerate MANIFEST.md.
    $upstreamCommit = ''
    try { $upstreamCommit = (& git -C $UpstreamRepo rev-parse HEAD 2>$null | Out-String).Trim() } catch { }

    $manifest = New-Object System.Text.StringBuilder
    [void]$manifest.AppendLine('# Upstream patch set')
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('Generated by `native/scripts/generate-upstream-patches.ps1`; do not edit by hand.')
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('- Upstream: https://github.com/kira1928/BililiveRecorder (`mod` branch)')
    # Deliberately no branch name here: detached-HEAD checkouts (CI) would otherwise
    # regenerate a different manifest than a local branch checkout.
    [void]$manifest.AppendLine("- Base commit used to generate these patches: ``$upstreamCommit``")
    [void]$manifest.AppendLine('- License: GNU GPL v3 (see `../LICENSE-BililiveRecorder` and `../NOTICE.md`)')
    [void]$manifest.AppendLine('- Apply with `git apply -p1 <patch>` from a clean checkout of the base commit, in numeric order. The generator runs `git apply --check` and then `git apply` for every patch against the pinned baseline; this is verified at generation time.')
    [void]$manifest.AppendLine("- The generator refuses to run unless the upstream checkout HEAD equals the pinned commit (``$ExpectedCommit``).")
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('| Patch | Round | Upstream path(s) | Purpose |')
    [void]$manifest.AppendLine('|---|---|---|---|')
    foreach ($entry in $generated) {
        $paths = ($entry.Upstream | ForEach-Object { '`' + ($_ -replace '\\', '/') + '`' }) -join '<br>'
        [void]$manifest.AppendLine("| ``$($entry.Patch)`` | $($entry.Round) | $paths | $($entry.Summary) |")
    }
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('## Vendoring-only changes (not content patches)')
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('- Snapshot layout: `BililiveRecorder.Flv/` (whole project) and `BililiveRecorder.Downloader/` (24 selected Core files under a new directory name). The vendored Core files correspond to the upstream paths in the table even though they live under `BililiveRecorder.Downloader/`; copy them back to `BililiveRecorder.Core/` before/after applying patches.')
    [void]$manifest.AppendLine('- `../Directory.Build.props`: trimmed derivative of the upstream repo-root props, providing LangVersion 11.0 + Nullable enable for Flv while retaining upstream Authors/Company/Copyright metadata. It intentionally drops GitVersion.MsBuild, analyzers and BannedSymbols.')
    [void]$manifest.AppendLine('- `../LICENSE-BililiveRecorder`: copy of the upstream GPL v3 text.')
    [void]$manifest.AppendLine('- `../NOTICE.md`: attribution and GPL note for the snapshot.')
    [void]$manifest.AppendLine('- Everything else from the upstream repo (other Core files, Web/Kestrel, Cli, ToolBox, WPF, webui, test data) is intentionally not vendored.')
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('## Update procedure')
    [void]$manifest.AppendLine('')
    [void]$manifest.AppendLine('1. Pick a new upstream commit, copy the Flv tree and the 24 downloader Core files again, then re-apply/carry the patches above (or rebase them on the new upstream).')
    [void]$manifest.AppendLine('2. Update the engine dependencies if upstream changed them (see `../../PHASE0.md`).')
    [void]$manifest.AppendLine('3. Re-run this generator (it updates the manifest, verifies that all patches still apply to the pinned checkout, and refuses to run unless HEAD equals the pinned commit).')
    [void]$manifest.AppendLine('4. Run `../scripts/run-phase0.ps1` (from `native/`) and require all harness/ffprobe/C-host checks to pass.')
    [void]$manifest.AppendLine('5. Run `../scripts/build-engine.ps1` (Auto/Aot/HostFxr); where MSVC is available also run `../scripts/verify-aot-host.ps1`. CI (`.github/workflows/native.yml`) runs the AOT build, harness, ffprobe validation, AOT host self-test and a regeneration-diff check of this patch set.')
    [void]$manifest.AppendLine('')
    # StringBuilder.AppendLine uses the platform newline; the repository stores
    # this generated document as LF, so write it with a stable newline.
    $manifestText = $manifest.ToString().Replace("`r`n", "`n").Replace("`r", "`n")
    [System.IO.File]::WriteAllText((Join-Path $patchesDir 'MANIFEST.md'), $manifestText, (New-Object System.Text.UTF8Encoding($false)))
    Write-Host "WROTE upstream/patches/MANIFEST.md"
}
finally {
    if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
}
