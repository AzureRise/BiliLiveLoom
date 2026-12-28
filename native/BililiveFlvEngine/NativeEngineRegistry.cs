using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

namespace BililiveFlvEngine
{
    internal static class NativeStatus
    {
        public const int Ok = 0;
        public const int Busy = 1;
        public const int InvalidArgument = -1;
        public const int InvalidHandle = -2;
        public const int Internal = -3;
    }

    /// <summary>
    /// Handle/lifetime state for one native recording session.
    ///
    /// Invariants (all state guarded by NativeEngineRegistry.Gate):
    ///  * Handle ids are monotonic and never reused. The dictionary owns the
    ///    context until it is released.
    ///  * closing=true means release was requested: no new callbacks are started.
    ///  * freed=true is set in the same critical section that removes the handle
    ///    from the registry, only when the recording task has completed and
    ///    inFlight == 0. After that no callback can start and no host callback is
    ///    still executing.
    ///  * inFlight counts callbacks that have been admitted (state checked and
    ///    counter incremented) but whose host callback has not returned yet.
    /// </summary>
    internal sealed class NativeContext
    {
        internal readonly IntPtr callback;
        internal readonly IntPtr userData;
        internal FlvRecording? recording;
        internal bool closing;
        internal bool freed;
        internal bool completed;
        internal int inFlight;

        [ThreadStatic]
        private static int callbackDepth;

        internal static bool IsInCallback => callbackDepth > 0;

        internal NativeContext(IntPtr callback, IntPtr userData)
        {
            this.callback = callback;
            this.userData = userData;
        }

        internal void Attach(FlvRecording value)
        {
            lock (NativeEngineRegistry.Gate)
            {
                this.recording = value;
            }

            // Mark completion as soon as the facade task ends. The final "stopped"
            // callback is emitted before the task completes, so this flag can only
            // turn true after the last callback has returned.
            _ = value.Completion.ContinueWith(
                _ =>
                {
                    lock (NativeEngineRegistry.Gate)
                    {
                        this.completed = true;
                        Monitor.PulseAll(NativeEngineRegistry.Gate);
                    }
                },
                CancellationToken.None,
                TaskContinuationOptions.ExecuteSynchronously,
                TaskScheduler.Default);
        }

        internal void Abandon()
        {
            lock (NativeEngineRegistry.Gate)
            {
                this.closing = true;
                this.freed = true;
            }
        }

        internal unsafe void OnEvent(EngineEvent evt)
        {
            if (this.callback == IntPtr.Zero)
                return;

            lock (NativeEngineRegistry.Gate)
            {
                if (this.freed || this.closing || this.completed)
                    return;
                if (this.recording?.Completion.IsCompleted == true)
                    return;
                this.inFlight++;
            }

            var previousDepth = callbackDepth;
            callbackDepth = previousDepth + 1;
            try
            {
                var bytes = JsonSerializer.SerializeToUtf8Bytes(evt, EngineJsonContext.Default.EngineEvent);
                fixed (byte* pointer = bytes)
                {
                    ((delegate* unmanaged[Cdecl]<int, byte*, int, IntPtr, void>)this.callback)((int)evt.Type, pointer, bytes.Length, this.userData);
                }
            }
            catch
            {
                // Managed-side exceptions (JSON, marshalling) are swallowed. Native
                // callbacks must not unwind native/C++ exceptions across this boundary;
                // that is part of the host contract in blf_engine.h.
            }
            finally
            {
                callbackDepth = previousDepth;
                lock (NativeEngineRegistry.Gate)
                {
                    this.inFlight--;
                    if (this.inFlight == 0)
                        Monitor.PulseAll(NativeEngineRegistry.Gate);
                }
            }
        }
    }

    internal static class NativeEngineRegistry
    {
        private const int ReleaseWaitMs = 2000;

        internal static readonly object Gate = new();
        private static readonly Dictionary<ulong, NativeContext> Contexts = new();
        private static long nextHandle;

        public static int Start(RecordingOptions options, IntPtr callback, IntPtr userData, out ulong handle, out string? error)
        {
            handle = 0;
            error = null;
            NativeContext? context = null;
            try
            {
                var id = (ulong)Interlocked.Increment(ref nextHandle);
                context = new NativeContext(callback, userData);
                var recording = FlvRecording.Start(options, context.OnEvent);
                context.Attach(recording);
                lock (Gate)
                {
                    Contexts.Add(id, context);
                }
                context = null; // ownership moved to the registry
                handle = id;
                return NativeStatus.Ok;
            }
            catch (ArgumentException ex)
            {
                error = ex.Message;
                return NativeStatus.InvalidArgument;
            }
            catch (InvalidOperationException ex)
            {
                error = ex.Message;
                return NativeStatus.InvalidArgument;
            }
            catch (Exception ex)
            {
                error = ex.ToString();
                return NativeStatus.Internal;
            }
            finally
            {
                context?.Abandon();
            }
        }

