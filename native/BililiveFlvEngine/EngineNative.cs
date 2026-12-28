// Native C ABI (version 2). Callable from a hostfxr-hosted .NET runtime (JIT)
// and, when a native linker is available, from a NativeAOT shared library built
// from this same project. The public contract is in blf_engine.h.
//
// Design notes:
//  * Handles are monotonic uint64 ids, never reused, looked up in a registry.
//    They are not GC handles / pointers, so a stale handle can never alias a
//    different session.
//  * blf_engine_start registers a NativeContext before returning; callbacks may
//    already fire before start returns ("starting" is emitted on the caller's
//    thread inside start).
//  * The facade serializes callbacks, emits "stopped" last, and emits nothing
//    after completion. The registry adds a second gate: after release is
//    requested no new callbacks start, and the handle is only freed when the
//    recording completed and no callback is in flight.
//  * Every export catches managed exceptions; no managed exception may cross the
//    unmanaged boundary. Native callbacks likewise must not throw/unwind.
using System;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Threading.Tasks;

namespace BililiveFlvEngine
{
    public static unsafe class EngineNative
    {
        private const int AbiVersion = 2;

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_version", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_version() => AbiVersion;

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_start", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_start(
            byte* url,
            byte* outputBase,
            byte* optionsJson,
            IntPtr callback,
            IntPtr userData,
            ulong* outHandle)
        {
            if (outHandle == null)
                return NativeStatus.InvalidArgument;
            *outHandle = 0;

            try
            {
                RecordingOptions? options = null;
                var json = ReadUtf8(optionsJson);
                if (!string.IsNullOrWhiteSpace(json))
                {
                    try
                    {
                        options = JsonSerializer.Deserialize(json, EngineJsonContext.Default.RecordingOptions);
                    }
                    catch (JsonException ex)
                    {
                        RaiseError(callback, userData, "engine-start-failed", "Invalid optionsJson: " + ex.Message);
                        return NativeStatus.InvalidArgument;
                    }
                }

                options ??= new RecordingOptions();
                if (url != null)
                    options.Url = ReadUtf8(url);
                if (outputBase != null)
                    options.OutputBasePath = ReadUtf8(outputBase);

                if (string.IsNullOrWhiteSpace(options.Url))
                {
                    RaiseError(callback, userData, "engine-start-failed", "url is required");
                    return NativeStatus.InvalidArgument;
                }
                if (string.IsNullOrWhiteSpace(options.OutputBasePath))
                {
                    RaiseError(callback, userData, "engine-start-failed", "outputBase is required");
                    return NativeStatus.InvalidArgument;
                }

                var status = NativeEngineRegistry.Start(options, callback, userData, out var handle, out var error);
                if (status != NativeStatus.Ok)
                {
                    RaiseError(callback, userData, "engine-start-failed", error ?? "start failed");
                    return status;
                }

                *outHandle = handle;
                return NativeStatus.Ok;
            }
            catch (Exception ex)
            {
                RaiseError(callback, userData, "engine-start-failed", ex.ToString());
                return NativeStatus.Internal;
            }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_stop", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_stop(ulong handle)
        {
            try { return NativeEngineRegistry.Stop(handle); }
            catch { return NativeStatus.Internal; }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_cut", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_cut(ulong handle)
        {
            try { return NativeEngineRegistry.Cut(handle); }
            catch { return NativeStatus.Internal; }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_wait", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_wait(ulong handle, int timeoutMs)
        {
            try { return NativeEngineRegistry.Wait(handle, timeoutMs); }
            catch { return NativeStatus.Internal; }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_release", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_release(ulong handle)
        {
            try { return NativeEngineRegistry.Release(handle); }
            catch { return NativeStatus.Internal; }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_repair", CallConvs = new[] { typeof(CallConvCdecl) })]
        public static int blf_engine_repair(byte* inputPath, byte* outputBase, IntPtr callback, IntPtr userData)
        {
            try
            {
                var input = ReadUtf8(inputPath);
                var output = ReadUtf8(outputBase);
                if (string.IsNullOrWhiteSpace(input) || string.IsNullOrWhiteSpace(output))
                {
                    RaiseError(callback, userData, "engine-repair-failed", "inputPath and outputBase are required");
                    return NativeStatus.InvalidArgument;
                }

                var result = Task.Run(() => FlvFixer.FixAsync(input, output)).GetAwaiter().GetResult();
                RaiseEvent(callback, userData, new EngineEvent
                {
                    Type = EngineEventType.RepairFinished,
                    Path = result.OutputPaths.Count > 0 ? result.OutputPaths[0] : null,
                    FileSize = result.OutputBytes,
                    // Bounded by FlvFixer: comments are capped; see FixResult.
                    Message = JsonSerializer.Serialize(result, EngineJsonContext.Default.FixResult),
                });
                return result.OutputPaths.Count;
            }
            catch (Exception ex)
            {
                RaiseError(callback, userData, "engine-repair-failed", ex.ToString());
                return NativeStatus.Internal;
            }
        }

        private static void RaiseError(IntPtr callback, IntPtr userData, string state, string message)
        {
            RaiseEvent(callback, userData, new EngineEvent
            {
                Type = EngineEventType.Error,
                State = state,
                Message = message,
                Severity = "error",
                Fatal = true,
            });
        }

        private static void RaiseEvent(IntPtr callback, IntPtr userData, EngineEvent evt)
        {
            if (callback == IntPtr.Zero)
                return;
            evt.Severity ??= "info";
            try
            {
                var bytes = JsonSerializer.SerializeToUtf8Bytes(evt, EngineJsonContext.Default.EngineEvent);
                fixed (byte* pointer = bytes)
                {
                    ((delegate* unmanaged[Cdecl]<int, byte*, int, IntPtr, void>)callback)((int)evt.Type, pointer, bytes.Length, userData);
                }
            }
            catch
            {
                // Swallow managed-side failures; native callbacks must not throw.
            }
        }

        private static string ReadUtf8(byte* value)
            => value == null ? string.Empty : Marshal.PtrToStringUTF8((IntPtr)value) ?? string.Empty;
    }
}
