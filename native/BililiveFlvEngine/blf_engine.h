/*
 * blf_engine.h - native ABI for BiliLiveLoom's in-process BililiveRecorder FLV engine.
 *
 * ABI version: 2 (win-x64 prototype). All exports use the Windows x64 C calling
 * convention. Callbacks are invoked as C functions and must not throw/unwind
 * native or C++ exceptions across the boundary.
 *
 * Lifetime and threading contract
 * -------------------------------
 * Handles
 *   - A blf_handle is an opaque, monotonically increasing id (never a pointer or
 *     GC handle) and is never reused within the process. 0 is never valid.
 *   - blf_engine_start returns a new handle. After blf_engine_release returns
 *     BLF_OK the handle is invalid forever; every subsequent call (including a
 *     second release) returns BLF_ERR_INVALID_HANDLE. A stale handle can never
 *     alias another session.
 *
 * Events
 *   - A callback may fire before blf_engine_start returns: the "starting" state
 *     event is emitted synchronously on the calling thread inside start.
 *   - Callbacks may run on any .NET/engine thread. They are serialized per handle
 *     (one at a time), except that a callback may synchronously cause a nested
 *     callback on the same thread: for example, blf_engine_stop called from a
 *     callback emits the "stopping" state event before stop returns. Hosts must
 *     tolerate recursion and must not block inside a callback.
 *   - Event JSON is UTF-8, NOT NUL-terminated. The pointer is valid only for the
 *     duration of that callback; copy the bytes if they must outlive it. The JSON
 *     length is passed explicitly. Input strings (url, paths, options_json) are
 *     copied by the callee and only need to be valid for the duration of the call.
 *   - The final event is StateChanged "stopped" (unless release was requested
 *     first). No event is delivered after it and none is delivered once the
 *     recording completes: when blf_engine_wait returns 0 (or start's Completion
 *     has ended) there are no future or in-flight callbacks for that handle.
 *   - Progress events are only emitted after the "recording" state event.
 *   - Callbacks for repair (blf_engine_repair) are synchronous on the caller's
 *     thread and are not interleaved with a handle's callbacks.
 *
 * Stop / cut / wait
 *   - blf_engine_stop and blf_engine_cut do not wait for the session to finish
 *     and are safe from any thread, including from inside a callback. stop emits
 *     the "stopping" state event synchronously, so it may wait for a callback
 *     already executing on another thread to return; callbacks must be short and
 *     non-blocking. cut only sets a split flag. After completion both are no-ops
 *     returning BLF_OK. Cancellation covers DNS/TCP/TLS connect, response
 *     headers and streaming reads.
 *   - blf_engine_wait blocks up to timeout_ms. timeout_ms < 0 waits indefinitely.
 *     Returns BLF_OK (0) when completed, BLF_BUSY (1) on timeout, or a negative
 *     error (invalid handle/internal). Waiting never frees the handle.
 *
 * Release (the only operation that destroys the handle)
 *   - blf_engine_release first marks the handle "closing", which suppresses all
 *     new callbacks, and requests stop through an internal path that emits no
 *     events and does not wait on the event-delivery gate. It then waits up to
 *     ~2 seconds for the recording to complete and for in-flight callbacks to
 *     return.
 *       BLF_OK (0):     handle removed and invalidated; no future or in-flight
 *                       callbacks. Safe to free user_data and any callback state.
 *       BLF_BUSY (1):   not yet safe. The handle remains valid and no new callbacks
 *                       will be delivered. Call wait and release again later. The
 *                       host MUST keep user_data alive until release returns OK.
 *       negative:       invalid handle (already released) or internal error.
 *   - When called from inside a callback, release never blocks: it marks closing,
 *     requests stop and returns BLF_BUSY immediately. This avoids a self-deadlock.
 *     A later non-reentrant release call (after wait/completion) frees the handle.
 *   - Concurrent releases are allowed; at most one returns BLF_OK, the others see
 *     BLF_ERR_INVALID_HANDLE once the handle has been freed.
 *
 * Empty trailing parts
 *   - Upstream auto-split can create a final part with no media frames (it may
 *     still contain the FLV header, onMetaData, codec sequence headers and an
 *     end-of-sequence tag). Policy: FLAGGED, not suppressed or deleted. Every
 *     PartClosed event has "hasMedia" (true if there is at least one AVC NALU /
 *     AAC raw / non-AVC,non-AAC media frame; false if none; null when the probe
 *     fails). Parts with hasMedia == false should be ignored or removed by the host.
 *
 * Status codes (also used as blf_engine_repair return values, where >= 0 means
 * the number of output parts):
 */
#ifndef BLF_ENGINE_H
#define BLF_ENGINE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define BLF_ABI_VERSION 2

