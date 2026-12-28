// Native C ABI prototype. These exports are callable both from a hostfxr-hosted
// .NET runtime (JIT) and, if a native linker is available, from a NativeAOT
// shared library built from this same project.
//
// ABI version 1 (all strings UTF-8, length-delimited JSON):
//   int  blf_engine_version(void);
//   int  blf_engine_start(const char* url, const char* outputBase, const char* optionsJson,
//                         void (*cb)(int eventType, const char* json, int jsonLen, void* userData),
//                         void* userData, void** outHandle);
//   void blf_engine_cut(void* handle);
//   void blf_engine_stop(void* handle);
//   int  blf_engine_wait(void* handle, int timeoutMs);   // 0 = completed, 1 = timeout, -1 = invalid
//   void blf_engine_release(void* handle);               // stop + wait(<=5s) + free
//   int  blf_engine_repair(const char* inputPath, const char* outputBase,
//                          cb, void* userData);           // >=0 output file count, <0 error
//
// Events are delivered on arbitrary .NET worker threads. The callback must be
// thread-safe, must not block for long, and must not throw across the boundary.
using System;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Threading.Tasks;

namespace BililiveFlvEngine
{
    public static unsafe class EngineNative
    {
        private const int AbiVersion = 1;

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_version")]
        public static int blf_engine_version() => AbiVersion;

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_start")]
        public static int blf_engine_start(
            byte* url,
            byte* outputBase,
            byte* optionsJson,
            IntPtr callback,
            IntPtr userData,
            IntPtr* outHandle)
        {
            if (outHandle == null)
                return -2;
            *outHandle = IntPtr.Zero;

            try
            {
                RecordingOptions? options = null;
                var json = ReadUtf8(optionsJson);
                if (!string.IsNullOrWhiteSpace(json))
                {
                    options = JsonSerializer.Deserialize(json, EngineJsonContext.Default.RecordingOptions);
                }
                options ??= new RecordingOptions();
                if (url != null) options.Url = ReadUtf8(url);
                if (outputBase != null && outputBase[0] != 0) options.OutputBasePath = ReadUtf8(outputBase);

                // Keep the function pointer alive by value in the closure.
                var cb = callback;
                var ud = userData;
                var recording = FlvRecording.Start(options, evt =>
                {
                    if (cb == IntPtr.Zero)
                        return;
                    var bytes = JsonSerializer.SerializeToUtf8Bytes(evt, EngineJsonContext.Default.EngineEvent);
                    fixed (byte* p = bytes)
                    {
                        ((delegate* unmanaged[Cdecl]<int, byte*, int, IntPtr, void>)cb)((int)evt.Type, p, bytes.Length, ud);
                    }
                });

                *outHandle = GCHandle.ToIntPtr(GCHandle.Alloc(recording));
                return 0;
            }
            catch (Exception ex)
            {
                RaiseError(callback, userData, "engine-start-failed", ex);
                return -1;
            }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_stop")]
        public static void blf_engine_stop(IntPtr handle)
        {
            if (TryGet(handle, out var recording))
                recording!.Stop();
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_cut")]
        public static void blf_engine_cut(IntPtr handle)
        {
            if (TryGet(handle, out var recording))
                recording!.Cut();
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_wait")]
        public static int blf_engine_wait(IntPtr handle, int timeoutMs)
        {
            if (!TryGet(handle, out var recording))
                return -1;
            try
            {
                return recording!.Completion.Wait(timeoutMs) ? 0 : 1;
            }
            catch
            {
                return -2;
            }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_release")]
        public static void blf_engine_release(IntPtr handle)
        {
            if (handle == IntPtr.Zero)
                return;
            try
            {
                if (TryGet(handle, out var recording))
                {
                    recording!.Stop();
                    try { recording.Completion.Wait(5000); } catch { /* best effort */ }
                }
            }
            finally
            {
                GCHandle.FromIntPtr(handle).Free();
            }
        }

        [UnmanagedCallersOnly(EntryPoint = "blf_engine_repair")]
        public static int blf_engine_repair(byte* inputPath, byte* outputBase, IntPtr callback, IntPtr userData)
        {
            try
            {
                var input = ReadUtf8(inputPath);
                var output = ReadUtf8(outputBase);
                if (string.IsNullOrWhiteSpace(input) || string.IsNullOrWhiteSpace(output))
                    return -3;

                var result = Task.Run(() => FlvFixer.FixAsync(input, output)).GetAwaiter().GetResult();
                // RepairFinished carries the full FixResult as JSON in EngineEvent.Message.
                RaiseEvent(callback, userData, new EngineEvent
                {
                    Type = EngineEventType.RepairFinished,
                    Path = result.OutputPaths.Count > 0 ? result.OutputPaths[0] : null,
                    FileSize = result.OutputBytes,
                    Message = JsonSerializer.Serialize(result, EngineJsonContext.Default.FixResult),
                });
                return result.OutputPaths.Count;
            }
            catch (Exception ex)
            {
                RaiseError(callback, userData, "engine-repair-failed", ex);
                return -1;
            }
        }

        private static void RaiseError(IntPtr callback, IntPtr userData, string state, Exception ex)
        {
            RaiseEvent(callback, userData, new EngineEvent
            {
                Type = EngineEventType.Error,
                State = state,
                Message = ex.Message,
                Exception = ex.ToString(),
            });
        }

        private static void RaiseEvent(IntPtr callback, IntPtr userData, EngineEvent evt)
        {
            if (callback == IntPtr.Zero)
                return;
            var bytes = JsonSerializer.SerializeToUtf8Bytes(evt, EngineJsonContext.Default.EngineEvent);
            fixed (byte* p = bytes)
            {
                ((delegate* unmanaged[Cdecl]<int, byte*, int, IntPtr, void>)callback)((int)evt.Type, p, bytes.Length, userData);
            }
        }

        private static bool TryGet(IntPtr handle, out FlvRecording? recording)
        {
            recording = null;
            if (handle == IntPtr.Zero)
                return false;
            if (GCHandle.FromIntPtr(handle).Target is not FlvRecording r)
                return false;
            recording = r;
            return true;
        }

        private static string ReadUtf8(byte* value)
            => value == null ? string.Empty : Marshal.PtrToStringUTF8((IntPtr)value) ?? string.Empty;
    }
}
