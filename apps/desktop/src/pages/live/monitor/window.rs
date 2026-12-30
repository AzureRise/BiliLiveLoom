use super::{
    ActivePreview, Grid, Layout, MAX_PREVIEWS, MonitorStatus, Preview, Span, fetch_preview_url,
};
use bililiveloom_core::ffmpeg_recorder::{RECORD_REFERER, RECORD_USER_AGENT};
use cpui::Waker;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, InvalidateRect, ScreenToClient};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GetClientRect, GetCursorPos, GetForegroundWindow, HHOOK, IDC_ARROW,
    IsIconic, IsWindow, KBDLLHOOKSTRUCT, LoadCursorW, MSG, MoveWindow, PM_REMOVE, PeekMessageW,
    PostMessageW, RegisterClassW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow,
    SetWindowTextW, SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_APP, WM_CLOSE, WM_KEYDOWN, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

type Reply<T> = mpsc::Sender<Result<T, String>>;
const CLOSE_MONITOR: u32 = WM_APP + 1;
/// Posted by the low-level keyboard hook when M is pressed while hovering a
/// preview tile; `wparam` carries the room id.
const TOGGLE_MUTE: u32 = WM_APP + 2;
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Shared between the monitor window thread and the low-level keyboard hook
/// callback (which runs on that thread): which window is foreground and the
/// client-area rectangles of visible preview surfaces.
struct HookState {
    window: isize,
    tiles: Vec<(i32, i32, i32, i32, u32)>,
}

static HOOK_STATE: Mutex<HookState> = Mutex::new(HookState {
    window: 0,
    tiles: Vec::new(),
});

fn hovered_room(tiles: &[(i32, i32, i32, i32, u32)], x: i32, y: i32) -> Option<u32> {
    tiles
        .iter()
        .find(|(left, top, width, height, _)| {
            x >= *left && y >= *top && x < left + width && y < top + height
        })
        .map(|(_, _, _, _, room)| *room)
}

/// Low-level keyboard hook: while the monitor window is foreground, pressing
/// M (without Ctrl/Alt) over a preview tile toggles that room's mute. The key
/// is swallowed only when it acted on a tile; everything else passes through.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && wparam as u32 == WM_KEYDOWN
        && lparam != 0
        && let Ok(state) = HOOK_STATE.lock()
        && state.window != 0
        && unsafe { GetForegroundWindow() } == state.window as HWND
    {
        let event = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let plain_m = event.vkCode == u32::from(b'M');
        let modified = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL)) } < 0
            || unsafe { GetAsyncKeyState(i32::from(VK_MENU)) } < 0;
        if plain_m && !modified {
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) } != 0
                && unsafe { ScreenToClient(state.window as HWND, &mut point) } != 0
                && let Some(room) = hovered_room(&state.tiles, point.x, point.y)
            {
                unsafe { PostMessageW(state.window as HWND, TOGGLE_MUTE, usize::try_from(room).unwrap_or(0), 0) };
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

enum Request {
    Prepare(Reply<u64>),
    Reserve {
        executable: PathBuf,
        previews: Vec<Preview>,
        generation: u64,
        reply: Reply<Vec<ActivePreview>>,
    },
    Restore {
        executable: PathBuf,
        layout: Layout,
        generation: u64,
        reply: Reply<Vec<ActivePreview>>,
    },
    Play {
        id: u64,
        url: String,
        reply: Option<Reply<()>>,
    },
    Stop(u32),
    Move(u32, isize),
    Grid(Grid),
    Span(u32, Span),
    Audio {
        room_id: u32,
        volume: Option<u8>,
        muted: Option<bool>,
    },
    AllMuted(bool),
    Solo(Option<u32>),
    Maximize(Option<u32>),
    PreviewQuality(u32),
    Show,
    Close,
}

static REQUESTS: OnceLock<Result<mpsc::Sender<Request>, String>> = OnceLock::new();
static ACTIVE: Mutex<(Grid, Vec<ActivePreview>)> = Mutex::new((Grid::Auto, Vec::new()));
static STATUS: Mutex<MonitorStatus> = Mutex::new(MonitorStatus {
    all_muted: false,
    solo: None,
    maximized: None,
});
static GENERATION: AtomicU64 = AtomicU64::new(0);
static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);
static LAST_PREVIEW_QUALITY: AtomicU64 = AtomicU64::new(0);

pub(super) fn is_current(generation: u64) -> bool {
    GENERATION.load(Ordering::Acquire) == generation
}

