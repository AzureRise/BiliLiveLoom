// Phase-0 harness: proves the extracted engine works in-process against a local
// HTTP-FLV server, and exercises the FLV repair pipeline.
//
// Usage: BililiveFlvEngine.Harness.exe [fixturesDir] [workDir]
using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading.Channels;
using BililiveFlvEngine;

var fixturesDir = args.Length > 0 ? Path.GetFullPath(args[0]) : Path.Combine(AppContext.BaseDirectory, "fixtures");
var workDir = args.Length > 1
    ? Path.GetFullPath(args[1])
    : Path.Combine(Path.GetTempPath(), "bililive-flv-engine-harness-" + DateTime.UtcNow.ToString("yyyyMMdd-HHmmss"));
Directory.CreateDirectory(workDir);

var tinyPath = Path.Combine(fixturesDir, "tiny.flv");
var samplePath = Path.Combine(fixturesDir, "sample20s.flv");
if (!File.Exists(tinyPath) || !File.Exists(samplePath))
{
    Console.Error.WriteLine($"Missing fixtures in {fixturesDir} (need tiny.flv and sample20s.flv)");
    return 2;
}

var tinyBytes = File.ReadAllBytes(tinyPath);
var sampleBytes = File.ReadAllBytes(samplePath);
var failures = new List<string>();

void Check(bool condition, string name)
{
    if (condition)
        Console.WriteLine($"  PASS  {name}");
    else
    {
        Console.WriteLine($"  FAIL  {name}");
        failures.Add(name);
    }
}

Console.WriteLine($"fixtures: {fixturesDir}");
Console.WriteLine($"workdir : {workDir}");
Console.WriteLine($"dotnet  : {Environment.Version}");

