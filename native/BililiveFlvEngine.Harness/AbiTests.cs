// Native-export ABI tests. The harness is a .NET process, but it calls the same
// [UnmanagedCallersOnly] exports a C host or NativeAOT consumer would, through
// unmanaged function pointers, and receives events through an [UnmanagedCallersOnly]
// callback. This exercises the real handle/lifetime/cancel paths without hostfxr.
using System.Diagnostics;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using BililiveFlvEngine;

internal static class AbiTests
{
    private const int Ok = 0;
    private const int Busy = 1;
    private const int InvalidArgument = -1;
    private const int InvalidHandle = -2;

    private static readonly object EventGate = new();
    private static readonly List<AbiEvent> AllEvents = new();

    private static long reentrantHandle;
    private static int reentrantArmed;
    private static int reentrantResult = int.MinValue;
    private static readonly ManualResetEventSlim BlockingCallbackEntered = new(false);
    private static readonly ManualResetEventSlim BlockingCallbackRelease = new(false);
    private static int blockingPartOpened;

    private sealed record AbiEvent(int Type, string Json);

    public static async Task RunAsync(Action<bool, string> check, string workDir, string tinyPath, byte[] tinyBytes, byte[] sampleBytes)
    {
        check(Native.Version() == 2, $"ABI: version is 2 (got {Native.Version()})");

        // --- start, completion, stop/cut no-ops, release, double release, stale handle ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-basic");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer();
            var rc = Start(server.Url, Path.Combine(dir, "stream.flv"), out var h);
            check(rc == 0 && h != 0, "ABI: start returns BLF_OK and a non-zero handle");

            await PushAllAsync(server, tinyBytes);
            server.Complete();
            check(Native.Wait(h, 20000) == 0, "ABI: wait reports completion");

            var countAtCompletion = EventCount();
            check(Native.Stop(h) == Ok && Native.Cut(h) == Ok, "ABI: stop/cut after completion return BLF_OK");
            await Task.Delay(150);
            check(EventCount() == countAtCompletion, "ABI: no callbacks after completion (stop/cut are no-ops)");

            var events = Snapshot();
            var stoppedEvent = events.LastOrDefault(e => e.Type == 1 && Str(e, "state") == "stopped");
            check(stoppedEvent != null && Str(stoppedEvent, "endReason") == "upstream-ended" && Str(stoppedEvent, "severity") == "info",
                "ABI: final stopped event carries endReason=upstream-ended and severity=info");
            check(events.All(e => Str(e, "severity") != null), "ABI: every event carries severity");
            check(!events.Any(e => e.Type == 4), "ABI: normal stream EOF emits no Error events");
            var opened = events.Where(e => e.Type == 2).ToList();
            var closed = events.Where(e => e.Type == 3).ToList();
            check(opened.Count == 1 && closed.Count == 1, $"ABI: one PartOpened and one PartClosed (got {opened.Count}/{closed.Count})");
            if (closed.Count == 1)
            {
                var path = Str(closed[0], "path");
                var size = Long(closed[0], "fileSize");
                check(path != null && File.Exists(path) && new FileInfo(path).Length == size,
                    "ABI: PartClosed path and fileSize match the file on disk");
                check(Bool(closed[0], "hasMedia") == true, "ABI: PartClosed.hasMedia is true for a media part");
            }

            check(Native.Release(h) == Ok, "ABI: release after completion returns BLF_OK");
            check(Native.Release(h) == InvalidHandle, "ABI: double release returns BLF_ERR_INVALID_HANDLE");
            check(Native.Stop(h) == InvalidHandle && Native.Cut(h) == InvalidHandle && Native.Wait(h, 0) == InvalidHandle,
                "ABI: stale handle is rejected by stop/cut/wait");

            Reset();
            var rc2 = Start("http://127.0.0.1:1/live.flv", Path.Combine(dir, "second.flv"), out var h2);
            check(rc2 == 0 && h2 != 0 && h2 != h, "ABI: a new session gets a new handle id (no id reuse)");
            check(Native.Wait(h2, 10000) == 0, "ABI: second session (unreachable URL) completes");
            check(Native.Stop(h) == InvalidHandle, "ABI: old handle stays invalid while a new session is active");
            check(Native.Release(h2) == Ok, "ABI: second handle releases after completion");
        }