        public static int Stop(ulong handle)
        {
            try
            {
                NativeContext ctx;
                lock (Gate)
                {
                    if (!Contexts.TryGetValue(handle, out ctx!) || ctx.freed)
                        return NativeStatus.InvalidHandle;
                    if (ctx.closing || ctx.completed || ctx.recording?.Completion.IsCompleted == true)
                        return NativeStatus.Ok;
                }

                try { ctx.recording?.Stop(); } catch { /* already disposed */ }
                return NativeStatus.Ok;
            }
            catch
            {
                return NativeStatus.Internal;
            }
        }

        public static int Cut(ulong handle)
        {
            try
            {
                NativeContext ctx;
                lock (Gate)
                {
                    if (!Contexts.TryGetValue(handle, out ctx!) || ctx.freed)
                        return NativeStatus.InvalidHandle;
                    if (ctx.closing || ctx.completed || ctx.recording?.Completion.IsCompleted == true)
                        return NativeStatus.Ok;
                }

                try { ctx.recording?.Cut(); } catch { /* already disposed */ }
                return NativeStatus.Ok;
            }
            catch
            {
                return NativeStatus.Internal;
            }
        }

        public static int Wait(ulong handle, int timeoutMs)
        {
            try
            {
                FlvRecording? recording;
                lock (Gate)
                {
                    if (!Contexts.TryGetValue(handle, out var ctx) || ctx.freed)
                        return NativeStatus.InvalidHandle;
                    recording = ctx.recording;
                }

                if (recording == null)
                    return NativeStatus.Internal;

                var timeout = timeoutMs < 0 ? Timeout.Infinite : timeoutMs;
                return recording.Completion.Wait(timeout) ? NativeStatus.Ok : NativeStatus.Busy;
            }
            catch
            {
                return NativeStatus.Internal;
            }
        }

        /// <summary>
        /// 0 = freed (no future/in-flight callbacks; handle is now invalid);
        /// 1 = busy (closing was requested; handle is still valid; call again later);
        /// negative = error incl. invalid handle on a second/concurrent release.
        /// Never blocks when called from inside a callback.
        /// </summary>
        public static int Release(ulong handle)
        {
            try
            {
                NativeContext ctx;
                FlvRecording? recording;
                bool shouldStop;
                lock (Gate)
                {
                    if (!Contexts.TryGetValue(handle, out ctx!) || ctx.freed)
                        return NativeStatus.InvalidHandle;
                    ctx.closing = true; // suppress new callbacks from now on
                    recording = ctx.recording;
                    shouldStop = !(ctx.completed || recording?.Completion.IsCompleted == true);
                }

                if (shouldStop)
                {
                    // Do not call Stop(): it emits "stopping" and would wait on the
                    // event-delivery gate if a host callback is currently executing.
                    // Release must stay bounded; the closing flag already suppresses
                    // any further delivery.
                    try { recording?.StopForRelease(); } catch { /* already disposed */ }
                }

                // Re-entrant release (from inside a callback) must never wait: this
                // thread is itself part of inFlight, so waiting would deadlock.
                if (NativeContext.IsInCallback)
                    return NativeStatus.Busy;

                var stopwatch = Stopwatch.StartNew();
                lock (Gate)
                {
                    while (true)
                    {
                        if (ctx.freed)
                            return NativeStatus.InvalidHandle;

                        if ((ctx.completed || ctx.recording?.Completion.IsCompleted == true) && ctx.inFlight == 0)
                        {
                            // Safe: recording done and no host callback is executing.
                            Contexts.Remove(handle);
                            ctx.freed = true;
                            return NativeStatus.Ok;
                        }

                        var remaining = ReleaseWaitMs - (int)stopwatch.ElapsedMilliseconds;
                        if (remaining <= 0)
                            return NativeStatus.Busy;
                        Monitor.Wait(Gate, remaining);
                    }
                }
            }
            catch
            {
                return NativeStatus.Internal;
            }
        }
    }
}