// ---------------------------------------------------------------------------
// 1. Basic recording: start, receive PartOpened/PartClosed with real paths and
//    sizes, progress, SessionEnded, and "stopped".
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 1. record tiny.flv ===");
{
    var outDir = Path.Combine(workDir, "basic");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer();
    var options = new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    };
    var recording = FlvRecording.Start(options, probe.OnEvent);
    await PushAllAsync(server, tinyBytes);
    server.Complete();

    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(20));
    Check(completed, "session completed within 20s");

    var events = probe.Snapshot();
    var opened = events.Where(e => e.Type == EngineEventType.PartOpened).ToList();
    var closed = events.Where(e => e.Type == EngineEventType.PartClosed).ToList();
    var states = events.Where(e => e.Type == EngineEventType.StateChanged).Select(e => e.State).ToList();
    var expectedPath = Path.Combine(outDir, "stream_PART000.flv");

    Check(opened.Count == 1, $"exactly one PartOpened (got {opened.Count})");
    Check(closed.Count == 1, $"exactly one PartClosed (got {closed.Count})");
    Check(opened.Count == 1 && Path.GetFullPath(opened[0].Path!) == Path.GetFullPath(expectedPath),
        "PartOpened.Path is the actual output part path (stream_PART000.flv)");
    Check(opened.Count == 1 && File.Exists(opened[0].Path), "opened part exists on disk");
    if (closed.Count == 1 && File.Exists(closed[0].Path))
    {
        var diskLength = new FileInfo(closed[0].Path!).Length;
        Check(closed[0].FileSize == diskLength, $"PartClosed.FileSize ({closed[0].FileSize}) == on-disk length ({diskLength})");
        Check(closed[0].DurationSeconds > 1.5, $"PartClosed.DurationSeconds ({closed[0].DurationSeconds:F2}) reflects fixture duration");
        Check(closed[0].SessionId == opened[0].SessionId, "part events share the same upstream SessionId");
    }
    Check(File.Exists(expectedPath) && HasFlvMagic(expectedPath), "output is an FLV file (magic present)");
    Check(events.Count(e => e.Type == EngineEventType.SessionEnded) == 1, "SessionEnded raised once");
    Check(events.Count(e => e.Type == EngineEventType.Progress) > 0, "Progress events received");
    Check(events.Any(e => e.Type == EngineEventType.Progress && e.CurrentFileSize > 0), "Progress carries non-zero file size");
    Check(events.Count(e => e.Type == EngineEventType.PartClosed && e.HasMedia == true) == 1, "PartClosed.HasMedia is true for a part with media");
    Check(states.Contains("starting") && states.Contains("recording") && states.Contains("stopped"),
        $"state events contain starting/recording/stopped (got {string.Join(",", states)})");
    var openedIndex = events.FindIndex(e => e.Type == EngineEventType.PartOpened);
    var closedIndex = events.FindIndex(e => e.Type == EngineEventType.PartClosed);
    Check(openedIndex >= 0 && closedIndex > openedIndex, "PartOpened precedes PartClosed");

    Console.WriteLine($"  output: {expectedPath} ({new FileInfo(expectedPath).Length} bytes)");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 2. Time segmentation (MaxDurationMinutes = 0.05 => 3 s per part).
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 2. time segmentation (3 s parts, 20 s fixture) ===");
{
    var outDir = Path.Combine(workDir, "time-split");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer();
    var options = new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
        MaxDurationMinutes = 0.05,
    };
    var recording = FlvRecording.Start(options, probe.OnEvent);
    await PushAllAsync(server, sampleBytes);
    server.Complete();
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(30));
    Check(completed, "session completed within 30s");

    var events = probe.Snapshot();
    var opened = events.Where(e => e.Type == EngineEventType.PartOpened).ToList();
    var closed = events.Where(e => e.Type == EngineEventType.PartClosed).ToList();
    Check(opened.Count >= 3, $"multiple parts opened (got {opened.Count})");
    Check(opened.Count == closed.Count, $"every opened part was closed (opened {opened.Count}, closed {closed.Count})");
    CheckPartsMatchDisk(opened, closed, Check, "time-split");
    Check(closed.Count >= 2 && closed[^1].HasMedia == false && closed.Take(closed.Count - 1).All(c => c.HasMedia == true),
        "empty trailing auto-split part is flagged (hasMedia=false) while media parts have hasMedia=true");
    Console.WriteLine($"  parts: {opened.Count}; files: {string.Join(", ", closed.Select(c => Path.GetFileName(c.Path) + "=" + c.FileSize))}");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 3. Size segmentation (MaxSizeMegabytes = 0.2).
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 3. size segmentation (0.2 MiB parts, 20 s fixture) ===");
{
    var outDir = Path.Combine(workDir, "size-split");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer();
    var options = new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
        MaxSizeMegabytes = 0.2,
    };
    var recording = FlvRecording.Start(options, probe.OnEvent);
    await PushAllAsync(server, sampleBytes);
    server.Complete();
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(30));
    Check(completed, "session completed within 30s");

    var events = probe.Snapshot();
    var opened = events.Where(e => e.Type == EngineEventType.PartOpened).ToList();
    var closed = events.Where(e => e.Type == EngineEventType.PartClosed).ToList();
    Check(opened.Count >= 2, $"multiple parts opened (got {opened.Count})");
    Check(opened.Count == closed.Count, $"every opened part was closed (opened {opened.Count}, closed {closed.Count})");
    CheckPartsMatchDisk(opened, closed, Check, "size-split");
    Check(closed.Count >= 2 && closed.Take(closed.Count - 1).All(c => c.FileSize > 150 * 1024), "non-final parts exceed ~0.15 MiB");
    Console.WriteLine($"  parts: {opened.Count}; files: {string.Join(", ", closed.Select(c => Path.GetFileName(c.Path) + "=" + c.FileSize))}");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 4. Manual cut while the HTTP stream is still open.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 4. manual cut ===");
{
    var outDir = Path.Combine(workDir, "manual-cut");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer();
    var options = new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    };
    var recording = FlvRecording.Start(options, probe.OnEvent);

    // The group reader emits a data group only at the next keyframe boundary
    // (~2 s in this fixture), so push 25% of the file (5 s) before expecting the
    // first part to open, exactly like the graceful-stop test below.
    var firstChunkBytes = sampleBytes.Length / 4;
    for (var offset = 0; offset < firstChunkBytes; offset += 16 * 1024)
        server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, firstChunkBytes - offset)).ToArray());
    var firstOpen = await probe.WaitForAsync(e => e.Type == EngineEventType.PartOpened, TimeSpan.FromSeconds(10));
    Check(firstOpen != null, "first part opened");
    await Task.Delay(150); // let the task settle waiting for more data
    recording.Cut();
    await Task.Delay(150); // let SplitRule flag be consumed by the next group
    for (var offset = firstChunkBytes; offset < sampleBytes.Length; offset += 16 * 1024)
        server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, sampleBytes.Length - offset)).ToArray());
    server.Complete();

    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(30));
    Check(completed, "session completed within 30s");
    var events = probe.Snapshot();
    var opened = events.Where(e => e.Type == EngineEventType.PartOpened).ToList();
    var closed = events.Where(e => e.Type == EngineEventType.PartClosed).ToList();
    Check(opened.Count >= 2, $"manual cut produced multiple parts (got {opened.Count})");
    Check(opened.Count == closed.Count, $"every opened part was closed (opened {opened.Count}, closed {closed.Count})");
    CheckPartsMatchDisk(opened, closed, Check, "manual-cut");
    Console.WriteLine($"  parts: {opened.Count}; files: {string.Join(", ", closed.Select(c => Path.GetFileName(c.Path) + "=" + c.FileSize))}");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 5. Graceful stop while the stream is idle/open.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 5. graceful stop ===");
{
    var outDir = Path.Combine(workDir, "stop");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer();
    var options = new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    };
    var recording = FlvRecording.Start(options, probe.OnEvent);

    var pushBytes = sampleBytes.Length / 4;
    for (var offset = 0; offset < pushBytes; offset += 16 * 1024)
        server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, pushBytes - offset)).ToArray());
    var firstOpen = await probe.WaitForAsync(e => e.Type == EngineEventType.PartOpened, TimeSpan.FromSeconds(10));
    Check(firstOpen != null, "part opened before stop");
    await Task.Delay(150);

    var stopwatch = Stopwatch.StartNew();
    recording.Stop();
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(15));
    stopwatch.Stop();
    Check(completed, $"session completed after Stop within 15s ({stopwatch.ElapsedMilliseconds} ms)");

    var events = probe.Snapshot();
    var opened = events.Where(e => e.Type == EngineEventType.PartOpened).ToList();
    var closed = events.Where(e => e.Type == EngineEventType.PartClosed).ToList();
    Check(events.Count(e => e.Type == EngineEventType.SessionEnded) == 1, "SessionEnded raised once on stop");
    Check(opened.Count == 1 && closed.Count == 1, $"open part was closed on stop (opened {opened.Count}, closed {closed.Count})");
    if (closed.Count == 1 && File.Exists(closed[0].Path))
    {
        var diskLength = new FileInfo(closed[0].Path!).Length;
        Check(closed[0].FileSize == diskLength, $"PartClosed.FileSize ({closed[0].FileSize}) == on-disk length ({diskLength}) after stop");
        Check(HasFlvMagic(closed[0].Path!), "partial output is still an FLV file");
    }
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 6. Error callback: unreachable FLV URL.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 6. error path (unreachable URL) ===");
{
    int closedPort;
    {
        var l = new TcpListener(IPAddress.Loopback, 0);
        l.Start();
        closedPort = ((IPEndPoint)l.LocalEndpoint).Port;
        l.Stop();
    }
    var outDir = Path.Combine(workDir, "error");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    var options = new RecordingOptions
    {
        Url = $"http://127.0.0.1:{closedPort}/live.flv",
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    };
    var recording = FlvRecording.Start(options, probe.OnEvent);
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(15));
    Check(completed, "failed start completes without hanging");
    var events = probe.Snapshot();
    Check(events.Any(e => e.Type == EngineEventType.Error), "Error event raised for failed start");
    Check(!events.Any(e => e.Type == EngineEventType.PartOpened), "no part opened for failed start");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 7. FLV repair on good and deliberately damaged inputs.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 7. FLV repair ===");
{
    var repairDir = Path.Combine(workDir, "repair");
    Directory.CreateDirectory(repairDir);

    var good = await FlvFixer.FixAsync(tinyPath, Path.Combine(repairDir, "tiny"));
    Check(good.OutputPaths.Count == 1, $"clean input -> one output (got {good.OutputPaths.Count})");
    Check(good.OutputPaths.All(File.Exists), "repair outputs exist");
    Check(good.OutputPaths.Count > 0 && HasFlvMagic(good.OutputPaths[0]), "repaired output has FLV magic");
    Check(good.OutputBytes > 0, $"repaired output non-empty ({good.OutputBytes} bytes)");
    Console.WriteLine($"  clean: outputs={good.OutputPaths.Count}, comments={good.ActionRequiredComments}, bytes={good.InputBytes}->{good.OutputBytes}");

    // Deliberately damaged: valid FLV header followed by the tag body twice,
    // producing a duplicate/backwards timestamp region in the middle.
    var header = tinyBytes.AsSpan(0, 13).ToArray();
    var body = tinyBytes.AsSpan(13).ToArray();
    var damagedInput = Path.Combine(repairDir, "damaged_input.flv");
    File.WriteAllBytes(damagedInput, header.Concat(body).Concat(body).ToArray());
    var damaged = await FlvFixer.FixAsync(damagedInput, Path.Combine(repairDir, "damaged"));
    Check(damaged.OutputPaths.Count >= 1 && damaged.OutputPaths.All(File.Exists), "damaged input repaired to FLV output(s)");
    Check(damaged.OutputPaths.Count > 0 && HasFlvMagic(damaged.OutputPaths[0]), "damaged repair output has FLV magic");
    Check(damaged.ActionRequiredComments > 0, $"damage detected by fixing pipeline ({damaged.ActionRequiredComments} action-required comments)");
    Console.WriteLine($"  damaged: outputs={damaged.OutputPaths.Count}, actionRequired={damaged.ActionRequiredComments}, unrepairable={damaged.UnrepairableComments}, jumps={damaged.TimestampJumpComments}, repeat={damaged.RepeatingDataComments}, bytes={damaged.InputBytes}->{damaged.OutputBytes}");
    foreach (var c in damaged.Comments.Take(5))
        Console.WriteLine($"    comment: {c}");

    // Truncated tail.
    var truncatedInput = Path.Combine(repairDir, "truncated_input.flv");
    File.WriteAllBytes(truncatedInput, tinyBytes.AsSpan(0, tinyBytes.Length - 300).ToArray());
    var truncated = await FlvFixer.FixAsync(truncatedInput, Path.Combine(repairDir, "truncated"));
    Check(truncated.OutputPaths.Count >= 1 && truncated.OutputPaths.All(File.Exists), "truncated input repaired to FLV output(s)");
    Console.WriteLine($"  truncated: outputs={truncated.OutputPaths.Count}, actionRequired={truncated.ActionRequiredComments}, bytes={truncated.InputBytes}->{truncated.OutputBytes}");

    // Repair comments are bounded; the totals still report everything observed.
    var capped = await FlvFixer.FixAsync(damagedInput, Path.Combine(repairDir, "damaged-capped"), maxRetainedComments: 2);
    Check(capped.Comments.Count <= 2 && capped.CommentsTruncated && capped.TotalCommentCount > capped.Comments.Count,
        $"repair comments are capped (retained {capped.Comments.Count} of {capped.TotalCommentCount}, truncated={capped.CommentsTruncated})");
}