        // --- stop from another thread while streaming ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-stop");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer();
            check(Start(server.Url, Path.Combine(dir, "stream.flv"), out var h) == 0, "ABI: start (cross-thread stop scenario)");

            var first = sampleBytes.Length / 4;
            for (var offset = 0; offset < first; offset += 16 * 1024)
                server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, first - offset)).ToArray());
            var opened = await WaitForEventAsync(e => e.Type == 2, TimeSpan.FromSeconds(10));
            check(opened != null, "ABI: first part opened before cross-thread stop");

            var stopResult = int.MinValue;
            var thread = new Thread(() => { stopResult = Native.Stop(h); });
            thread.Start();
            thread.Join();
            check(stopResult == Ok, "ABI: stop from another thread returns BLF_OK");
            check(Native.Wait(h, 10000) == 0, "ABI: completion after cross-thread stop");

            var countAfterWait = EventCount();
            await Task.Delay(150);
            check(EventCount() == countAfterWait, "ABI: no callbacks after completion (cross-thread stop)");

            var closed = Snapshot().Where(e => e.Type == 3).ToList();
            check(closed.Count == 1, $"ABI: open part closed on stop (got {closed.Count})");
            if (closed.Count == 1)
            {
                var path = Str(closed[0], "path");
                var size = Long(closed[0], "fileSize");
                check(path != null && File.Exists(path) && new FileInfo(path).Length == size,
                    "ABI: PartClosed after cross-thread stop matches disk");
            }
            check(ReleaseUntilDone(h, 3000) == Ok, "ABI: release after cross-thread stop returns BLF_OK");
        }

        // --- cut from another thread ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-cut");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer();
            check(Start(server.Url, Path.Combine(dir, "stream.flv"), out var h) == 0, "ABI: start (cross-thread cut scenario)");

            var first = sampleBytes.Length / 4;
            for (var offset = 0; offset < first; offset += 16 * 1024)
                server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, first - offset)).ToArray());
            var opened = await WaitForEventAsync(e => e.Type == 2, TimeSpan.FromSeconds(10));
            check(opened != null, "ABI: first part opened before cross-thread cut");

            var cutResult = int.MinValue;
            var thread = new Thread(() => { cutResult = Native.Cut(h); });
            thread.Start();
            thread.Join();
            check(cutResult == Ok, "ABI: cut from another thread returns BLF_OK");

            for (var offset = first; offset < sampleBytes.Length; offset += 16 * 1024)
                server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, sampleBytes.Length - offset)).ToArray());
            server.Complete();
            check(Native.Wait(h, 30000) == 0, "ABI: completion after cross-thread cut");
            check(CountType(2) >= 2, $"ABI: cross-thread cut produced multiple parts (got {CountType(2)})");
            check(ReleaseUntilDone(h, 3000) == Ok, "ABI: release after cross-thread cut returns BLF_OK");
        }

        // --- release while connecting / waiting for response headers ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-release-connecting");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer(hangBeforeHeaders: true);
            check(Start(server.Url, Path.Combine(dir, "stream.flv"), out var h) == 0, "ABI: start (release-while-connecting scenario)");
            var connected = await Task.WhenAny(server.Connected.Task, Task.Delay(5000)) == server.Connected.Task;
            check(connected, "ABI: server accepted the connection and withholds response headers");
            await Task.Delay(150);

            var sw = Stopwatch.StartNew();
            var rc = Native.Release(h);
            while (rc == Busy && sw.ElapsedMilliseconds < 3000)
            {
                Native.Wait(h, 100);
                rc = Native.Release(h);
            }
            sw.Stop();
            check(rc == Ok, $"ABI: release while awaiting response headers frees the handle (rc={rc}, {sw.ElapsedMilliseconds} ms)");
            check(sw.ElapsedMilliseconds < 3000, "ABI: release during connect did not wait for the 10 s connect timeout");

            var countAfterRelease = EventCount();
            await Task.Delay(150);
            check(EventCount() == countAfterRelease, "ABI: no callbacks after release returned BLF_OK");
            check(Native.Stop(h) == InvalidHandle && Native.Release(h) == InvalidHandle, "ABI: handle is invalid after release-while-connecting");
        }

        // --- release while a stream is actively producing data and callbacks ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-release-streaming");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer();
            check(Start(server.Url, Path.Combine(dir, "stream.flv"), out var h) == 0, "ABI: start (release-while-streaming scenario)");

            var first = sampleBytes.Length / 4;
            for (var offset = 0; offset < first; offset += 16 * 1024)
                server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, first - offset)).ToArray());
            var opened = await WaitForEventAsync(e => e.Type == 2, TimeSpan.FromSeconds(10));
            check(opened != null, "ABI: first part opened before release-while-streaming");

            var producer = Task.Run(async () =>
            {
                for (var offset = first; offset < sampleBytes.Length; offset += 16 * 1024)
                    server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(16 * 1024, sampleBytes.Length - offset)).ToArray());
                server.Complete();
                await Task.CompletedTask;
            });
            await Task.Delay(30);

            var sw = Stopwatch.StartNew();
            var rc = Native.Release(h);
            while (rc == Busy && sw.ElapsedMilliseconds < 5000)
            {
                Native.Wait(h, 50);
                rc = Native.Release(h);
            }
            sw.Stop();
            check(rc == Ok, $"ABI: release while streaming frees the handle once safe (rc={rc}, {sw.ElapsedMilliseconds} ms)");
            var countAfterRelease = EventCount();
            await Task.Delay(150);
            check(EventCount() == countAfterRelease, "ABI: no callbacks after release returned BLF_OK while streaming");
            await producer;
            check(Native.Stop(h) == InvalidHandle, "ABI: handle invalid after release-while-streaming");
        }

        // --- reentrant release from inside a callback ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-reentrant-release");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer();
            check(Start(server.Url, Path.Combine(dir, "stream.flv"), out var h) == 0, "ABI: start (reentrant release scenario)");

            Interlocked.Exchange(ref reentrantHandle, (long)h);
            Volatile.Write(ref reentrantResult, int.MinValue);
            Volatile.Write(ref reentrantArmed, 1);

            await PushAllAsync(server, tinyBytes);
            server.Complete();
            var completed = await WaitUntilAsync(() => Native.Wait(h, 0) == 0, TimeSpan.FromSeconds(20));
            check(completed, "ABI: recording completes after a release request from inside a callback");
            check(Volatile.Read(ref reentrantResult) == Busy,
                $"ABI: reentrant release returned BLF_BUSY without deadlock (got {Volatile.Read(ref reentrantResult)})");

            check(ReleaseUntilDone(h, 4000) == Ok, "ABI: external release frees the handle after reentrant release");
            var countAfterRelease = EventCount();
            await Task.Delay(150);
            check(EventCount() == countAfterRelease, "ABI: no callbacks after external release (reentrant scenario)");
        }

        // --- release while a host callback is blocked on another thread ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-release-inflight");
            Directory.CreateDirectory(dir);
            await using var server = new FlvTestServer();
            check(Start(server.Url, Path.Combine(dir, "stream.flv"), out var h) == 0, "ABI: start (release-while-callback-in-flight scenario)");

            BlockingCallbackEntered.Reset();
            BlockingCallbackRelease.Reset();
            Volatile.Write(ref blockingPartOpened, 1);
            await PushAllAsync(server, tinyBytes);
            server.Complete();
            var entered = BlockingCallbackEntered.Wait(TimeSpan.FromSeconds(15));
            check(entered, "ABI: a PartOpened callback is executing and blocked");
            try
            {
                var releaseWatch = Stopwatch.StartNew();
                var rcWhileBlocked = Native.Release(h);
                releaseWatch.Stop();
                check(rcWhileBlocked == Busy, $"ABI: release while a callback is in flight returns BLF_BUSY (got {rcWhileBlocked}, {releaseWatch.ElapsedMilliseconds} ms)");
                var countWhileBlocked = EventCount();

                BlockingCallbackRelease.Set();
                check(Native.Wait(h, 10000) == 0, "ABI: recording completes after the blocked callback returns");
                check(ReleaseUntilDone(h, 5000) == Ok, "ABI: release succeeds once the in-flight callback has returned");
                await Task.Delay(150);
                check(EventCount() == countWhileBlocked, "ABI: no callbacks after the rejected release (closing suppresses further events)");
                check(Native.Stop(h) == InvalidHandle, "ABI: handle is invalid after the final release");
            }
            finally
            {
                // Never leave the engine callback thread blocked if a check failed.
                BlockingCallbackRelease.Set();
            }
        }

        // --- three concurrent sessions are independent ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-concurrent");
            Directory.CreateDirectory(dir);
            var servers = new List<FlvTestServer>();
            var handles = new List<ulong>();
            try
            {
                for (var i = 0; i < 3; i++)
                {
                    servers.Add(new FlvTestServer());
                    var rc = Start(servers[i].Url, Path.Combine(dir, $"stream{i}.flv"), out var handle);
                    check(rc == 0 && handle != 0, $"ABI: concurrent session {i} starts with its own handle");
                    handles.Add(handle);
                }

                var pushers = servers.Select(async server =>
                {
                    for (var offset = 0; offset < sampleBytes.Length; offset += 32 * 1024)
                    {
                        server.Enqueue(sampleBytes.AsSpan(offset, Math.Min(32 * 1024, sampleBytes.Length - offset)).ToArray());
                        await Task.Delay(5);
                    }
                    server.Complete();
                }).ToArray();
                await Task.WhenAll(pushers);

                var allCompleted = handles.All(h => Native.Wait(h, 30000) == 0);
                check(allCompleted, "ABI: all three concurrent sessions complete");

                var events = Snapshot();
                var opened = events.Where(e => e.Type == 2).ToList();
                var engineIds = opened.Select(e => Str(e, "engineSessionId")).Distinct().ToList();
                check(engineIds.Count == 3, $"ABI: concurrent sessions emit events under three distinct engineSessionIds (got {engineIds.Count})");
                var allSeparated = engineIds.All(id =>
                    events.Any(e => e.Type == 2 && Str(e, "engineSessionId") == id)
                    && events.Any(e => e.Type == 3 && Str(e, "engineSessionId") == id)
                    && events.Count(e => e.Type == 1 && Str(e, "engineSessionId") == id && Str(e, "state") == "stopped") == 1);
                check(allSeparated, "ABI: each concurrent session has its own part events and exactly one final stopped event");
                check(events.Count(e => e.Type == 1 && Str(e, "state") == "recording") == 3,
                    "ABI: each concurrent session emitted its own recording state");

                var first = handles[0];
                handles.RemoveAt(0);
                check(ReleaseUntilDone(first, 3000) == Ok, "ABI: first concurrent handle releases independently");
                check(handles.All(h => Native.Wait(h, 1000) == 0), "ABI: releasing one session does not disturb the others");
                foreach (var handle in handles)
                    check(ReleaseUntilDone(handle, 3000) == Ok, "ABI: remaining concurrent handle releases");
                check(Snapshot().All(e => e.Type != 4), "ABI: concurrent sessions emit no Error events");
            }
            finally
            {
                foreach (var server in servers)
                    await server.DisposeAsync();
            }
        }

        // --- synchronous repair: return value, RepairFinished JSON, failure taxonomy ---
        {
            Reset();
            var dir = Path.Combine(workDir, "abi-repair");
            Directory.CreateDirectory(dir);
            var inputArg = Path.Combine(workDir, "does-not-exist.bin");
            var outputBase = Path.Combine(dir, "missing");
            check(Native.Repair(inputArg, outputBase) < 0, "ABI: repair of a missing input returns a negative status");
            var failed = Snapshot().FirstOrDefault(e => e.Type == 4);
            check(failed != null && Str(failed, "state") == "engine-repair-failed" && Str(failed, "severity") == "error" && Bool(failed, "fatal") == true,
                "ABI: repair failure emits a fatal Error event (engine-repair-failed, severity=error, fatal=true)");

            Reset();
            check(Native.Repair(tinyPath, Path.Combine(dir, "tiny")) == 1, "ABI: repair returns the number of output parts");
            var events = Snapshot();
            check(!events.Any(e => e.Type == 1), "ABI: repair emits no StateChanged events");
            var finished = events.LastOrDefault(e => e.Type == 7);
            check(finished != null && Str(finished, "severity") == "info", "ABI: repair emits RepairFinished with severity=info");
            var message = finished == null ? null : Str(finished, "message");
            check(message != null && message.Contains("\"outputHasMedia\":[true]", StringComparison.Ordinal),
                "ABI: RepairFinished message carries FixResult JSON with outputHasMedia aligned to outputPaths");
        }

        // --- start validation: relative base rejected, Error event delivered, no handle ---
        {
            Reset();
            var rc = Start("http://127.0.0.1:1/live.flv", "relative.flv", out var h);
            check(rc == InvalidArgument && h == 0, "ABI: relative output base is rejected with BLF_ERR_INVALID_ARGUMENT and handle 0");
            var error = Snapshot().FirstOrDefault(e => e.Type == 4);
            check(error != null, "ABI: start validation failure emits an Error event");
            check(error != null && Str(error, "state") == "engine-start-failed" && Str(error, "severity") == "error" && Bool(error, "fatal") == true,
                "ABI: start validation error is fatal (engine-start-failed, severity=error, fatal=true)");
        }

        Console.WriteLine("  ABI lifecycle tests complete");
    }

    /// <summary>Unsafe thunk that owns the unmanaged function pointers.</summary>
    private static unsafe class Native
    {
        private static delegate* unmanaged[Cdecl]<int> versionFn;
        private static delegate* unmanaged[Cdecl]<byte*, byte*, byte*, IntPtr, IntPtr, ulong*, int> startFn;
        private static delegate* unmanaged[Cdecl]<ulong, int> stopFn;
        private static delegate* unmanaged[Cdecl]<ulong, int> cutFn;
        private static delegate* unmanaged[Cdecl]<ulong, int, int> waitFn;
        private static delegate* unmanaged[Cdecl]<ulong, int> releaseFn;
        private static delegate* unmanaged[Cdecl]<ulong, int> releaseFromCallback;
        private static delegate* unmanaged[Cdecl]<byte*, byte*, IntPtr, IntPtr, int> repairFn;

        static Native()
        {
            versionFn = &EngineNative.blf_engine_version;
            startFn = &EngineNative.blf_engine_start;
            stopFn = &EngineNative.blf_engine_stop;
            cutFn = &EngineNative.blf_engine_cut;
            waitFn = &EngineNative.blf_engine_wait;
            releaseFn = &EngineNative.blf_engine_release;
            releaseFromCallback = &EngineNative.blf_engine_release;
            repairFn = &EngineNative.blf_engine_repair;
        }

        internal static int Version() => versionFn();

        internal static int StartRaw(string url, string outputBase, string? optionsJson, out ulong handle)
        {
            var urlBytes = Encoding.UTF8.GetBytes(url + "\0");
            var baseBytes = Encoding.UTF8.GetBytes(outputBase + "\0");
            var optionBytes = optionsJson == null ? null : Encoding.UTF8.GetBytes(optionsJson + "\0");
            ulong localHandle = 0;
            int rc;
            fixed (byte* urlPointer = urlBytes)
            fixed (byte* basePointer = baseBytes)
            fixed (byte* optionPointer = optionBytes)
            {
                rc = startFn(urlPointer, basePointer, optionPointer, CallbackPointer(), IntPtr.Zero, &localHandle);
            }
            handle = localHandle;
            return rc;
        }

        internal static int Stop(ulong handle) => stopFn(handle);

        internal static int Cut(ulong handle) => cutFn(handle);

        internal static int Wait(ulong handle, int timeoutMs) => waitFn(handle, timeoutMs);

        internal static int Release(ulong handle) => releaseFn(handle);

        internal static int Repair(string inputPath, string outputBase)
        {
            var inputBytes = Encoding.UTF8.GetBytes(inputPath + "\0");
            var outputBytes = Encoding.UTF8.GetBytes(outputBase + "\0");
            fixed (byte* inputPointer = inputBytes)
            fixed (byte* outputPointer = outputBytes)
            {
                return repairFn(inputPointer, outputPointer, CallbackPointer(), IntPtr.Zero);
            }
        }

        private static IntPtr CallbackPointer()
        {
            delegate* unmanaged[Cdecl]<int, byte*, int, IntPtr, void> callback = &OnEvent;
            return (IntPtr)callback;
        }

        [UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
        private static void OnEvent(int type, byte* json, int jsonLength, IntPtr userData)
        {
            var text = json == null || jsonLength <= 0 ? string.Empty : Encoding.UTF8.GetString(new ReadOnlySpan<byte>(json, jsonLength));
            lock (AbiTests.EventGate)
            {
                AbiTests.AllEvents.Add(new AbiEvent(type, text));
            }

            if (type == 2 && Volatile.Read(ref AbiTests.blockingPartOpened) != 0 && Interlocked.Exchange(ref AbiTests.blockingPartOpened, 0) != 0)
            {
                AbiTests.BlockingCallbackEntered.Set();
                AbiTests.BlockingCallbackRelease.Wait(TimeSpan.FromSeconds(30));
            }

            if (type == 2 && Volatile.Read(ref AbiTests.reentrantArmed) != 0 && Interlocked.Exchange(ref AbiTests.reentrantArmed, 0) != 0)
            {
                var handle = (ulong)Interlocked.Read(ref AbiTests.reentrantHandle);
                var result = releaseFromCallback(handle);
                Volatile.Write(ref AbiTests.reentrantResult, result);
            }
        }
    }

    private static void Reset()
    {
        lock (EventGate)
        {
            AllEvents.Clear();
        }
        Volatile.Write(ref reentrantArmed, 0);
        Volatile.Write(ref reentrantResult, int.MinValue);
    }

    private static int Start(string url, string outputBase, out ulong handle) => Native.StartRaw(url, outputBase, null, out handle);

    private static async Task PushAllAsync(FlvTestServer server, byte[] data, int chunkSize = 16 * 1024)
    {
        for (var offset = 0; offset < data.Length; offset += chunkSize)
            server.Enqueue(data.AsSpan(offset, Math.Min(chunkSize, data.Length - offset)).ToArray());
        await Task.CompletedTask;
    }

    private static List<AbiEvent> Snapshot()
    {
        lock (EventGate)
        {
            return new List<AbiEvent>(AllEvents);
        }
    }

    private static int EventCount()
    {
        lock (EventGate)
        {
            return AllEvents.Count;
        }
    }

    private static int CountType(int type) => Snapshot().Count(e => e.Type == type);

    private static async Task<AbiEvent?> WaitForEventAsync(Func<AbiEvent, bool> predicate, TimeSpan timeout)
    {
        var sw = Stopwatch.StartNew();
        while (sw.Elapsed < timeout)
        {
            var hit = Snapshot().FirstOrDefault(predicate);
            if (hit is not null)
                return hit;
            await Task.Delay(15);
        }
        return null;
    }

    private static async Task<bool> WaitUntilAsync(Func<bool> condition, TimeSpan timeout)
    {
        var sw = Stopwatch.StartNew();
        while (sw.Elapsed < timeout)
        {
            if (condition())
                return true;
            await Task.Delay(15);
        }
        return condition();
    }

    private static int ReleaseUntilDone(ulong handle, int timeoutMs)
    {
        var sw = Stopwatch.StartNew();
        while (true)
        {
            var rc = Native.Release(handle);
            if (rc != Busy)
                return rc;
            if (sw.ElapsedMilliseconds >= timeoutMs)
                return rc;
            Native.Wait(handle, 50);
        }
    }

    private static string? Str(AbiEvent e, string name)
    {
        using var document = JsonDocument.Parse(e.Json);
        return document.RootElement.TryGetProperty(name, out var value) && value.ValueKind == JsonValueKind.String ? value.GetString() : null;
    }

    private static long Long(AbiEvent e, string name)
    {
        using var document = JsonDocument.Parse(e.Json);
        return document.RootElement.TryGetProperty(name, out var value) && value.TryGetInt64(out var number) ? number : 0;
    }

    private static bool? Bool(AbiEvent e, string name)
    {
        using var document = JsonDocument.Parse(e.Json);
        if (!document.RootElement.TryGetProperty(name, out var value))
            return null;
        return value.ValueKind switch
        {
            JsonValueKind.True => true,
            JsonValueKind.False => false,
            _ => null,
        };
    }
}