pub(super) fn active() -> (Grid, Vec<ActivePreview>) {
    ACTIVE
        .lock()
        .map(|active| active.clone())
        .unwrap_or_default()
}

pub(super) fn prepare(waker: Waker) -> Result<u64, String> {
    let sender = REQUESTS
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel();
            let (ready, started) = mpsc::channel();
            std::thread::Builder::new()
                .name("live-monitor-window".into())
                .spawn(move || match Monitor::new() {
                    Ok(mut monitor) => {
                        let _ = ready.send(Ok(()));
                        monitor.run(receiver, waker);
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                })
                .map_err(|_| "无法启动监控室窗口线程。".to_owned())?;
            started.recv().map_err(|_| unavailable())??;
            Ok(sender)
        })
        .as_ref()
        .map_err(Clone::clone)?;
    let (reply, result) = mpsc::channel();
    sender
        .send(Request::Prepare(reply))
        .map_err(|_| unavailable())?;
    result.recv().map_err(|_| unavailable())?
}

pub(super) fn reserve(
    executable: PathBuf,
    previews: Vec<Preview>,
    generation: u64,
) -> Result<Vec<ActivePreview>, String> {
    let (reply, result) = mpsc::channel();
    sender()?
        .send(Request::Reserve {
            executable,
            previews,
            generation,
            reply,
        })
        .map_err(|_| unavailable())?;
    result.recv().map_err(|_| unavailable())?
}

pub(super) fn restore(
    executable: PathBuf,
    layout: Layout,
    generation: u64,
) -> Result<Vec<ActivePreview>, String> {
    let (reply, result) = mpsc::channel();
    sender()?
        .send(Request::Restore {
            executable,
            layout,
            generation,
            reply,
        })
        .map_err(|_| unavailable())?;
    result.recv().map_err(|_| unavailable())?
}

pub(super) fn play(id: u64, url: String) -> Result<(), String> {
    let (reply, result) = mpsc::channel();
    sender()?
        .send(Request::Play {
            id,
            url,
            reply: Some(reply),
        })
        .map_err(|_| unavailable())?;
    result.recv().map_err(|_| unavailable())?
}

pub(super) fn stop(room_id: u32) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Stop(room_id));
    }
}

pub(super) fn move_preview(room_id: u32, offset: isize) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Move(room_id, offset));
    }
}

pub(super) fn set_grid(grid: Grid) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Grid(grid));
    }
}

pub(super) fn set_span(room_id: u32, span: Span) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Span(room_id, span));
    }
}

pub(super) fn set_audio(room_id: u32, volume: Option<u8>, muted: Option<bool>) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Audio {
            room_id,
            volume,
            muted,
        });
    }
}

pub(super) fn set_all_muted(muted: bool) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::AllMuted(muted));
    }
}

pub(super) fn set_solo(room_id: Option<u32>) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Solo(room_id));
    }
}

pub(super) fn set_maximized(room_id: Option<u32>) {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Maximize(room_id));
    }
}

pub(super) fn status() -> MonitorStatus {
    STATUS.lock().map(|status| *status).unwrap_or_default()
}

/// Update the quality used when a preview fetches its play URL (initial
/// opens, scheduled retries). Unchanged values are not sent again.
pub(super) fn set_preview_quality(quality: u32) {
    let quality = quality.max(80) as u64;
    if LAST_PREVIEW_QUALITY.swap(quality, Ordering::Relaxed) == quality {
        return;
    }
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::PreviewQuality(quality as u32));
    }
}

pub(super) fn show_window() {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Show);
    }
}

pub(super) fn close_window() {
    if let Ok(sender) = sender() {
        let _ = sender.send(Request::Close);
    }
}

fn sender() -> Result<&'static mpsc::Sender<Request>, String> {
    REQUESTS
        .get()
        .ok_or_else(unavailable)?
        .as_ref()
        .map_err(Clone::clone)
}

fn unavailable() -> String {
    "监控室窗口服务不可用。".to_owned()
}

struct Tile {
    id: u64,
    executable: PathBuf,
    preview: Preview,
    label: HWND,
    surface: HWND,
    child: Option<Child>,
    /// Named-pipe IPC endpoint of the running mpv (`None` when not started).
    ipc: String,
    startup: Option<(Instant, Reply<()>)>,
    retry_at: Instant,
}

impl Tile {
    fn snapshot(&self) -> ActivePreview {
        ActivePreview {
            id: self.id,
            preview: self.preview,
            playing: self.child.is_some() && self.startup.is_none(),
        }
    }