// ---------------------------------------------------------------------------
// 8. Output-base safety: absolute path required, existing parts refuse overwrite,
//    helper returns unique absolute paths.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 8. output base validation / helper ===");
{
    var outDir = Path.Combine(workDir, "base-validation");
    Directory.CreateDirectory(outDir);

    var relativeRejected = false;
    try
    {
        FlvRecording.Start(new RecordingOptions { Url = "http://127.0.0.1:1/live.flv", OutputBasePath = "relative.flv" });
    }
    catch (ArgumentException) { relativeRejected = true; }
    Check(relativeRejected, "relative OutputBasePath is rejected");

    var collisionDir = Path.Combine(outDir, "collision");
    Directory.CreateDirectory(collisionDir);
    // Use a non-FLV extension: this is only an overwrite guard fixture and must
    // not be picked up by the ffprobe validation pass over generated FLVs.
    File.WriteAllBytes(Path.Combine(collisionDir, "stream_PART000.bin"), new byte[] { 1 });
    var collisionRejected = false;
    try
    {
        FlvRecording.Start(new RecordingOptions { Url = "http://127.0.0.1:1/live.flv", OutputBasePath = Path.Combine(collisionDir, "stream.bin") });
    }
    catch (InvalidOperationException) { collisionRejected = true; }
    Check(collisionRejected, "existing <stem>_PARTnnn files make Start refuse to overwrite");

    var helper1 = FlvRecording.CreateOutputBasePath(outDir, "stream");
    var helper2 = FlvRecording.CreateOutputBasePath(outDir, "stream");
    Check(Path.IsPathFullyQualified(helper1) && helper1.StartsWith(outDir, StringComparison.OrdinalIgnoreCase) && helper1.EndsWith(".flv", StringComparison.OrdinalIgnoreCase),
        "CreateOutputBasePath returns an absolute .flv base under the directory");
    Check(helper1 != helper2, "CreateOutputBasePath returns unique values");
}

