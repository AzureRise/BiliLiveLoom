//! In-process host for the embedded BililiveRecorder FLV engine.
//!
//! The engine is built from `native/BililiveFlvEngine` and exposes the C ABI
//! documented in `native/BililiveFlvEngine/blf_engine.h` (version 2). Two
//! hosting layouts are supported:
//!
//! * **NativeAOT** — a self-contained native DLL exporting the `blf_*`
//!   functions. Preferred for release builds.
//! * **hostfxr** — the managed engine assembly plus an app-local .NET runtime
//!   (`host/fxr/<version>` and `shared/Microsoft.NETCore.App/<version>`).
//!   Used as a development/fallback layout when a native linker is unavailable.
//!
//! This module only owns loading, safe lifetime handling and the synchronous
//! request/event surface. Mapping engine events onto the recording domain and
//! starting/stopping rooms remains the supervisor's job.

use std::path::Path;

#[cfg(windows)]
mod platform {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    pub const ABI_VERSION: i32 = 2;
    pub const EVENT_STATE_CHANGED: i32 = 1;
    pub const EVENT_PART_OPENED: i32 = 2;
    pub const EVENT_PART_CLOSED: i32 = 3;
    pub const EVENT_ERROR: i32 = 4;
    pub const EVENT_PROGRESS: i32 = 5;
    pub const EVENT_SESSION_ENDED: i32 = 6;
    pub const EVENT_REPAIR_FINISHED: i32 = 7;

    pub type BlfHandle = u64;
    pub type EventCallback =
        unsafe extern "C" fn(c_int, *const c_char, c_int, *mut c_void);

