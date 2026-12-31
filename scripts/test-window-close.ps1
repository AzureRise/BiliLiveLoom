#requires -Version 7.2
# Only run trusted local builds. Each run owns a fresh executable and data
# directory. Window operations are restricted to each newly started process.
[CmdletBinding(DefaultParameterSetName = 'Binary')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Binary')][string]$Executable,
    [Parameter(Mandatory, ParameterSetName = 'Package')][string]$Archive,
    [ValidateRange(1, 30)][int]$TimeoutSeconds = 4
)
$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'Window close test requires Windows.' }
$work = Join-Path (Split-Path -Parent $PSScriptRoot) "target/window-close-$([guid]::NewGuid().ToString('N'))"
$null = New-Item -Path $work -ItemType Directory -Force
$exe = Join-Path $work 'BiliLiveLoom.exe'
if ($Archive) {
    $file = Get-Item -LiteralPath $Archive
    $expected = (Get-Content -LiteralPath "$($file.FullName).sha256" -TotalCount 1).Split(' ')[0]
    if ((Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash -ne $expected) {
        throw 'Bad archive checksum'
    }
    $zip = [IO.Compression.ZipFile]::OpenRead($file.FullName)
    try {
        $entry = $zip.GetEntry("$($file.BaseName)/BiliLiveLoom.exe")
        if (!$entry) { throw 'Missing application in ZIP' }
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $exe)
    } finally { $zip.Dispose() }
} else {
    Copy-Item -LiteralPath $Executable -Destination $exe
}
Write-Host "Testing isolated copy in $work"
if (!('BltCloseProbe' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class BltCloseProbe {
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string klass, string title);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern bool PostMessage(IntPtr window, uint msg, IntPtr wp, IntPtr lp);
    public static IntPtr Popup(IntPtr tray, uint process) {
        uint owner;
        uint thread=GetWindowThreadProcessId(tray,out owner);
        if (thread==0 || owner!=process) throw new InvalidOperationException("Test tray closed");
        IntPtr popup=IntPtr.Zero;
        while ((popup=FindWindowEx(IntPtr.Zero,popup,"#32768",null)) != IntPtr.Zero) {
            if (GetWindowThreadProcessId(popup,out owner)==thread && owner==process && IsWindowVisible(popup)) return popup;
        }
        return IntPtr.Zero;
    }
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint msg, IntPtr wp, IntPtr lp, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetMenuString(IntPtr menu, uint index, System.Text.StringBuilder text,int size,uint flags);
    [DllImport("user32.dll")] static extern uint GetMenuItemID(IntPtr menu,int position);
    public static void ChooseExit(IntPtr popup, IntPtr tray, uint process) {
        uint owner;
        if(GetWindowThreadProcessId(popup, out owner)==0 || owner!=process)
            throw new InvalidOperationException("Not the test menu");
        IntPtr menu;

        var name=new System.Text.StringBuilder(120);
        if (SendMessageTimeout(popup,0x01e1,IntPtr.Zero,IntPtr.Zero,2,1000,out menu)==IntPtr.Zero || menu==IntPtr.Zero)
            throw new InvalidOperationException("Test tray menu not ready");
        if(GetMenuString(menu,2,name,120,0x400)==0 || name.ToString()!="退出 BiliLiveLoom")
            throw new InvalidOperationException("Unexpected item in test tray: "+name);
        uint id=GetMenuItemID(menu,2);
        if (id!=2) throw new InvalidOperationException("Unexpected command ID");
        // Dismiss only this child's menu, then exercise the same Windows
        // command that selecting the identified menu item would dispatch.
        Send(process,tray,0x001f,0,0);
        for(int i=0;i<40 && Popup(tray,process)!=IntPtr.Zero;i++)
            System.Threading.Thread.Sleep(50);
        if (Popup(tray,process)!=IntPtr.Zero) throw new InvalidOperationException("Menu did not close");
        Send(process,tray,0x0111,(int)id,0);
    }
    public static IntPtr Tray(uint process) {
        IntPtr tray=IntPtr.Zero;
        while ((tray=FindWindowEx(IntPtr.Zero,tray,"BiliLiveLoomTrayWindow","BiliLiveLoom Tray")) != IntPtr.Zero) {
            uint owner;
            if (GetWindowThreadProcessId(tray,out owner)!=0 && owner==process) return tray;
        }
        throw new InvalidOperationException("Missing child tray");
    }
    public static void Send(uint process, IntPtr window, uint message, int wp, int lp) {
        uint owner;
        if(GetWindowThreadProcessId(window,out owner)==0 || owner!=process || !PostMessage(window,message,(IntPtr)wp,(IntPtr)lp))
            throw new InvalidOperationException("No matching test window");
    }
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr window);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
}
'@
}