// ---------------------------------------------------------------------------
// 9. Stop while DNS/TCP connect or HTTP response headers are pending.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 9. stop during connect/response headers ===");
{
    var outDir = Path.Combine(workDir, "stop-connecting");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer(hangBeforeHeaders: true);
    var recording = FlvRecording.Start(new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    }, probe.OnEvent);

    var connected = await Task.WhenAny(server.Connected.Task, Task.Delay(5000)) == server.Connected.Task;
    Check(connected, "test server accepted the connection and withholds response headers");
    await Task.Delay(150);
    var sw = Stopwatch.StartNew();
    recording.Stop();
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(5));
    sw.Stop();
    Check(completed, $"Stop while awaiting headers completes promptly ({sw.ElapsedMilliseconds} ms)");
    Check(sw.ElapsedMilliseconds < 2000, "Stop during connect did not wait for the 10 s connect timeout");
    Check(!probe.Snapshot().Any(e => e.Type == EngineEventType.PartOpened), "no part opened for an aborted connect");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 10. Configurable connect/response-header timeout.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 10. configurable connect timeout ===");
{
    var outDir = Path.Combine(workDir, "connect-timeout");
    Directory.CreateDirectory(outDir);
    var probe = new Probe();
    await using var server = new FlvTestServer(hangBeforeHeaders: true);
    var sw = Stopwatch.StartNew();
    var recording = FlvRecording.Start(new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
        ConnectTimeoutMs = 300,
    }, probe.OnEvent);
    var connected = await Task.WhenAny(server.Connected.Task, Task.Delay(5000)) == server.Connected.Task;
    Check(connected, "test server accepted the connection and withholds response headers");
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(5));
    sw.Stop();
    Check(completed, $"connect timeout=300 ms ends the session ({sw.ElapsedMilliseconds} ms)");
    Check(sw.ElapsedMilliseconds < 4000, "session ended far before the default 10 s timeout");
    Check(!probe.Snapshot().Any(e => e.Type == EngineEventType.PartOpened), "no part opened for a timed-out connect");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 11. A throwing managed event callback must not break recording/completion.
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 11. throwing managed callback ===");
{
    var outDir = Path.Combine(workDir, "throwing-callback");
    Directory.CreateDirectory(outDir);
    await using var server = new FlvTestServer();
    var recording = FlvRecording.Start(new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    }, _ => throw new InvalidOperationException("host callback failure"));
    await PushAllAsync(server, tinyBytes);
    server.Complete();
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(20));
    Check(completed, "recording completes despite a throwing managed callback");
    var part = Path.Combine(outDir, "stream_PART000.flv");
    Check(File.Exists(part) && HasFlvMagic(part), "part still written when callbacks throw");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 11b. Calling Stop() from inside the final "stopped" callback must not emit a