    type VersionFn = unsafe extern "C" fn() -> c_int;
    type StartFn = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_char,
        Option<EventCallback>,
        *mut c_void,
        *mut BlfHandle,
    ) -> c_int;
    type StopFn = unsafe extern "C" fn(BlfHandle) -> c_int;
    type CutFn = unsafe extern "C" fn(BlfHandle) -> c_int;
    type WaitFn = unsafe extern "C" fn(BlfHandle, c_int) -> c_int;
    type ReleaseFn = unsafe extern "C" fn(BlfHandle) -> c_int;
    type RepairFn = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        Option<EventCallback>,
        *mut c_void,
    ) -> c_int;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NativeStatus {
        Ok,
        Busy,
        InvalidArgument,
        InvalidHandle,
        Internal,
        Other(i32),
    }

    impl NativeStatus {
        pub fn from_code(code: i32) -> Self {
            match code {
                0 => Self::Ok,
                1 => Self::Busy,
                -1 => Self::InvalidArgument,
                -2 => Self::InvalidHandle,
                -3 => Self::Internal,
                other => Self::Other(other),
            }
        }

        pub fn is_ok(self) -> bool {
            self == Self::Ok
        }
    }

    impl std::fmt::Display for NativeStatus {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Ok => f.write_str("ok"),
                Self::Busy => f.write_str("busy"),
                Self::InvalidArgument => f.write_str("invalid argument"),
                Self::InvalidHandle => f.write_str("invalid or released handle"),
                Self::Internal => f.write_str("internal engine error"),
                Self::Other(code) => write!(f, "engine status {code}"),
            }
        }
    }

    /// One engine option object, serialized as camelCase JSON for the C ABI.
    /// Everything optional is omitted; the C# side applies its defaults.
    #[derive(Debug, Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RecordingOptions {
        pub url: String,
        pub output_base_path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub cookie: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub headers: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub max_duration_minutes: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub max_size_megabytes: Option<f64>,
        pub timeout_watchdog_ms: u32,
        pub connect_timeout_ms: i32,
        pub use_system_proxy: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub proxy: Option<String>,
        pub split_on_script_tag: bool,
        pub disable_split_on_h264_annex_b: bool,
        pub audio_only: bool,
    }

    impl Default for RecordingOptions {
        fn default() -> Self {
            Self {
                url: String::new(),
                output_base_path: String::new(),
                cookie: None,
                headers: None,
                max_duration_minutes: None,
                max_size_megabytes: None,
                timeout_watchdog_ms: 10_000,
                connect_timeout_ms: 10_000,
                use_system_proxy: false,
                proxy: None,
                split_on_script_tag: false,
                disable_split_on_h264_annex_b: false,
                audio_only: false,
            }
        }
    }

    /// Raw events as delivered by the ABI. `value` is the decoded JSON object;
    /// `raw` is retained so an unexpected payload is diagnosable.
    #[derive(Debug, Clone)]
    pub struct EngineEvent {
        pub kind: i32,
        pub value: serde_json::Value,
        pub raw: String,
    }

    impl EngineEvent {
        fn from_callback(kind: c_int, pointer: *const c_char, len: c_int) -> Self {
            if pointer.is_null() || len <= 0 {
                return Self {
                    kind,
                    value: serde_json::Value::Null,
                    raw: String::new(),
                };
            }
            // The ABI passes engine-generated JSON. Bound the copy anyway: a bad
            // length must not be able to allocate an arbitrary amount.
            let len = (len as usize).min(64 * 1024 * 1024);
            let bytes = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) };
            let raw = String::from_utf8_lossy(bytes).into_owned();
            let value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            Self { kind, value, raw }
        }

        pub fn state(&self) -> Option<&str> {
            self.value.get("state").and_then(serde_json::Value::as_str)
        }

        pub fn message(&self) -> Option<&str> {
            self.value.get("message").and_then(serde_json::Value::as_str)
        }

        pub fn path(&self) -> Option<&str> {
            self.value.get("path").and_then(serde_json::Value::as_str)
        }

        pub fn has_media(&self) -> Option<bool> {
            self.value.get("hasMedia").and_then(serde_json::Value::as_bool)
        }

        pub fn is_fatal_error(&self) -> bool {
            self.kind == EVENT_ERROR
        }

        pub fn summary(&self) -> String {
            if let Some(message) = self.message() {
                if let Some(state) = self.state() {
                    return format!("{state}: {message}");
                }
                return message.to_string();
            }
            if let Some(state) = self.state() {
                return state.to_string();
            }
            self.raw.clone()
        }
    }

    /// The bounded `FixResult` embedded in the repair-finished event message.
    #[derive(Debug, Clone, Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    pub struct FixResult {
        #[serde(default)]
        pub input_path: String,
        #[serde(default)]
        pub output_paths: Vec<String>,
        #[serde(default)]
        pub input_bytes: i64,
        #[serde(default)]
        pub output_bytes: i64,
        #[serde(default)]
        pub comments: Vec<String>,
        #[serde(default)]
        pub total_comment_count: i32,
        #[serde(default)]
        pub comments_truncated: bool,
        #[serde(default)]
        pub action_required_comments: i32,
        #[serde(default)]
        pub unrepairable_comments: i32,
        #[serde(default)]
        pub timestamp_jump_comments: i32,
        #[serde(default)]
        pub repeating_data_comments: i32,
    }

    #[derive(Debug, Clone, Default)]
    pub struct RepairOutcome {
        pub output_parts: usize,
        pub result: FixResult,
        pub events: Vec<EngineEvent>,
    }

    struct Api {
        version: VersionFn,
        start: StartFn,
        stop: StopFn,
        cut: CutFn,
        wait: WaitFn,
        release: ReleaseFn,
        repair: RepairFn,
    }

    /// All state that callbacks may reach. An Arc of this is passed as
    /// `user_data`; it must stay alive until `release` returns OK.
    struct CallbackContext {
        sender: Mutex<Sender<EngineEvent>>,
    }

    unsafe extern "C" fn on_event(
        kind: c_int,
        pointer: *const c_char,
        len: c_int,
        user_data: *mut c_void,
    ) {
        // Never unwind across the native boundary. A panicking callback would
        // abort the process; the receiver disappearing is not an error.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if user_data.is_null() {
                return;
            }
            let context = unsafe { &*(user_data.cast::<CallbackContext>()) };
            let event = EngineEvent::from_callback(kind, pointer, len);
            let sender = context.sender.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = sender.send(event);
        }));
    }

    fn wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn load_library(path: &Path) -> Result<HMODULE, String> {
        let wide_path = wide(path);
        let module = unsafe { LoadLibraryW(wide_path.as_ptr()) };
        if module.is_null() {
            return Err(format!(
                "无法加载内嵌录播姬库 {}：{}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(module)
    }

    fn proc_address(module: HMODULE, name: &str) -> Result<*const c_void, String> {
        let name = CString::new(name).map_err(|_| "引擎导出名包含 NUL".to_string())?;
        let address = unsafe { GetProcAddress(module, name.as_ptr().cast::<u8>()) };
        if address.is_none() {
            return Err(format!("内嵌录播姬库缺少导出 {}", name.to_string_lossy()));
        }
        Ok(address.map(|function| function as *const c_void).unwrap_or(ptr::null()))
    }

    macro_rules! export {
        ($module:expr, $name:literal, $ty:ty) => {{
            let address = proc_address($module, $name)?;
            let function: $ty = unsafe { std::mem::transmute(address) };
            function
        }};
    }

    /// Loads a NativeAOT (or other fully native) engine DLL that exports the
    /// `blf_*` symbols directly. Modules are intentionally kept loaded for the
    /// process lifetime: the managed runtime cannot be unloaded safely while
    /// callbacks may still exist.
    pub fn load_aot(engine_dll: &Path) -> Result<NativeEngine, String> {
        let module = load_library(engine_dll)?;
        let version: VersionFn = export!(module, "blf_engine_version", VersionFn);
        let abi = unsafe { version() };
        if abi != ABI_VERSION {
            return Err(format!(
                "内嵌录播姬库 ABI 版本不匹配：库为 {abi}，宿主需要 {ABI_VERSION}"
            ));
        }
        Ok(NativeEngine {
            api: Arc::new(Api {
                version,
                start: export!(module, "blf_engine_start", StartFn),
                stop: export!(module, "blf_engine_stop", StopFn),
                cut: export!(module, "blf_engine_cut", CutFn),
                wait: export!(module, "blf_engine_wait", WaitFn),
                release: export!(module, "blf_engine_release", ReleaseFn),
                repair: export!(module, "blf_engine_repair", RepairFn),
            }),
            hosting: "nativeaot",
        })
    }

    #[repr(C)]
    struct HostFxrInitParameters {
        size: usize,
        host_path: *const u16,
        dotnet_root: *const u16,
    }

    type HostFxrInitFn = unsafe extern "C" fn(
        *const u16,
        *const HostFxrInitParameters,
        *mut *mut c_void,
    ) -> c_int;
    type HostFxrGetDelegateFn =
        unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_void) -> c_int;
    type LoadAssemblyFn = unsafe extern "C" fn(
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *mut c_void,
        *mut *mut c_void,
    ) -> c_int;

    const HDT_LOAD_ASSEMBLY_AND_GET_FUNCTION_POINTER: c_int = 5;
    const UNMANAGEDCALLERSONLY_METHOD: *const u16 = (-1isize) as *const u16;
    const ENGINE_TYPE: &str = "BililiveFlvEngine.EngineNative, BililiveFlvEngine";

    fn find_hostfxr(engine_dir: &Path, runtime_root: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(root) = runtime_root {
            candidates.push(root.to_path_buf());
        }
        candidates.push(engine_dir.to_path_buf());
        candidates.push(engine_dir.join("runtime"));
        if let Some(parent) = engine_dir.parent() {
            candidates.push(parent.to_path_buf());
        }
        for root in candidates {
            let direct = root.join("hostfxr.dll");
            if direct.is_file() {
                return Some((direct, root));
            }
            let fxr_root = root.join("host").join("fxr");
            let Ok(entries) = std::fs::read_dir(&fxr_root) else { continue };
            let mut versions: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().join("hostfxr.dll"))
                .filter(|path| path.is_file())
                .collect();
            versions.sort();
            if let Some(latest) = versions.pop() {
                return Some((latest, root));
            }
        }
        None
    }

    /// Loads the managed engine assembly through hostfxr. `runtime_root` is the
    /// directory containing `host/fxr` and `shared/Microsoft.NETCore.App`; when
    /// omitted, it is inferred from `engine_dir` and its parent/runtime folder.
    pub fn load_hostfxr(
        engine_dir: &Path,
        runtime_root: Option<&Path>,
    ) -> Result<NativeEngine, String> {
        let (hostfxr_path, runtime_root) = find_hostfxr(engine_dir, runtime_root).ok_or_else(
            || {
                format!(
                    "找不到 .NET 运行时（hostfxr.dll）。请将 hostfxr/共享运行时放在 {} 或显式配置运行时目录",
                    engine_dir.display()
                )
            },
        )?;
        let runtimeconfig = engine_dir.join("BililiveFlvEngine.runtimeconfig.json");
        let assembly = engine_dir.join("BililiveFlvEngine.dll");
        if !runtimeconfig.is_file() || !assembly.is_file() {
            return Err(format!(
                "内嵌录播姬托管引擎文件不完整：需要 {} 和 {}",
                runtimeconfig.display(),
                assembly.display()
            ));
        }

        let module = load_library(&hostfxr_path)?;
        let init: HostFxrInitFn = export!(module, "hostfxr_initialize_for_runtime_config", HostFxrInitFn);
        let get_delegate: HostFxrGetDelegateFn = export!(
            module,
            "hostfxr_get_runtime_delegate",
            HostFxrGetDelegateFn
        );

        let runtimeconfig_wide = wide(&runtimeconfig);
        let dotnet_root_wide = wide(&runtime_root);
        let parameters = HostFxrInitParameters {
            size: std::mem::size_of::<HostFxrInitParameters>(),
            host_path: ptr::null(),
            dotnet_root: dotnet_root_wide.as_ptr(),
        };
        let mut context: *mut c_void = ptr::null_mut();
        let rc = unsafe { init(runtimeconfig_wide.as_ptr(), &parameters, &mut context) };
        if rc < 0 || context.is_null() {
            return Err(format!(
                "hostfxr 初始化失败（0x{:08x}）；请检查随附运行时版本与架构是否匹配",
                rc as u32
            ));
        }
        let mut load_assembly: *mut c_void = ptr::null_mut();
        let rc = unsafe {
            get_delegate(
                context,
                HDT_LOAD_ASSEMBLY_AND_GET_FUNCTION_POINTER,
                &mut load_assembly,
            )
        };
        if rc < 0 || load_assembly.is_null() {
            return Err(format!(
                "hostfxr 未提供程序集加载委托（0x{:08x}）",
                rc as u32
            ));
        }
        let load_assembly: LoadAssemblyFn = unsafe { std::mem::transmute(load_assembly) };

        let assembly_wide = wide(&assembly);
        let type_wide = wide(Path::new(ENGINE_TYPE));
        let mut exports = Vec::new();
        for name in [
            "blf_engine_version",
            "blf_engine_start",
            "blf_engine_stop",
            "blf_engine_cut",
            "blf_engine_wait",
            "blf_engine_release",
            "blf_engine_repair",
        ] {
            let method_wide = wide(Path::new(name));
            let mut function: *mut c_void = ptr::null_mut();
            let rc = unsafe {
                load_assembly(
                    assembly_wide.as_ptr(),
                    type_wide.as_ptr(),
                    method_wide.as_ptr(),
                    UNMANAGEDCALLERSONLY_METHOD,
                    ptr::null_mut(),
                    &mut function,
                )
            };
            if rc < 0 || function.is_null() {
                return Err(format!(
                    "hostfxr 解析引擎导出 {name} 失败（0x{:08x}）",
                    rc as u32
                ));
            }
            exports.push(function);
        }
        let version: VersionFn = unsafe { std::mem::transmute(exports[0]) };
        let abi = unsafe { version() };
        if abi != ABI_VERSION {
            return Err(format!(
                "内嵌录播姬库 ABI 版本不匹配：库为 {abi}，宿主需要 {ABI_VERSION}"
            ));
        }
        // `context` is intentionally not closed: the hostfxr contract keeps
        // the runtime and resolved delegates alive for the process lifetime,
        // and the engine has no shutdown/unload operation for the runtime.
        Ok(NativeEngine {
            api: Arc::new(Api {
                version,
                start: unsafe { std::mem::transmute(exports[1]) },
                stop: unsafe { std::mem::transmute(exports[2]) },
                cut: unsafe { std::mem::transmute(exports[3]) },
                wait: unsafe { std::mem::transmute(exports[4]) },
                release: unsafe { std::mem::transmute(exports[5]) },
                repair: unsafe { std::mem::transmute(exports[6]) },
            }),
            hosting: "hostfxr",
        })
    }

    /// Loads the engine from a directory. An assembly with a
    /// `.runtimeconfig.json` is treated as the hostfxr layout; a DLL without one
    /// is treated as a fully native (NativeAOT) library.
    pub fn load(engine_dir: &Path, runtime_root: Option<&Path>) -> Result<NativeEngine, String> {
        let assembly = engine_dir.join("BililiveFlvEngine.dll");
        if !assembly.is_file() {
            return Err(format!(
                "找不到内嵌录播姬引擎：{}",
                assembly.display()
            ));
        }
        if engine_dir.join("BililiveFlvEngine.runtimeconfig.json").is_file() {
            load_hostfxr(engine_dir, runtime_root)
        } else {
            load_aot(&assembly)
        }
    }

    #[derive(Clone)]
    pub struct NativeEngine {
        api: Arc<Api>,
        hosting: &'static str,
    }

    impl NativeEngine {
        pub fn hosting(&self) -> &'static str {
            self.hosting
        }

        pub fn version(&self) -> i32 {
            unsafe { (self.api.version)() }
        }

        /// Starts a recording. Events are delivered through the returned
        /// session's receiver. Nothing is allocated for a session until the
        /// engine confirms start; a synchronous start error is reported with
        /// the engine's own error message when one was delivered.
        pub fn start(&self, options: &RecordingOptions) -> Result<NativeSession, String> {
            let url = CString::new(options.url.as_str())
                .map_err(|_| "直播流 URL 包含 NUL".to_string())?;
            let output = CString::new(options.output_base_path.as_str())
                .map_err(|_| "录制输出路径包含 NUL".to_string())?;
            let options_json = serde_json::to_string(options)
                .map_err(|err| format!("无法序列化内嵌录播姬参数：{err}"))?;
            let options_json = CString::new(options_json)
                .map_err(|_| "内嵌录播姬参数包含 NUL".to_string())?;

            let (sender, receiver) = mpsc::channel();
            let context = Arc::new(CallbackContext {
                sender: Mutex::new(sender),
            });
            let mut handle: BlfHandle = 0;
            let status = unsafe {
                (self.api.start)(
                    url.as_ptr(),
                    output.as_ptr(),
                    options_json.as_ptr(),
                    Some(on_event),
                    Arc::as_ptr(&context) as *mut c_void,
                    &mut handle,
                )
            };
            if status != 0 {
                let mut detail = String::new();
                while let Ok(event) = receiver.try_recv() {
                    if event.kind == EVENT_ERROR || !event.raw.is_empty() {
                        detail = event.summary();
                    }
                }
                return Err(if detail.is_empty() {
                    format!(
                        "内嵌录播姬启动失败：{}",
                        NativeStatus::from_code(status)
                    )
                } else {
                    format!(
                        "内嵌录播姬启动失败：{}（{}）",
                        NativeStatus::from_code(status),
                        detail
                    )
                });
            }
            if handle == 0 {
                return Err("内嵌录播姬启动返回成功但句柄为 0".to_string());
            }
            Ok(NativeSession {
                api: self.api.clone(),
                handle,
                events: receiver,
                callback: Some(context),
                released: false,
            })
        }

        /// Runs the synchronous FLV repair. Cancellation is not exposed by the
        /// current ABI; the caller should run this on a worker thread.
        pub fn repair(&self, input: &Path, output_base: &Path) -> Result<RepairOutcome, String> {
            let input = CString::new(input.to_string_lossy().as_ref())
                .map_err(|_| "修复输入路径包含 NUL".to_string())?;
            let output = CString::new(output_base.to_string_lossy().as_ref())
                .map_err(|_| "修复输出路径包含 NUL".to_string())?;
            let (sender, receiver) = mpsc::channel::<EngineEvent>();
            let context = Arc::new(CallbackContext {
                sender: Mutex::new(sender),
            });
            let parts = unsafe {
                (self.api.repair)(
                    input.as_ptr(),
                    output.as_ptr(),
                    Some(on_event),
                    Arc::as_ptr(&context) as *mut c_void,
                )
            };
            // Repair callbacks are synchronous on this thread; by the time the
            // call returns, no callback can still be running.
            let events: Vec<EngineEvent> = receiver.try_iter().collect();
            if parts < 0 {
                let detail = events
                    .iter()
                    .rev()
                    .find(|event| event.kind == EVENT_ERROR)
                    .map(EngineEvent::summary)
                    .unwrap_or_else(|| NativeStatus::from_code(parts).to_string());
                return Err(format!("内嵌录播姬修复失败：{detail}"));
            }
            let mut result = FixResult::default();
            for event in &events {
                if event.kind == EVENT_REPAIR_FINISHED {
                    if let Some(message) = event.message() {
                        if let Ok(parsed) = serde_json::from_str::<FixResult>(message) {
                            result = parsed;
                        }
                    }
                }
            }
            Ok(RepairOutcome {
                output_parts: parts as usize,
                result,
                events,
            })
        }
    }

    pub struct NativeSession {
        api: Arc<Api>,
        handle: BlfHandle,
        events: Receiver<EngineEvent>,
        /// Owned callback state. It may only be dropped after release returns
        /// OK; the ABI guarantees no callback is running at that point.
        callback: Option<Arc<CallbackContext>>,
        released: bool,
    }

    impl NativeSession {
        pub fn handle(&self) -> BlfHandle {
            self.handle
        }

        pub fn try_recv(&self) -> Option<EngineEvent> {
            self.events.try_recv().ok()
        }

        pub fn recv_timeout(&self, timeout: Duration) -> Result<EngineEvent, RecvTimeoutError> {
            self.events.recv_timeout(timeout)
        }

        pub fn stop(&self) -> NativeStatus {
            NativeStatus::from_code(unsafe { (self.api.stop)(self.handle) })
        }

        pub fn cut(&self) -> NativeStatus {
            NativeStatus::from_code(unsafe { (self.api.cut)(self.handle) })
        }

        /// Waits for completion: `timeout_ms < 0` waits indefinitely.
        pub fn wait(&self, timeout_ms: i32) -> NativeStatus {
            NativeStatus::from_code(unsafe { (self.api.wait)(self.handle, timeout_ms) })
        }

        /// One release attempt. `Ok(true)` means the handle is freed and no
        /// callback can run again; `Ok(false)` means the engine is still busy
        /// and this session must stay alive for a later attempt.
        pub fn try_release(&mut self) -> Result<bool, String> {
            if self.released {
                return Ok(true);
            }
            match NativeStatus::from_code(unsafe { (self.api.release)(self.handle) }) {
                NativeStatus::Ok => {
                    self.released = true;
                    self.callback = None;
                    Ok(true)
                }
                NativeStatus::Busy => Ok(false),
                other => Err(format!("内嵌录播姬释放失败：{other}")),
            }
        }

        /// Stops, waits up to `grace` for completion, then releases. The
        /// callback state is only dropped after the engine confirms release.
        /// On an unexpectedly stuck engine the state and handle are leaked
        /// rather than risking a use-after-free from a late callback.
        pub fn shutdown(mut self, grace: Duration) -> Result<(), String> {
            let _ = self.stop();
            let _ = self.wait(grace.as_millis().min(i32::MAX as u128) as i32);
            let deadline = std::time::Instant::now() + grace.max(Duration::from_secs(3));
            loop {
                match self.try_release() {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        if std::time::Instant::now() >= deadline {
                            if let Some(callback) = self.callback.take() {
                                std::mem::forget(callback);
                            }
                            return Err(
                                "内嵌录播姬在宽限期内未完成释放；已保留句柄以避免回调悬空".into()
                            );
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(err) => {
                        if let Some(callback) = self.callback.take() {
                            std::mem::forget(callback);
                        }
                        return Err(err);
                    }
                }
            }
        }
    }

    impl Drop for NativeSession {
        fn drop(&mut self) {
            if self.released {
                return;
            }
            let _ = self.stop();
            let _ = self.wait(5_000);
            for _ in 0..40 {
                match self.try_release() {
                    Ok(true) => return,
                    Ok(false) => std::thread::sleep(Duration::from_millis(25)),
                    Err(_) => break,
                }
            }
            // Release never confirmed that callbacks stopped. Leaking the
            // context is the only sound choice; freeing it could hand a late
            // engine callback a dangling pointer.
            if let Some(callback) = self.callback.take() {
                std::mem::forget(callback);
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RecordingCommand {
        Stop,
        Cut,
    }

    /// Background event pump for one embedded recording.
    ///
    /// The worker owns the `NativeSession` and is the only place that calls
    /// `release`. Callbacks fire on this worker thread, in engine order.
    /// Dropping the handle requests stop but does not wait; call
    /// [`NativeRecording::join`] during an orderly shutdown.
    pub struct NativeRecording {
        commands: Sender<RecordingCommand>,
        finished: Arc<AtomicBool>,
        last_error: Arc<Mutex<Option<String>>>,
        join: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl NativeRecording {
        /// Starts the session (so a synchronous start failure is reported to
        /// the caller) and then spawns the event-pump thread.
        pub fn spawn(
            engine: NativeEngine,
            options: RecordingOptions,
            mut on_event: impl FnMut(EngineEvent) + Send + 'static,
            on_finished: impl FnOnce() + Send + 'static,
        ) -> Result<Self, String> {
            let session = engine.start(&options)?;
            let (commands, command_rx) = mpsc::channel::<RecordingCommand>();
            let finished = Arc::new(AtomicBool::new(false));
            let last_error = Arc::new(Mutex::new(None));
            let worker_finished = finished.clone();
            let worker_error = last_error.clone();
            let join = std::thread::Builder::new()
                .name("blt-bililive-native".into())
                .spawn(move || {
                    let session = session;
                    let mut error: Option<String> = None;
                    loop {
                        while let Ok(command) = command_rx.try_recv() {
                            match command {
                                RecordingCommand::Stop => {
                                    let _ = session.stop();
                                }
                                RecordingCommand::Cut => {
                                    let _ = session.cut();
                                }
                            }
                        }
                        while let Some(event) = session.try_recv() {
                            if event.kind == EVENT_ERROR {
                                error = Some(event.summary());
                            }
                            on_event(event);
                        }
                        match session.wait(0) {
                            NativeStatus::Ok => {
                                // Completion is only signalled after the final
                                // event has been delivered; drain the channel
                                // once more so the host sees it in order.
                                while let Some(event) = session.try_recv() {
                                    if event.kind == EVENT_ERROR {
                                        error = Some(event.summary());
                                    }
                                    on_event(event);
                                }
                                break;
                            }
                            NativeStatus::Busy => {}
                            NativeStatus::InvalidHandle => {
                                error.get_or_insert_with(|| {
                                    "内嵌录播姬句柄意外失效".to_string()
                                });
                                break;
                            }
                            other => {
                                error.get_or_insert_with(|| {
                                    format!("等待内嵌录播姬结束失败：{other}")
                                });
                                break;
                            }
                        }
                        match session.recv_timeout(Duration::from_millis(50)) {
                            Ok(event) => {
                                if event.kind == EVENT_ERROR {
                                    error = Some(event.summary());
                                }
                                on_event(event);
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    match session.shutdown(Duration::from_secs(5)) {
                        Ok(()) => {}
                        Err(release_error) => {
                            error.get_or_insert(release_error);
                        }
                    }
                    *worker_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        error;
                    worker_finished.store(true, Ordering::SeqCst);
                    on_finished();
                })
                .map_err(|err| format!("无法创建内嵌录播姬事件线程：{err}"))?;
            Ok(Self {
                commands,
                finished,
                last_error,
                join: Mutex::new(Some(join)),
            })
        }

        pub fn stop(&self) {
            let _ = self.commands.send(RecordingCommand::Stop);
        }

        pub fn cut(&self) {
            let _ = self.commands.send(RecordingCommand::Cut);
        }

        pub fn is_finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }

        /// The last error/warning event or release failure observed by the
        /// worker. Some engine errors are recoverable warnings; callers should
        /// combine this with whether usable output was produced.
        pub fn error(&self) -> Option<String> {
            self.last_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        /// Requests stop and waits for the worker thread. Consumes the handle.
        pub fn join(self) -> Option<String> {
            self.stop();
            if let Some(join) = self
                .join
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = join.join();
            }
            self.error()
        }
    }

    impl Drop for NativeRecording {
        fn drop(&mut self) {
            // Ask the worker to stop. The thread finishes its own release; it
            // must not be blocked on the dropping thread (which may be a lock
            // holder or the shutdown path). Orderly shutdown uses `join`.
            self.stop();
        }
    }
}

#[cfg(windows)]
pub use platform::{
    ABI_VERSION, BlfHandle, EngineEvent, EVENT_ERROR, EVENT_PART_CLOSED, EVENT_PART_OPENED,
    EVENT_PROGRESS, EVENT_REPAIR_FINISHED, EVENT_SESSION_ENDED, EVENT_STATE_CHANGED, FixResult,
    NativeEngine, NativeSession, NativeStatus, RecordingOptions, RepairOutcome,
    NativeRecording, RecordingCommand,
};

/// The embedded engine currently supports Windows x64 only (the native ABI and
/// vendored downloader target). Other platforms get an explicit error rather
/// than a silently missing engine.
#[cfg(not(windows))]
pub fn unsupported_platform() -> Result<(), String> {
    Err("内嵌录播姬库当前仅支持 Windows".to_string())
}

#[cfg(windows)]
pub fn load(engine_dir: &Path, runtime_root: Option<&Path>) -> Result<NativeEngine, String> {
    platform::load(engine_dir, runtime_root)
}

#[cfg(not(windows))]
pub fn load(_engine_dir: &Path, _runtime_root: Option<&Path>) -> Result<NativeEngine, String> {
    Err("内嵌录播姬库当前仅支持 Windows".to_string())
}
