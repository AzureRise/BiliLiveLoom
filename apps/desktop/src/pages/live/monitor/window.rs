use super::{ActivePreview, Grid, Layout, MAX_PREVIEWS, Preview, Span, fetch_preview_url};
use bililiveloom_core::ffmpeg_recorder::{RECORD_REFERER, RECORD_USER_AGENT};
use cpui::Waker;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, InvalidateRect};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    IDC_ARROW, IsIconic, IsWindow, LoadCursorW, MSG, MoveWindow, PM_REMOVE, PeekMessageW,
    PostMessageW, RegisterClassW, SW_RESTORE, SetForegroundWindow, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_APP, WM_CLOSE, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

type Reply<T> = mpsc::Sender<Result<T, String>>;
const CLOSE_MONITOR: u32 = WM_APP + 1;
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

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
    Show,
    Close,
}

static REQUESTS: OnceLock<Result<mpsc::Sender<Request>, String>> = OnceLock::new();
static ACTIVE: Mutex<(Grid, Vec<ActivePreview>)> = Mutex::new((Grid::Auto, Vec::new()));
static GENERATION: AtomicU64 = AtomicU64::new(0);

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
    }

    fn reopen(&mut self, url: &str) -> Result<(), String> {
        self.stop_player();
        self.retry_at = Instant::now() + RETRY_INTERVAL;
        self.child = Some(start_mpv(
            &self.executable,
            self.surface,
            self.preview.room_id,
            url,
        )?);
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
                let result = tile.reopen(&url);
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
            Request::Show => self.show(),
            Request::Close => self.close(),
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
                self.generation += 1;
                GENERATION.store(self.generation, Ordering::Release);
            }
        }
        self.show();
        Ok(self.generation)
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
                let _ = std::thread::Builder::new()
                    .name(format!("live-monitor-retry-{}", preview.room_id))
                    .spawn(move || {
                        if let Ok(url) = fetch_preview_url(preview)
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
        if let Ok(mut active) = ACTIVE.lock()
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
            waker.wake();
        }
        self.layout();
    }

    fn close(&mut self) {
        GENERATION.store(0, Ordering::Release);
        self.previews.clear();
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
            for (tile, (x, y, width, height)) in self
                .previews
                .iter()
                .zip(self.grid.tiles(&specs, size.0, size.1))
            {
                let label = height.min(24);
                MoveWindow(tile.label, x, y, width, label, 1);
                MoveWindow(tile.surface, x, y + label, width, height - label, 1);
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

fn start_mpv(executable: &Path, surface: HWND, room_id: u32, url: &str) -> Result<Child, String> {
    let mut child = Command::new(executable)
        .current_dir(executable.parent().ok_or("播放器路径无效。")?)
        .args([
            "--no-config",
            "--load-scripts=no",
            "--ytdl=no",
            "--terminal=no",
            "--input-terminal=no",
            "--load-unsafe-playlists=no",
            "--save-position-on-quit=no",
            "--tls-verify=yes",
            "--force-window=immediate",
            "--mute=yes",
            "--playlist=-",
        ])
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
            tile.reopen(media).unwrap();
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