//      nested "stopping" after it (stopped is always the last event).
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 11b. stop from inside the final stopped callback ===");
{
    var outDir = Path.Combine(workDir, "stop-from-stopped");
    Directory.CreateDirectory(outDir);
    await using var server = new FlvTestServer();
    FlvRecording? recording = null;
    var events = new List<EngineEvent>();
    var stopCalledInStopped = false;
    recording = FlvRecording.Start(new RecordingOptions
    {
        Url = server.Url,
        OutputBasePath = Path.Combine(outDir, "stream.flv"),
    }, e =>
    {
        lock (events) events.Add(e);
        if (e.Type == EngineEventType.StateChanged && e.State == "stopped")
        {
            stopCalledInStopped = true;
            recording!.Stop();
        }
    });
    await PushAllAsync(server, tinyBytes);
    server.Complete();
    var completed = await recording.WaitAsync(TimeSpan.FromSeconds(20));
    Check(completed, "recording completes when Stop is called from inside the stopped callback");
    Check(stopCalledInStopped, "stopped callback ran");
    var snapshot = events.ToList();
    Check(snapshot.Count > 0 && snapshot[^1].Type == EngineEventType.StateChanged && snapshot[^1].State == "stopped",
        "stopped is the final event");
    Check(!snapshot.Any(e => e.Type == EngineEventType.StateChanged && e.State == "stopping"),
        "calling Stop from the stopped callback does not emit a nested stopping event");
    await recording.DisposeAsync();
}