function Test-WindowClose([string]$CloseBehavior, [string]$MinimizeBehavior) {
    $dir = Join-Path $work "$CloseBehavior-$MinimizeBehavior"
    # Portable mode resolves settings next to the EXE before BLT_DATA_DIR.
    $null = New-Item -ItemType Directory -Path (Join-Path $dir 'tools') -Force
    $binary = Join-Path $dir 'BiliLiveLoom.exe'
    $null = New-Item -ItemType HardLink -Path $binary -Target $exe
    @{
        close_behavior = $CloseBehavior
        minimize_behavior = $MinimizeBehavior
        auto_start_webhook = $false
    } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dir 'settings.json') -Encoding utf8NoBOM
    $env:BLT_DATA_DIR = $dir
    $log = Join-Path $dir 'stderr.log'
    $app = Start-Process -FilePath $binary -WorkingDirectory $dir -WindowStyle Hidden -RedirectStandardError $log -PassThru
    try {
        $clock = [Diagnostics.Stopwatch]::StartNew()
        do {
            Start-Sleep -Milliseconds 100
            $app.Refresh()
            if ($app.HasExited) { throw "Startup failed, see $log" }
            $window = $app.MainWindowHandle
        } while (($window -eq [IntPtr]::Zero -or $app.MainWindowTitle -ne 'BiliLiveLoom') -and $clock.Elapsed.TotalSeconds -lt 15)
        [uint32]$owner = 0
        if ($window -eq [IntPtr]::Zero -or ![BltCloseProbe]::GetWindowThreadProcessId($window, [ref]$owner) -or $owner -ne $app.Id) {
            throw "No visible main window belonging to child $($app.Id), see $log"
        }
        # Give startup probes and repaints time to finish. No other input
        # or background task should be needed to make this close take effect.
        Start-Sleep -Seconds 3
        $app.Refresh()
        if ($window -ne $app.MainWindowHandle -or $app.MainWindowTitle -ne 'BiliLiveLoom') {
            throw "Unexpected child window '$($app.MainWindowTitle)' ($window / $($app.MainWindowHandle))"
        }
        if (!(Test-Path -LiteralPath (Join-Path $dir 'instance.lock'))) { throw 'Wrong test data directory' }
        if ([BltCloseProbe]::IsIconic($window) -or ![BltCloseProbe]::IsWindowVisible($window)) {
            throw 'Test window was not initially visible'
        }
        $clock.Restart()
        if (!$app.CloseMainWindow()) { throw 'Could not send normal close request' }
        do {
            Start-Sleep -Milliseconds 75
            $app.Refresh()
            $state = if ($app.HasExited) {
                if ($app.ExitCode -ne 0) { throw "Exit code $($app.ExitCode), see $log" }
                'exit'
            } elseif (![BltCloseProbe]::GetWindowThreadProcessId($window, [ref]$owner) -or $owner -ne $app.Id) { 'window destroyed' }
            elseif (![BltCloseProbe]::IsWindowVisible($window)) { 'background' }
            elseif ([BltCloseProbe]::IsIconic($window)) { 'minimize' }
            else { 'visible' }
        } while ($state -ne $CloseBehavior -and !$app.HasExited -and $clock.Elapsed.TotalSeconds -lt $TimeoutSeconds)
        if ($state -eq $CloseBehavior -and $state -ne 'exit') {
            Start-Sleep -Milliseconds 800
            if ($app.HasExited) { $state = 'unexpected exit' }
            elseif (![BltCloseProbe]::GetWindowThreadProcessId($window, [ref]$owner) -or $owner -ne $app.Id) { $state = 'window destroyed' }
            elseif ($state -eq 'background' -and [BltCloseProbe]::IsWindowVisible($window)) { $state = 'visible' }
            elseif ($state -eq 'minimize' -and (![BltCloseProbe]::IsIconic($window) -or ![BltCloseProbe]::IsWindowVisible($window))) { $state = 'not minimized' }
        }
        Write-Host "close=$CloseBehavior minimize=$MinimizeBehavior result=$state after $($clock.ElapsedMilliseconds)ms"
        if ($state -eq 'background' -and $CloseBehavior -eq 'background') {
            # Deliver events only to the child window. Do not use SendKeys,
            # move the cursor or inject global keyboard input.
            $tray = [BltCloseProbe]::Tray($app.Id)
            foreach ($operation in @('WM_CLOSE','title-button','Alt+F4')) {
                [BltCloseProbe]::Send($app.Id,$tray,0x41a,0,0x202) # tray left button up
                $clock.Restart()
                while (![BltCloseProbe]::IsWindowVisible($window) -and $clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
                    Start-Sleep -Milliseconds 80
                }
                if (![BltCloseProbe]::IsWindowVisible($window)) { throw 'Tray restore did not show main window' }
                Start-Sleep -Milliseconds 1200
                if ($operation -eq 'WM_CLOSE') {
                    [BltCloseProbe]::Send($app.Id,$window,0x10,0,0)
                } elseif ($operation -eq 'Alt+F4') {
                    [BltCloseProbe]::Send($app.Id,$window,0x104,0x73,0x203e0001) # WM_SYSKEYDOWN, VK_F4, Alt context
                } else {
                    [BltCloseProbe]::Send($app.Id,$window,0x112,0xf060,0) # WM_SYSCOMMAND / SC_CLOSE
                }
                $clock.Restart()
                while ([BltCloseProbe]::IsWindowVisible($window) -and $clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
                    Start-Sleep -Milliseconds 80
                }
                if ($app.HasExited -or [BltCloseProbe]::IsWindowVisible($window)) { throw "Failed to hide with $operation (exited=$($app.HasExited), responding=$($app.Responding), minimized=$([BltCloseProbe]::IsIconic($window)))" }
                Write-Host "Tray restore and $operation close passed"
            }
            # Invoke only the named menu item in the verified child popup.
            [BltCloseProbe]::Send($app.Id,$tray,0x41a,0,0x205)
            $clock.Restart()
            do {
                Start-Sleep -Milliseconds 80
                $menu = [BltCloseProbe]::Popup($tray,$app.Id)
            } while ($menu -eq [IntPtr]::Zero -and $clock.Elapsed.TotalSeconds -lt $TimeoutSeconds)
            if ($menu -eq [IntPtr]::Zero) { throw 'Test tray popup not visible' }
            Start-Sleep -Milliseconds 200
            [BltCloseProbe]::ChooseExit($menu,$tray,$app.Id)
            if (!$app.WaitForExit(1000*$TimeoutSeconds) -or $app.ExitCode -ne 0) { throw 'Tray exit failed' }
            Write-Host 'Tray exit passed'
        }
        if ($state -ne $CloseBehavior) { Get-Content -LiteralPath $log -Tail 10 | Write-Host }
        return $state -eq $CloseBehavior
    } finally {
        # A tray or minimized test process intentionally remains alive.
        if (!$app.HasExited) { $app.Kill(); $app.WaitForExit() }
        $app.Dispose()
    }
}

$oldData = $env:BLT_DATA_DIR
$oldAuto = $env:BLT_NO_AUTO_RECORDER
try {
    $env:BLT_NO_AUTO_RECORDER = '1'
    $passed = @(
        Test-WindowClose 'background' 'minimize'
        Test-WindowClose 'minimize' 'exit'
        Test-WindowClose 'exit' 'minimize'
    )
    if ($passed -contains $false) { throw 'Window close regression detected' }
} finally {
    $env:BLT_DATA_DIR = $oldData
    $env:BLT_NO_AUTO_RECORDER = $oldAuto
}