enum blf_status {
    BLF_OK = 0,
    BLF_BUSY = 1,                    /* wait timeout / release not yet safe */
    BLF_ERR_INVALID_ARGUMENT = -1,   /* null/invalid argument, bad path, bad JSON, output-base collision */
    BLF_ERR_INVALID_HANDLE = -2,     /* unknown, stale or already released handle */
    BLF_ERR_INTERNAL = -3            /* unexpected managed-side failure */
};

enum blf_event_type {
    BLF_EVENT_STATE_CHANGED = 1,     /* state: starting | recording | stopping | stopped | ... */
    BLF_EVENT_PART_OPENED = 2,       /* path (actual full path), relativePath, sessionId */
    BLF_EVENT_PART_CLOSED = 3,       /* path, fileSize, durationSeconds, hasMedia */
    BLF_EVENT_ERROR = 4,             /* state, message, exception (recoverable warnings included) */
    BLF_EVENT_PROGRESS = 5,          /* currentFileSize, fileTimestampMs, ... */
    BLF_EVENT_SESSION_ENDED = 6,
    BLF_EVENT_REPAIR_FINISHED = 7    /* message = bounded FixResult JSON */
};

/* Event JSON uses camelCase EngineEvent fields:
 *   type, engineSessionId, sessionId, state, path, relativePath, fileSize,
 *   durationSeconds, fileOpenTime, fileCloseTime, hasMedia, currentFileSize,
 *   totalOutputBytes, totalInputBytes, fileTimestampMs, sessionTimestampMs,
 *   outputVideoFrames, outputAudioFrames, message, exception.
 * Null fields are omitted. Times are ISO-8601 strings; sizes in bytes; durations
 * in seconds; timestamps in milliseconds.
 *
 * options_json is an optional JSON object using camelCase RecordingOptions keys:
 *   url, outputBasePath, cookie, headers (string[]), maxDurationMinutes,
 *   maxSizeMegabytes, timeoutWatchdogMs, connectTimeoutMs, useSystemProxy, proxy,
 *   splitOnScriptTag, disableSplitOnH264AnnexB, audioOnly.
 * The url / output_base arguments override the JSON values when non-NULL.
 * output_base must be an absolute path and must not already have
 * <stem>_PARTnnn<ext> files; upstream names parts <stem>_PART000<ext>, _PART001, ...
 * and overwrites with FileMode.Create otherwise.
 *
 * Empty-part policy: PartClosed.hasMedia == false flags a part with no media frames.
 * The file stays on disk; the engine neither suppresses the event nor deletes it.
 *
 * Error taxonomy: errors are delivered as BLF_EVENT_ERROR with a "state" string
 * ("engine-start-failed", "engine-repair-failed", "recording-error",
 * "upstream-log", ...). Some upstream warnings are recoverable and still arrive
 * as error events; hosts should key off state/message, not assume fatal.
 */

typedef uint64_t blf_handle;

/* json_utf8/json_len are valid only for this callback invocation (not NUL-terminated). */
typedef void (*blf_event_callback)(int event_type, const char* json_utf8, int json_len, void* user_data);

/* ABI version (currently 2). */
int blf_engine_version(void);

/*
 * Start a recording session. Non-blocking once the handle is returned.
 * callback may be NULL (events are then dropped). On success returns BLF_OK and
 * writes a non-zero handle; on failure *out_handle is 0 and a negative status is
 * returned (an Error event is also delivered when a callback was supplied).
 * "starting" may be delivered before this function returns.
 */
int blf_engine_start(const char* url,
                     const char* output_base,
                     const char* options_json,
                     blf_event_callback callback,
                     void* user_data,
                     blf_handle* out_handle);

/* Graceful stop. Non-blocking; no-op returning BLF_OK after completion. */
int blf_engine_stop(blf_handle handle);

/* Manual cut: the next processed tag group opens a new part. Non-blocking. */
int blf_engine_cut(blf_handle handle);

/* Wait for completion: BLF_OK=completed, BLF_BUSY=timeout, negative=error. */
int blf_engine_wait(blf_handle handle, int timeout_ms);

/*
 * Release the handle. BLF_OK means the handle is freed and no callbacks for it
 * will ever run again. BLF_BUSY means release was deferred: the handle stays
 * valid, no new callbacks will be delivered, in-flight callbacks may still be
 * running; keep user_data alive and call wait/release again. Never blocks when
 * called from inside a callback (returns BLF_BUSY).
 */
int blf_engine_release(blf_handle handle);

/*
 * Synchronous FLV repair: reads input_path and writes <output_base>.fix_pNNN.flv.
 * Returns the number of output parts (>= 0) or a negative blf_status. callback
 * may be NULL; BLF_EVENT_REPAIR_FINISHED carries a bounded FixResult JSON in
 * EngineEvent.message (comments capped by the engine). Cancellation is not
 * exposed in this synchronous ABI; no handle/lifetime state is involved.
 */
int blf_engine_repair(const char* input_path,
                      const char* output_base,
                      blf_event_callback callback,
                      void* user_data);

#ifdef __cplusplus
}
#endif

#endif /* BLF_ENGINE_H */