// ---------------------------------------------------------------------------
// 12. Native ABI lifecycle tests (native-export harness through function pointers).
// ---------------------------------------------------------------------------
Console.WriteLine("\n=== 12. native ABI lifecycle ===");
await AbiTests.RunAsync(Check, workDir, tinyBytes, sampleBytes);

Console.WriteLine();
{
    var self = Process.GetCurrentProcess();
    Console.WriteLine($"process: peakWorkingSet={self.PeakWorkingSet64 / 1048576.0:F1} MiB, currentWorkingSet={self.WorkingSet64 / 1048576.0:F1} MiB, managedHeap={GC.GetTotalMemory(false) / 1048576.0:F1} MiB");
}
if (failures.Count == 0)
{
    Console.WriteLine("ALL CHECKS PASSED");
    return 0;
}
Console.WriteLine($"{failures.Count} CHECK(S) FAILED:");
foreach (var f in failures)
    Console.WriteLine($"  - {f}");
return 1;

// ---------------------------------------------------------------------------
// local helpers
// ---------------------------------------------------------------------------
static bool HasFlvMagic(string path)
{
    if (!File.Exists(path)) return false;
    var head = new byte[3];
    using var fs = File.OpenRead(path);
    return fs.Read(head, 0, 3) == 3 && head[0] == (byte)'F' && head[1] == (byte)'L' && head[2] == (byte)'V';
}

static void CheckPartsMatchDisk(List<EngineEvent> opened, List<EngineEvent> closed, Action<bool, string> check, string label)
{
    var openedPaths = opened.Select(e => Path.GetFullPath(e.Path!)).ToList();
    var closedPaths = closed.Select(e => Path.GetFullPath(e.Path!)).ToList();
    check(openedPaths.SequenceEqual(closedPaths), $"{label}: opened and closed paths are identical and in order");
    check(closedPaths.Distinct().Count() == closedPaths.Count, $"{label}: part paths are distinct");
    var allExist = openedPaths.All(p => File.Exists(p));
    check(allExist, $"{label}: every part path exists on disk");
    var sizesMatch = closed.All(e => File.Exists(e.Path) && new FileInfo(e.Path!).Length == e.FileSize);
    check(sizesMatch, $"{label}: every PartClosed.FileSize equals the on-disk length");
}

static async Task PushAllAsync(FlvTestServer server, byte[] data, int chunkSize = 16 * 1024, int delayMs = 0)
{
    for (var offset = 0; offset < data.Length; offset += chunkSize)
    {
        server.Enqueue(data.AsSpan(offset, Math.Min(chunkSize, data.Length - offset)).ToArray());
        if (delayMs > 0)
            await Task.Delay(delayMs);
    }
}

sealed class Probe
{
    private readonly object gate = new();
    private readonly List<EngineEvent> events = new();
    private long lastPrintedProgressSize = -1;

    public void OnEvent(EngineEvent e)
    {
        lock (this.gate)
        {
            this.events.Add(e);
        }

        // Keep the transcript readable: progress is recorded in full but only
        // printed when it is the initial event or the file grew by >= 128 KiB.
        if (e.Type == EngineEventType.Progress)
        {
            if (this.lastPrintedProgressSize >= 0 && e.CurrentFileSize - this.lastPrintedProgressSize < 128 * 1024)
                return;
            this.lastPrintedProgressSize = e.CurrentFileSize;
        }
        Console.WriteLine("    " + Format(e));
    }

    public List<EngineEvent> Snapshot()
    {
        lock (this.gate)
        {
            return new List<EngineEvent>(this.events);
        }
    }

    public async Task<EngineEvent?> WaitForAsync(Func<EngineEvent, bool> predicate, TimeSpan timeout)
    {
        var sw = Stopwatch.StartNew();
        while (sw.Elapsed < timeout)
        {
            var hit = this.Snapshot().FirstOrDefault(predicate);
            if (hit is not null)
                return hit;
            await Task.Delay(20);
        }
        return null;
    }