    fn stop_player(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.ipc.clear();
    }

    fn reopen(&mut self, url: &str, muted: bool) -> Result<(), String> {
        self.stop_player();
        self.retry_at = Instant::now() + RETRY_INTERVAL;
        let ipc = pipe_name();
        self.child = Some(start_mpv(
            &self.executable,
            self.surface,
            self.preview.room_id,
            url,
            self.preview.volume,
            muted,
            &ipc,
        )?);
        self.ipc = ipc;
        Ok(())
    }

    fn finish_startup(&mut self, result: Result<(), String>) {
        if let Some((_, reply)) = self.startup.take() {
            let _ = reply.send(result);
        }
    }
}

impl Drop for Tile {
    fn drop(&mut self) {
        self.finish_startup(Err("监控室预览格已关闭。".to_owned()));
        self.stop_player();
        // These handles are owned by the window thread. Windows destroys them
        // automatically when the parent is closed.
        unsafe {
            destroy(self.surface);
            destroy(self.label);
        }
    }
}

struct Monitor {
    instance: HINSTANCE,
    class: Vec<u16>,
    window: HWND,
    generation: u64,
    next_id: u64,
    previews: Vec<Tile>,
    grid: Grid,
    /// Master mute for this monitor window (not persisted).
    all_muted: bool,
    /// Room whose audio is isolated; every other room is muted while set.
    solo: Option<u32>,
    /// Room filling the whole preview window ("全屏"); `None` is the grid.
    maximized: Option<u32>,
    /// Quality qn used by preview play-URL fetches (including retries).
    preview_quality: u32,
    /// Low-level keyboard hook for the hover-M mute shortcut.
    hook: HHOOK,
    last_size: Option<(i32, i32)>,
}