    private static string Format(EngineEvent e) => e.Type switch
    {
        EngineEventType.StateChanged => $"[state] {e.State}",
        EngineEventType.PartOpened => $"[part-opened] {e.Path} (session {e.SessionId})",
        EngineEventType.PartClosed => $"[part-closed] {e.Path} size={e.FileSize} duration={e.DurationSeconds:F2}s hasMedia={e.HasMedia} (session {e.SessionId})",
        EngineEventType.SessionEnded => $"[session-ended] {e.SessionId}",
        EngineEventType.Progress => $"[progress] file={e.CurrentFileSize}B totalOut={e.TotalOutputBytes}B fileTs={e.FileTimestampMs:F0}ms vFrames={e.OutputVideoFrames} aFrames={e.OutputAudioFrames}",
        EngineEventType.Error => $"[error] {e.State}: {e.Message}",
        _ => $"[{e.Type}] {e.Message}",
    };
}

/// <summary>
/// Minimal HTTP/1.1 server: one FLV response per connection, body pulled from a
/// channel. The test controls exactly when bytes become available, which makes
/// cut/stop deterministic. A completed channel ends the HTTP response (EOF).
/// </summary>
sealed class FlvTestServer : IAsyncDisposable
{
    private readonly TcpListener listener;
    private readonly Channel<byte[]> channel = Channel.CreateUnbounded<byte[]>();
    private readonly CancellationTokenSource cts = new();
    private readonly Task acceptLoop;
    private readonly bool hangBeforeHeaders;

    public FlvTestServer(bool hangBeforeHeaders = false)
    {
        this.hangBeforeHeaders = hangBeforeHeaders;
        this.listener = new TcpListener(IPAddress.Loopback, 0);
        this.listener.Start();
        this.Port = ((IPEndPoint)this.listener.LocalEndpoint).Port;
        this.acceptLoop = Task.Run(this.AcceptLoopAsync);
    }

    public int Port { get; }

    public string Url => $"http://127.0.0.1:{this.Port}/live.flv";

    /// <summary>Completes when a client has sent its request headers.</summary>
    public TaskCompletionSource Connected { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);

    public void Enqueue(byte[] chunk) => this.channel.Writer.TryWrite(chunk);

    public void Complete() => this.channel.Writer.TryComplete();

    private async Task AcceptLoopAsync()
    {
        try
        {
            while (!this.cts.IsCancellationRequested)
            {
                var client = await this.listener.AcceptTcpClientAsync(this.cts.Token).ConfigureAwait(false);
                _ = Task.Run(() => this.ServeAsync(client));
            }
        }
        catch (OperationCanceledException) { }
        catch (ObjectDisposedException) { }
        catch (SocketException) { }
    }

    private async Task ServeAsync(TcpClient client)
    {
        using (client)
        {
            try
            {
                var stream = client.GetStream();
                var buffer = new byte[4096];
                var request = new StringBuilder();
                while (!request.ToString().Contains("\r\n\r\n", StringComparison.Ordinal))
                {
                    var n = await stream.ReadAsync(buffer.AsMemory(), this.cts.Token).ConfigureAwait(false);
                    if (n == 0) return;
                    request.Append(Encoding.ASCII.GetString(buffer, 0, n));
                }
                this.Connected.TrySetResult();

                if (this.hangBeforeHeaders)
                {
                    // Hold the TCP connection open without sending response headers.
                    // Used to prove that Stop/release/timeout cancel the connect and
                    // response-header phase, not just streaming reads.
                    await Task.Delay(Timeout.Infinite, this.cts.Token).ConfigureAwait(false);
                    return;
                }

                var header = Encoding.ASCII.GetBytes(
                    "HTTP/1.1 200 OK\r\n" +
                    "Content-Type: video/x-flv\r\n" +
                    "Cache-Control: no-cache\r\n" +
                    "Connection: close\r\n\r\n");
                await stream.WriteAsync(header, this.cts.Token).ConfigureAwait(false);
                await stream.FlushAsync(this.cts.Token).ConfigureAwait(false);

                await foreach (var chunk in this.channel.Reader.ReadAllAsync(this.cts.Token).ConfigureAwait(false))
                {
                    await stream.WriteAsync(chunk, this.cts.Token).ConfigureAwait(false);
                    await stream.FlushAsync(this.cts.Token).ConfigureAwait(false);
                }
            }
            catch (OperationCanceledException) { }
            catch (IOException) { }
            catch (ObjectDisposedException) { }
        }
    }

    public async ValueTask DisposeAsync()
    {
        this.cts.Cancel();
        this.channel.Writer.TryComplete();
        this.listener.Stop();
        try { await this.acceptLoop.ConfigureAwait(false); } catch { /* shutting down */ }
    }
}