impl Monitor {
    fn new() -> Result<Self, String> {
        let class = wide("BiliLiveLoomMonitor");
        // Window handles and the message queue stay on this thread.
        unsafe {
            let instance = GetModuleHandleW(null());
            let definition = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: GetStockObject(BLACK_BRUSH),
                lpszClassName: class.as_ptr(),
                ..WNDCLASSW::default()
            };
            if instance.is_null() || RegisterClassW(&definition) == 0 {
                return Err("无法注册 Windows 监控室窗口。".to_owned());
            }
            Ok(Self {
                instance,
                class,
                window: null_mut(),
                generation: 0,
                next_id: 0,
                previews: Vec::new(),
                grid: Grid::Auto,
                all_muted: false,
                solo: None,
                maximized: None,
                preview_quality: 150,
                hook: null_mut(),
                last_size: None,
            })
        }
    }

    fn run(&mut self, receiver: mpsc::Receiver<Request>, waker: Waker) {
        let mut message = MSG::default();
        loop {
            // The thread receives Rust commands alongside ordinary Win32
            // paint, resize, focus and close messages.
            unsafe {
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if message.message == CLOSE_MONITOR && message.hwnd == self.window {
                        self.close();
                    } else if message.message == TOGGLE_MUTE && message.hwnd == self.window {
                        self.toggle_mute(message.wParam as u32);
                    } else {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
            self.update(&waker);
            if self.window.is_null() {
                let Ok(request) = receiver.recv() else {
                    break;
                };
                self.handle(request);
                continue;
            }
            match receiver.recv_timeout(Duration::from_millis(30)) {
                Ok(request) => self.handle(request),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Prepare(reply) => {
                let _ = reply.send(self.prepare());
            }
            Request::Reserve {
                executable,
                previews,
                generation,
                reply,
            } => {
                let _ = reply.send(self.reserve(&executable, previews, generation));
            }
            Request::Restore {
                executable,
                layout,
                generation,
                reply,
            } => {
                let _ = reply.send(self.restore(&executable, layout, generation));
            }
            Request::Play { id, url, reply } => {
                let Some(tile) = self.previews.iter_mut().find(|tile| tile.id == id) else {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err("监控室预览格已关闭。".to_owned()));
                    }
                    return;
                };
                if reply.is_none() && tile.child.is_some() {
                    return;
                }
                tile.finish_startup(Err("预览已重新启动。".to_owned()));
                let muted = super::effective_preview_muted(
                    tile.preview.room_id,
                    tile.preview.muted,
                    self.all_muted,
                    self.solo,
                );
                let result = tile.reopen(&url, muted);
                if let Some(reply) = reply {
                    match result {
                        Ok(()) => tile.startup = Some((Instant::now(), reply)),
                        Err(error) => {
                            let _ = reply.send(Err(error));
                        }
                    }
                }
            }
            Request::Stop(id) => {
                self.previews.retain(|tile| tile.preview.room_id != id);
                if self.maximized == Some(id) {
                    self.maximized = None;
                }
                if self.solo == Some(id) {
                    self.solo = None;
                    self.apply_all_mutes();
                }
                self.last_size = None;
            }
            Request::Move(id, offset) => {
                if let Some(index) = self
                    .previews
                    .iter()
                    .position(|tile| tile.preview.room_id == id)
                    && let Some(target) = index.checked_add_signed(offset)
                    && target < self.previews.len()
                {
                    self.previews.swap(index, target);
                    self.last_size = None;
                }
            }
            Request::Grid(grid) => {
                if grid.fits(&self.specs()) {
                    self.grid = grid;
                    self.maximized = None;
                    self.last_size = None;
                }
            }
            Request::Span(id, span) => {
                let mut specs = self.specs();
                if self.grid == Grid::Custom
                    && let Some(index) = specs.iter().position(|preview| preview.room_id == id)
                {
                    specs[index].span = span;
                    if self.grid.fits(&specs) {
                        self.previews[index].preview.span = span;
                        self.last_size = None;
                    }
                }
            }
            Request::Audio {
                room_id,
                volume,
                muted,
            } => {
                let (all_muted, solo) = (self.all_muted, self.solo);
                if let Some(tile) = self
                    .previews
                    .iter_mut()
                    .find(|tile| tile.preview.room_id == room_id)
                {
                    if let Some(volume) = volume {
                        tile.preview.volume = volume.min(100);
                        send_mpv(&tile.ipc, &volume_command(tile.preview.volume));
                    }
                    if let Some(muted) = muted {
                        tile.preview.muted = muted;
                    }
                    let effective = super::effective_preview_muted(
                        room_id,
                        tile.preview.muted,
                        all_muted,
                        solo,
                    );
                    send_mpv(&tile.ipc, &mute_command(effective));
                }
            }
            Request::AllMuted(muted) => {
                self.all_muted = muted;
                self.apply_all_mutes();
            }
            Request::Solo(room) => {
                self.solo = room.filter(|id| {
                    self.previews
                        .iter()
                        .any(|tile| tile.preview.room_id == *id)
                });
                // Choosing "only this stream" is an explicit request to hear
                // that room, so a previously muted solo room is unmuted.
                if let Some(solo) = self.solo
                    && let Some(tile) = self
                        .previews
                        .iter_mut()
                        .find(|tile| tile.preview.room_id == solo)
                {
                    tile.preview.muted = false;
                }
                self.apply_all_mutes();
            }
            Request::Maximize(room) => {
                let room = room.filter(|id| {
                    self.previews
                        .iter()
                        .any(|tile| tile.preview.room_id == *id)
                });
                if self.maximized != room {
                    self.maximized = room;
                    self.last_size = None;
                }
            }
            Request::PreviewQuality(quality) => {
                self.preview_quality = quality.max(80);
            }
            Request::Show => self.show(),
            Request::Close => self.close(),
        }
    }

    /// Re-send the effective mute state to every running mpv. The desired
    /// state also stays on each tile so a later reopen (retry or restart)
    /// launches with the right `--mute` flag.
    fn apply_all_mutes(&self) {
        for tile in &self.previews {
            let muted = super::effective_preview_muted(
                tile.preview.room_id,
                tile.preview.muted,
                self.all_muted,
                self.solo,
            );
            send_mpv(&tile.ipc, &mute_command(muted));
        }
    }

    fn prepare(&mut self) -> Result<u64, String> {
        unsafe {
            if self.window.is_null() {
                self.window = CreateWindowExW(
                    0,
                    self.class.as_ptr(),
                    wide("BiliLiveLoom · 监控室").as_ptr(),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    1000,
                    650,
                    null_mut(),
                    null_mut(),
                    self.instance,
                    null_mut(),
                );
                if self.window.is_null() {
                    return Err("无法打开 Windows 监控室窗口。".to_owned());
                }
                if let Ok(mut state) = HOOK_STATE.lock() {
                    state.window = self.window as isize;
                }
                self.hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), null_mut(), 0);
                self.generation += 1;
                GENERATION.store(self.generation, Ordering::Release);
            }
        }
        self.show();
        Ok(self.generation)
    }

    /// Hover-M toggle: make the room audible if it was effectively muted
    /// (clearing master mute / another room's solo as needed), otherwise mute
    /// the room itself.
    fn toggle_mute(&mut self, room_id: u32) {
        let (all_muted, solo) = (self.all_muted, self.solo);
        let Some(index) = self
            .previews
            .iter()
            .position(|tile| tile.preview.room_id == room_id)
        else {
            return;
        };
        let was_muted = super::effective_preview_muted(
            room_id,
            self.previews[index].preview.muted,
            all_muted,
            solo,
        );
        if was_muted {
            if self.all_muted {
                self.all_muted = false;
            }
            if self.solo.is_some_and(|solo| solo != room_id) {
                self.solo = None;
            }
            self.previews[index].preview.muted = false;
        } else {
            self.previews[index].preview.muted = true;
        }
        self.apply_all_mutes();
    }

    fn show(&self) {
        if !self.window.is_null() {
            unsafe {
                if IsIconic(self.window) != 0 {
                    ShowWindow(self.window, SW_RESTORE);
                }
                SetForegroundWindow(self.window);
            }
        }
    }

    fn specs(&self) -> Vec<Preview> {
        self.previews.iter().map(|tile| tile.preview).collect()
    }

    fn verify_generation(&self, generation: u64) -> Result<(), String> {
        if self.window.is_null() || generation != self.generation {
            return Err("监控室窗口已关闭。".to_owned());
        }
        Ok(())
    }

    fn reserve(
        &mut self,
        executable: &Path,
        previews: Vec<Preview>,
        generation: u64,
    ) -> Result<Vec<ActivePreview>, String> {
        self.verify_generation(generation)?;
        let mut specs = self.specs();
        for preview in &previews {
            if specs.iter().any(|spec| spec.room_id == preview.room_id) {
                return Err("所选直播间中已有房间加入监控室。".to_owned());
            }
            specs.push(*preview);
        }
        if !self.grid.fits(&specs) {
            return Err("当前监控室布局没有空位。".to_owned());
        }
        let tiles = self.create_tiles(executable, previews)?;
        let states = tiles.iter().map(Tile::snapshot).collect();
        self.previews.extend(tiles);
        self.last_size = None;
        Ok(states)
    }

    fn restore(
        &mut self,
        executable: &Path,
        layout: Layout,
        generation: u64,
    ) -> Result<Vec<ActivePreview>, String> {
        self.verify_generation(generation)?;
        if !self.previews.is_empty() {
            return Err("关闭当前预览后可恢复保存的布局。".to_owned());
        }
        let tiles = self.create_tiles(executable, layout.previews)?;
        self.grid = layout.grid;
        self.previews = tiles;
        self.last_size = None;
        Ok(self.previews.iter().map(Tile::snapshot).collect())
    }

    fn create_tiles(
        &mut self,
        executable: &Path,
        previews: Vec<Preview>,
    ) -> Result<Vec<Tile>, String> {
        previews
            .into_iter()
            .map(|preview| self.create_tile(executable.to_path_buf(), preview))
            .collect()
    }

    fn create_tile(&mut self, executable: PathBuf, preview: Preview) -> Result<Tile, String> {
        let room_id = preview.room_id;
        // Native child windows keep the video region isolated from labels and
        // neighbouring tiles. mpv receives only the video surface HWND.
        let (label, surface) = unsafe {
            let label = self.child(
                wide("STATIC").as_ptr(),
                wide(&format!("  直播间 #{room_id}")).as_ptr(),
            );
            let surface = self.child(self.class.as_ptr(), null());
            if label.is_null() || surface.is_null() {
                destroy(label);
                destroy(surface);
                return Err("无法创建直播预览格。".to_owned());
            }
            (label, surface)
        };
        self.next_id += 1;
        Ok(Tile {
            id: self.next_id,
            executable,
            preview,
            label,
            surface,
            child: None,
            ipc: String::new(),
            startup: None,
            retry_at: Instant::now() + RETRY_INTERVAL,
        })
    }

    unsafe fn child(&self, class: *const u16, title: *const u16) -> HWND {
        unsafe {
            CreateWindowExW(
                0,
                class,
                title,
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                self.window,
                null_mut(),
                self.instance,
                null_mut(),
            )
        }
    }

    fn update(&mut self, waker: &Waker) {
        if !self.window.is_null() && unsafe { IsWindow(self.window) } == 0 {
            self.close();
        }
        for tile in &mut self.previews {
            if tile
                .child
                .as_mut()
                .is_some_and(|child| !matches!(child.try_wait(), Ok(None)))
            {
                tile.stop_player();
                tile.retry_at = Instant::now() + RETRY_INTERVAL;
                tile.finish_startup(Err(
                    "mpv 启动后立即退出。请检查版本和该房间的播放格式。".to_owned()
                ));
            }
            let ready = tile
                .startup
                .as_ref()
                .is_some_and(|(since, _)| since.elapsed() >= Duration::from_millis(350));
            if ready {
                tile.finish_startup(Ok(()));
            }
            if tile.child.is_none() && tile.retry_at <= Instant::now() {
                tile.retry_at = Instant::now() + RETRY_INTERVAL;
                let id = tile.id;
                let preview = tile.preview;
                let quality = self.preview_quality;
                let _ = std::thread::Builder::new()
                    .name(format!("live-monitor-retry-{}", preview.room_id))
                    .spawn(move || {
                        if let Ok(url) = fetch_preview_url(preview, quality)
                            && let Ok(sender) = sender()
                        {
                            let _ = sender.send(Request::Play {
                                id,
                                url,
                                reply: None,
                            });
                        }
                    });
            }
        }
        let previews = self.previews.iter().map(Tile::snapshot).collect();
        let snapshot = (self.grid, previews);
        let status = MonitorStatus {
            all_muted: self.all_muted,
            solo: self.solo,
            maximized: self.maximized,
        };
        let status_changed = STATUS
            .lock()
            .map(|mut current| {
                if *current != status {
                    *current = status;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        let active_changed = if let Ok(mut active) = ACTIVE.lock()
            && *active != snapshot
        {
            for preview in &snapshot.1 {
                if let Some(tile) = self.previews.iter().find(|tile| tile.id == preview.id) {
                    let status = if preview.playing {
                        ""
                    } else {
                        " · 等待画面"
                    };
                    unsafe {
                        SetWindowTextW(
                            tile.label,
                            wide(&format!("  直播间 #{}{status}", preview.preview.room_id))
                                .as_ptr(),
                        );
                    }
                }
            }
            *active = snapshot;
            true
        } else {
            false
        };
        if status_changed || active_changed {
            waker.wake();
        }
        self.layout();
    }

    fn close(&mut self) {
        GENERATION.store(0, Ordering::Release);
        self.previews.clear();
        self.all_muted = false;
        self.solo = None;
        self.maximized = None;
        if !self.hook.is_null() {
            unsafe { UnhookWindowsHookEx(self.hook) };
            self.hook = null_mut();
        }
        if let Ok(mut state) = HOOK_STATE.lock() {
            state.window = 0;
            state.tiles.clear();
        }
        unsafe { destroy(self.window) };
        self.window = null_mut();
        self.last_size = None;
    }

    fn layout(&mut self) {
        let mut rect = RECT::default();
        if self.window.is_null() || unsafe { GetClientRect(self.window, &mut rect) } == 0 {
            return;
        }
        let size = (rect.right, rect.bottom);
        if self.last_size == Some(size) {
            return;
        }
        self.last_size = Some(size);
        let count = self.previews.len();
        unsafe {
            SetWindowTextW(
                self.window,
                wide(&format!(
                    "BiliLiveLoom · 监控室 · {count}/{MAX_PREVIEWS} 路"
                ))
                .as_ptr(),
            );
            let specs = self.specs();
            let maximized = self.maximized.and_then(|room| {
                self.previews
                    .iter()
                    .position(|tile| tile.preview.room_id == room)
            });
            let mut visible: Vec<(i32, i32, i32, i32, u32)> = Vec::new();
            if let Some(index) = maximized {
                // Single-stream view: the chosen surface fills the whole client
                // area, every other tile keeps its process/state but is hidden
                // until the user leaves fullscreen.
                for (position, tile) in self.previews.iter().enumerate() {
                    ShowWindow(tile.label, SW_HIDE);
                    if position == index {
                        ShowWindow(tile.surface, SW_SHOW);
                        MoveWindow(tile.surface, 0, 0, size.0, size.1, 1);
                        visible.push((0, 0, size.0, size.1, tile.preview.room_id));
                    } else {
                        ShowWindow(tile.surface, SW_HIDE);
                    }
                }
            } else {
                for (tile, (x, y, width, height)) in self
                    .previews
                    .iter()
                    .zip(self.grid.tiles(&specs, size.0, size.1))
                {
                    let label = height.min(24);
                    ShowWindow(tile.label, SW_SHOW);
                    ShowWindow(tile.surface, SW_SHOW);
                    MoveWindow(tile.label, x, y, width, label, 1);
                    MoveWindow(tile.surface, x, y + label, width, height - label, 1);
                    visible.push((x, y + label, width, height - label, tile.preview.room_id));
                }
            }
            if let Ok(mut state) = HOOK_STATE.lock() {
                state.tiles = visible;
            }
            InvalidateRect(self.window, null(), 1);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_CLOSE && PostMessageW(window, CLOSE_MONITOR, 0, 0) != 0 {
            return 0;
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

unsafe fn destroy(window: HWND) {
    unsafe {
        if !window.is_null() && IsWindow(window) != 0 {
            DestroyWindow(window);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Unguessable per-instance IPC pipe name under the local `\\.\pipe\`
/// namespace. mpv's IPC server has no client authentication, so the name is
/// random (per process and per start) instead of a fixed, discoverable path.
fn pipe_name() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(NEXT_PIPE.fetch_add(1, Ordering::Relaxed));
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0),
    );
    format!(r"\\.\pipe\bililive-monitor-{:016x}", hasher.finish())
}

fn volume_command(volume: u8) -> String {
    format!("[\"set_property\",\"volume\",{}]", volume.min(100))
}

fn mute_command(muted: bool) -> String {
    format!("[\"set_property\",\"mute\",{}]", muted)
}

/// Send one JSON IPC command to an mpv instance. Best-effort: mpv may not
/// have opened its pipe yet (the launch flags already carry the state) or the
/// preview may be restarting. Returns whether the command was written.
fn send_mpv(ipc: &str, command: &str) -> bool {
    if ipc.is_empty() {
        return false;
    }
    let Ok(mut pipe) = OpenOptions::new().read(true).write(true).open(ipc) else {
        return false;
    };
    pipe.write_all(format!("{{\"command\":{command}}}\n").as_bytes())
        .is_ok()
}

fn start_mpv(
    executable: &Path,
    surface: HWND,
    room_id: u32,
    url: &str,
    volume: u8,
    muted: bool,
    ipc: &str,
) -> Result<Child, String> {
    let mut child = Command::new(executable)
        .current_dir(executable.parent().ok_or("播放器路径无效。")?)
        .args([
            "--no-config",
            "--load-scripts=no",
            // The app owns mute/volume state and sends it over IPC; mpv's own
            // default key/mouse bindings (M, click-to-pause) would desync it.
            "--input-default-bindings=no",
            "--ytdl=no",
            "--terminal=no",
            "--input-terminal=no",
            "--load-unsafe-playlists=no",
            "--save-position-on-quit=no",
            "--tls-verify=yes",
            "--force-window=immediate",
            "--playlist=-",
        ])
        .arg(format!("--mute={}", if muted { "yes" } else { "no" }))
        .arg(format!("--volume={}", volume.min(100)))
        .arg(format!("--input-ipc-server={ipc}"))
        // mpv expects the unsigned 32-bit representation of a Windows HWND.
        .arg(format!("--wid={}", surface as usize as u32))
        .arg(format!("--force-media-title=直播间 #{room_id}"))
        .arg(format!("--user-agent={RECORD_USER_AGENT}"))
        .arg(format!("--referrer={RECORD_REFERER}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW suppresses the console.
        .spawn()
        .map_err(|_| "无法启动 mpv，请检查安装。".to_owned())?;
    // A single short HTTPS playlist entry is sent through the inherited pipe.
    let sent = child.stdin.take().is_some_and(|mut stdin| {
        stdin
            .write_all(url.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .is_ok()
    });
    if sent {
        Ok(child)
    } else {
        let _ = child.kill();
        let _ = child.wait();
        Err("无法将直播流交给 mpv。".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GW_CHILD, GetWindow, GetWindowRect};

    #[test]
    fn hover_lookup_matches_only_the_tile_under_the_cursor() {
        let tiles = [(0, 24, 400, 276, 11), (400, 24, 400, 276, 22), (0, 300, 800, 300, 33)];
        assert_eq!(hovered_room(&tiles, 10, 30), Some(11));
        assert_eq!(hovered_room(&tiles, 399, 299), Some(11));
        assert_eq!(hovered_room(&tiles, 400, 100), Some(22));
        assert_eq!(hovered_room(&tiles, 10, 300), Some(33));
        assert_eq!(hovered_room(&tiles, 10, 10), None, "label strip above a tile");
        assert_eq!(hovered_room(&tiles, 900, 100), None);
        assert_eq!(hovered_room(&[], 0, 0), None);
    }

    #[test]
    fn audio_ipc_commands_are_wellformed_and_pipe_names_are_unique() {
        assert_eq!(volume_command(35), r#"["set_property","volume",35]"#);
        assert_eq!(volume_command(150), r#"["set_property","volume",100]"#);
        assert_eq!(mute_command(true), r#"["set_property","mute",true]"#);
        assert_eq!(mute_command(false), r#"["set_property","mute",false]"#);
        let first = pipe_name();
        let second = pipe_name();
        assert!(first.starts_with(r"\\.\pipe\bililive-monitor-"));
        assert_ne!(first, second, "each mpv instance gets its own IPC pipe");
    }

    #[test]
    fn local_mpv_attaches_and_closes_with_the_monitor() {
        let (Some(mpv), Some(media)) = (
            std::env::var_os("BLLL_TEST_MPV"),
            std::env::var_os("BLLL_TEST_MPV_MEDIA"),
        ) else {
            return;
        };
        let mpv = PathBuf::from(mpv);
        let media = PathBuf::from(media);
        assert!(mpv.is_absolute() && mpv.is_file());
        assert!(media.is_absolute() && media.is_file());
        let media = media.to_str().expect("test media path must be UTF-8");
        assert!(!media.contains(['\r', '\n']));

        let mut monitor = Monitor::new().unwrap();
        let generation = monitor.prepare().unwrap();
        let preview = |room_id| Preview::new(room_id, super::super::PreviewFormat::Flv);
        let count = std::env::var("BLLL_TEST_MPV_COUNT")
            .ok().and_then(|n| n.parse::<u32>().ok()).unwrap_or(2);
        assert!(matches!(count, 2 | 4 | 9));
        let reserved = monitor
            .reserve(&mpv, (1..=count).map(preview).collect(), generation)
            .unwrap();
        for tile in &mut monitor.previews {
            tile.reopen(media, true).unwrap();
        }
        let surfaces: Vec<_> = monitor.previews.iter().map(|tile| tile.surface).collect();
        monitor.layout();

        let start = Instant::now();
        let mut message = MSG::default();
        let attached = loop {
            unsafe {
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                if surfaces
                    .iter()
                    .all(|&surface| !GetWindow(surface, GW_CHILD).is_null())
                {
                    break true;
                }
            }
            if start.elapsed() >= Duration::from_secs(12)
                || monitor
                    .previews
                    .iter_mut()
                    .any(|tile| !matches!(tile.child.as_mut().unwrap().try_wait(), Ok(None)))
            {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Once mpv is attached its per-tile IPC pipe accepts control commands.
        let ipc_ready = (0..100).any(|_| {
            if send_mpv(&monitor.previews[0].ipc, &mute_command(false)) {
                true
            } else {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(ipc_ready, "mpv IPC pipe should accept an audio command after attach");
        let left_edges = || {
            surfaces
                .iter()
                .map(|&surface| {
                    let mut rect = RECT::default();
                    (unsafe { GetWindowRect(surface, &mut rect) } != 0).then_some(rect.left)
                })
                .collect::<Option<Vec<_>>>()
        };
        let before_move = left_edges();
        let process_id = |tile: &Tile| tile.child.as_ref().unwrap().id();
        let old_first = process_id(&monitor.previews[0]);
        let old_second = process_id(&monitor.previews[1]);
        let (reply, _startup) = mpsc::channel();
        monitor.handle(Request::Play {
            id: reserved[0].id,
            url: media.to_owned(),
            reply: Some(reply),
        });
        assert_ne!(process_id(&monitor.previews[0]), old_first);
        assert_eq!(process_id(&monitor.previews[1]), old_second);
        assert_eq!(monitor.previews[0].surface, surfaces[0]);
        assert_eq!(monitor.previews[1].surface, surfaces[1]);
        monitor.handle(Request::Move(2, -1));
        monitor.layout();
        let after_move = left_edges();
        monitor.close();
        assert!(
            attached,
            "all {count} mpv processes should attach a child to their preview surface"
        );
        let mut before_move = before_move.expect("all native preview surfaces have positions");
        assert!(before_move[0] < before_move[1]);
        before_move.swap(0, 1);
        assert_eq!(after_move, Some(before_move));
        assert!(monitor.previews.is_empty());
        assert!(
            surfaces
                .iter()
                .all(|&surface| unsafe { IsWindow(surface) } == 0)
        );
    }
}
