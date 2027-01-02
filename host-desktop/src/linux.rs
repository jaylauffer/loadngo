use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Waker;
use std::time::Instant;

use arboard::Clipboard;
use fontdue::{Font, FontSettings};
use futures::executor::LocalPool;
use futures::task::LocalSpawnExt;
use loadngo_gfx_gles::{linux_egl::LinuxEglWindowHandles, GlesBackend};
use loadngo_host_core::{
    DecodedImage, FrameDemand, FrameTiming, HostFrame, HostKey, HostKeyEvent, ImageRegistry,
    InputSnapshot, RenderOp, RenderTextHorizontalAlign, RenderTextLayoutMode, RenderTextOverflow,
    RenderTextStyle, RenderTextVerticalAlign, RenderTextVerticalMetricMode, SurfaceInfo,
    TextMetrics, WindowDescriptor, WindowIconSet,
};
use loadngo_proactor::{CompletionKind, CompletionPort, EpollPort, IoUringPort, PollEvent};
use loadngo_renderer::software::{intersect_rects, rasterize_line, RgbaCanvas, RgbaImage};
use loadngo_renderer::{FrameCommand, ImageRequest, Renderer, RendererConfig, TextRequest};
use softbuffer::{Context, Surface};
use ui_core::{
    geometry::{Color as UiColor, Point, Rect as UiRect},
    paint::PaintOp,
    Modifiers,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, KeyCode, NamedKey, PhysicalKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::platform::x11::WindowAttributesExtX11;
use winit::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use winit::window::{CursorIcon, Fullscreen, Icon, Window, WindowAttributes, WindowId};

use crate::linux_gamepad::GamepadTracker;
use crate::proactor_driver::HostProactor;

#[derive(Clone)]
pub struct DesktopFont {
    source_path: Option<String>,
    font: Arc<Font>,
}

impl DesktopFont {
    fn new(source_path: Option<String>, font: Font) -> Self {
        Self {
            source_path,
            font: Arc::new(font),
        }
    }

    pub fn source_path(&self) -> Option<&str> {
        self.source_path.as_deref()
    }
}

#[derive(Clone)]
pub struct DesktopTexture {
    image_key: Option<String>,
    width: f32,
    height: f32,
    image: Arc<DecodedImage>,
}

impl DesktopTexture {
    fn new(image_key: Option<String>, image: DecodedImage) -> Self {
        Self {
            image_key,
            width: image.width as f32,
            height: image.height as f32,
            image: Arc::new(image),
        }
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn height(&self) -> f32 {
        self.height
    }

    pub fn image_key(&self) -> Option<&str> {
        self.image_key.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopRenderBackendKind {
    Gles,
    Software,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopRenderBackendStatus {
    pub requested: DesktopRenderBackendKind,
    pub last_used: DesktopRenderBackendKind,
    pub metal_initialized: bool,
    pub metal_surface_bound: bool,
    pub detail: String,
}

#[derive(Clone)]
struct LinuxHostShared {
    state: Arc<Mutex<HostSharedState>>,
}

#[derive(Debug, Clone, Copy)]
enum LinuxUserEvent {
    Wake,
}

struct HostSharedState {
    latest_frame: HostFrame,
    pending_input: PendingInput,
    frame_epoch: u64,
    last_frame_instant: Instant,
    running: bool,
    simulate_mouse_with_touch: bool,
    cursor_visible: bool,
    resize_cursor: Option<bool>,
    /// A full-screen change the app asked for, until the event loop, which
    /// owns the window, makes it.
    fullscreen_asked: Option<bool>,
    fullscreen: bool,
    /// The same for hiding the pointer, and whether it is hidden.
    pointer_hide_asked: bool,
    pointer_hidden: bool,
    clear_color: UiColor,
    commands: Vec<FrameCommand>,
    image_registry: ImageRegistry,
    textures: HashMap<String, Arc<DecodedImage>>,
    generated_texture_cache: HashMap<String, Arc<DecodedImage>>,
    gles_upload_cache: GlesUploadCache,
    pending_redraw: bool,
    last_backend_used: DesktopRenderBackendKind,
    backend_detail: String,
    event_proxy: Option<EventLoopProxy<LinuxUserEvent>>,
    next_frame_wakers: Vec<Waker>,
    /// Set while a `next_frame(FrameDemand::Idle)` future is parked. An idle
    /// runtime has no timer to advance the frame clock, so input has to do
    /// it -- but only then. See `wake_if_idle`.
    idle_frame_pending: bool,
    /// Set by `wake_host`, from any thread; `dispatch_ready` answers it.
    wake_requested: bool,
    gamepads: GamepadTracker,
}

#[derive(Clone)]
struct PendingInput {
    mouse_x: f32,
    mouse_y: f32,
    mouse_wheel_x: f32,
    mouse_wheel_y: f32,
    mouse_pressed: bool,
    mouse_down: bool,
    mouse_released: bool,
    mouse_button: ui_core::PointerButton,
    escape_pressed: bool,
    space_pressed: bool,
    space_down: bool,
    f3_pressed: bool,
    r_pressed: bool,
    up_pressed: bool,
    down_pressed: bool,
    modifiers: Modifiers,
    key_events: Vec<HostKeyEvent>,
    keys_down: Vec<HostKey>,
    typed_text: String,
    control_text: String,
    dropped_files: Vec<std::path::PathBuf>,
    file_drag_over: bool,
}

impl Default for PendingInput {
    fn default() -> Self {
        Self {
            mouse_x: 0.0,
            mouse_y: 0.0,
            mouse_wheel_x: 0.0,
            mouse_wheel_y: 0.0,
            mouse_pressed: false,
            mouse_down: false,
            mouse_released: false,
            mouse_button: ui_core::PointerButton::Primary,
            escape_pressed: false,
            space_pressed: false,
            space_down: false,
            f3_pressed: false,
            r_pressed: false,
            up_pressed: false,
            down_pressed: false,
            modifiers: Modifiers::default(),
            key_events: Vec::new(),
            keys_down: Vec::new(),
            typed_text: String::new(),
            control_text: String::new(),
            dropped_files: Vec::new(),
            file_drag_over: false,
        }
    }
}

impl PendingInput {
    fn snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            mouse_x: self.mouse_x,
            mouse_y: self.mouse_y,
            mouse_wheel_x: self.mouse_wheel_x,
            mouse_wheel_y: self.mouse_wheel_y,
            mouse_wheel_precise: false,
            mouse_pressed: self.mouse_pressed,
            mouse_down: self.mouse_down,
            mouse_released: self.mouse_released,
            mouse_button: self.mouse_button,
            touches: [None; 8],
            escape_pressed: self.escape_pressed,
            space_pressed: self.space_pressed,
            space_down: self.space_down,
            f3_pressed: self.f3_pressed,
            r_pressed: self.r_pressed,
            up_pressed: self.up_pressed,
            down_pressed: self.down_pressed,
            modifiers: self.modifiers,
            key_events: self.key_events.clone(),
            keys_down: self.keys_down.clone(),
            typed_text: self.typed_text.clone(),
            // Gamepads do not come from winit events like everything else
            // here; `capture_frame` polls evdev and fills them in.
            gamepads: Vec::new(),
            menu_commands: Vec::new(),
            control_text: self.control_text.clone(),
            dropped_files: self.dropped_files.clone(),
            file_drag_over: self.file_drag_over,
        }
    }

    fn clear_transient(&mut self) {
        self.mouse_wheel_x = 0.0;
        self.mouse_wheel_y = 0.0;
        self.mouse_pressed = false;
        self.mouse_released = false;
        self.escape_pressed = false;
        self.space_pressed = false;
        self.f3_pressed = false;
        self.r_pressed = false;
        self.up_pressed = false;
        self.down_pressed = false;
        self.key_events.clear();
        self.typed_text.clear();
        self.control_text.clear();
        self.dropped_files.clear();
    }

    fn clear_keyboard_state(&mut self) {
        self.escape_pressed = false;
        self.space_pressed = false;
        self.space_down = false;
        self.f3_pressed = false;
        self.r_pressed = false;
        self.up_pressed = false;
        self.down_pressed = false;
        self.modifiers = Modifiers::default();
        self.key_events.clear();
        self.keys_down.clear();
        self.typed_text.clear();
        self.control_text.clear();
    }

    fn set_key_down(&mut self, key: HostKey, down: bool) {
        if down {
            if !self.keys_down.contains(&key) {
                self.keys_down.push(key);
            }
        } else {
            self.keys_down.retain(|held| *held != key);
        }
    }
}

impl Default for HostSharedState {
    fn default() -> Self {
        Self {
            latest_frame: HostFrame {
                timing: FrameTiming {
                    delta_seconds: 1.0 / 60.0,
                },
                surface: SurfaceInfo {
                    width: 1280.0,
                    height: 720.0,
                },
                input: PendingInput::default().snapshot(),
                foreground: true,
                focused: true,
                insets: loadngo_host_core::SafeAreaInsets::default(),
            },
            pending_input: PendingInput::default(),
            frame_epoch: 0,
            last_frame_instant: Instant::now(),
            running: true,
            simulate_mouse_with_touch: false,
            cursor_visible: true,
            resize_cursor: None,
            fullscreen_asked: None,
            fullscreen: false,
            pointer_hide_asked: false,
            pointer_hidden: false,
            clear_color: UiColor::rgba(0, 0, 0, 0xff),
            commands: Vec::new(),
            image_registry: ImageRegistry::new(),
            textures: HashMap::new(),
            generated_texture_cache: HashMap::new(),
            gles_upload_cache: GlesUploadCache::new(),
            pending_redraw: true,
            last_backend_used: DesktopRenderBackendKind::Unavailable,
            backend_detail: "Linux host waiting for the first frame".to_string(),
            event_proxy: None,
            next_frame_wakers: Vec::new(),
            idle_frame_pending: false,
            wake_requested: false,
            gamepads: GamepadTracker::new(),
        }
    }
}

static HOST_SHARED: OnceLock<LinuxHostShared> = OnceLock::new();
static DEFAULT_FONT: OnceLock<DesktopFont> = OnceLock::new();
static FONT_CACHE: OnceLock<Mutex<HashMap<String, DesktopFont>>> = OnceLock::new();
static TRACE_ENABLED: OnceLock<bool> = OnceLock::new();
static PROACTOR: OnceLock<HostProactor<LinuxPort>> = OnceLock::new();

/// `io_uring`, with an `epoll` fallback for whenever `IoUringPort::new()`
/// fails -- an old kernel (pre-5.1), a hardened/security-conscious distro
/// with `io_uring` disabled (a real, actively-recommended hardening step
/// given its CVE history), or a sandboxed environment (a container's
/// default seccomp profile, some Flatpak confinement) that blocks the
/// `io_uring_*` syscalls outright. Without this, any of those completely
/// ordinary desktop configurations hard-panics the whole game at launch
/// with no visible error to a player who just double-clicked it. Mirrors
/// how Android already handles this (`android.rs`'s `EpollPort`, needed
/// there because `io_uring` is seccomp-blocked for `untrusted_app`) --
/// this just applies the same fallback to desktop Linux instead of
/// assuming `io_uring` always works.
enum LinuxPort {
    Uring(Box<IoUringPort>),
    Epoll(Box<EpollPort>),
}

impl CompletionPort for LinuxPort {
    fn post(&self, envelope: loadngo_proactor::CompletionEnvelope) -> std::io::Result<()> {
        match self {
            LinuxPort::Uring(port) => port.post(envelope),
            LinuxPort::Epoll(port) => port.post(envelope),
        }
    }

    fn poll(&self, timeout: Option<std::time::Duration>) -> std::io::Result<PollEvent> {
        match self {
            LinuxPort::Uring(port) => port.poll(timeout),
            LinuxPort::Epoll(port) => port.poll(timeout),
        }
    }

    fn wake(&self) -> std::io::Result<()> {
        match self {
            LinuxPort::Uring(port) => port.wake(),
            LinuxPort::Epoll(port) => port.wake(),
        }
    }

    fn begin_shutdown(&self) {
        match self {
            LinuxPort::Uring(port) => port.begin_shutdown(),
            LinuxPort::Epoll(port) => port.begin_shutdown(),
        }
    }

    fn shutdown_complete(&self) -> bool {
        match self {
            LinuxPort::Uring(port) => port.shutdown_complete(),
            LinuxPort::Epoll(port) => port.shutdown_complete(),
        }
    }
}

fn shared() -> &'static LinuxHostShared {
    HOST_SHARED.get().expect("linux host not initialized")
}

fn lock_state() -> std::sync::MutexGuard<'static, HostSharedState> {
    shared().state.lock().expect("linux host state poisoned")
}

fn proactor() -> &'static HostProactor<LinuxPort> {
    PROACTOR.get().expect("linux proactor not initialized")
}

pub fn wake_host() {
    let Some(shared) = HOST_SHARED.get() else {
        return;
    };
    let mut state = shared.state.lock().expect("linux host state poisoned");
    if !state.running {
        return;
    }
    state.wake_requested = true;
    let proxy = state.event_proxy.clone();
    drop(state);
    if let Some(proxy) = proxy {
        let _ = proxy.send_event(LinuxUserEvent::Wake);
    }
}

fn font_cache() -> &'static Mutex<HashMap<String, DesktopFont>> {
    FONT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn trace_enabled() -> bool {
    *TRACE_ENABLED.get_or_init(|| match std::env::var("LOADNGO_LINUX_TRACE") {
        Ok(value) => {
            let normalized = value.trim().to_ascii_lowercase();
            !matches!(normalized.as_str(), "" | "0" | "false" | "no" | "off")
        }
        Err(_) => false,
    })
}

fn trace_linux(message: impl AsRef<str>) {
    if trace_enabled() {
        eprintln!("[loadngo/linux/trace] {}", message.as_ref());
    }
}

fn sanitized_typed_text(text: &str) -> Option<String> {
    let filtered: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered)
    }
}

fn init_default_font() -> DesktopFont {
    let candidates = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return DesktopFont::new(Some(path.to_string()), font);
            }
        }
    }
    panic!("failed to load a usable Linux default font");
}

fn default_font() -> &'static DesktopFont {
    DEFAULT_FONT.get_or_init(init_default_font)
}

fn load_font_from_path(path: &str) -> Result<DesktopFont, String> {
    let bytes = std::fs::read(path).map_err(|err| format!("failed to read font {path}: {err}"))?;
    let font = Font::from_bytes(bytes, FontSettings::default())
        .map_err(|err| format!("failed to parse font {path}: {err}"))?;
    Ok(DesktopFont::new(Some(path.to_string()), font))
}

fn decode_icon(icon: WindowIconSet) -> Option<Icon> {
    Icon::from_rgba(icon.medium_rgba8, 32, 32).ok()
}

fn requested_render_backend() -> DesktopRenderBackendKind {
    match std::env::var("LOADNGO_DESKTOP_BACKEND")
        .ok()
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("gles") | None => DesktopRenderBackendKind::Gles,
        Some("software") => DesktopRenderBackendKind::Software,
        _ => DesktopRenderBackendKind::Unavailable,
    }
}

fn update_backend_detail(state: &mut HostSharedState, detail: impl Into<String>) {
    let detail = detail.into();
    if state.backend_detail != detail {
        eprintln!("[loadngo/linux] {detail}");
        state.backend_detail = detail;
    }
}

fn describe_unsupported_gles_command(commands: &[FrameCommand]) -> Option<&'static str> {
    commands.iter().find_map(|command| match command {
        FrameCommand::Clear { .. } => None,
        FrameCommand::FillRect { .. } => None,
        FrameCommand::StrokeRect { .. } => None,
        FrameCommand::Image(_) => None,
        FrameCommand::Text(_) => Some("Text"),
        FrameCommand::Line { .. } => Some("Line"),
        FrameCommand::Circle { .. } => Some("Circle"),
        FrameCommand::Polyline { .. } => Some("Polyline"),
        FrameCommand::Arc { .. } => Some("Arc"),
        FrameCommand::ParticleBatch { .. } => Some("ParticleBatch"),
        // Resolved by the renderer before reaching a backend, so never the
        // reason a frame can't use GLES. See `docs/CLIP_AND_SCISSOR.md`.
        FrameCommand::PushClip { .. } | FrameCommand::PopClip => None,
    })
}

pub fn desktop_render_backend_status() -> DesktopRenderBackendStatus {
    let state = lock_state();
    DesktopRenderBackendStatus {
        requested: requested_render_backend(),
        last_used: state.last_backend_used,
        metal_initialized: false,
        metal_surface_bound: matches!(state.last_backend_used, DesktopRenderBackendKind::Gles),
        detail: state.backend_detail.clone(),
    }
}

pub(crate) fn create_persistent_log(
    config: loadngo_proactor::PersistentLogConfig,
) -> Result<loadngo_proactor::PersistentLog, String> {
    let proxy = lock_state()
        .event_proxy
        .clone()
        .ok_or("Linux event proxy unavailable")?;
    loadngo_proactor::PersistentLog::new_with_wake(proactor().handle.clone(), config, move || {
        let _ = proxy.send_event(LinuxUserEvent::Wake);
    })
    .map_err(|error| error.to_string())
}

pub fn launch(
    window: WindowDescriptor,
    icon: Option<WindowIconSet>,
    entry: impl Future<Output = ()> + 'static,
) {
    let shared = LinuxHostShared {
        state: Arc::new(Mutex::new(HostSharedState::default())),
    };
    let _ = HOST_SHARED.set(shared.clone());
    let port = match IoUringPort::new() {
        Ok(port) => LinuxPort::Uring(Box::new(port)),
        Err(err) => {
            eprintln!("[loadngo/linux] io_uring unavailable ({err}), falling back to epoll");
            LinuxPort::Epoll(Box::new(
                EpollPort::new().expect("failed to create Linux epoll proactor (fallback)"),
            ))
        }
    };
    let _ = PROACTOR.set(HostProactor::new(port));

    let event_loop = EventLoop::<LinuxUserEvent>::with_user_event()
        .build()
        .expect("failed to create Linux event loop");
    {
        let mut state = lock_state();
        state.event_proxy = Some(event_loop.create_proxy());
    }
    crate::logging::initialize(&window);
    let mut app = LinuxApp::new(window, icon, shared, Box::pin(entry));
    if let Err(err) = event_loop.run_app(&mut app) {
        eprintln!("[loadngo/linux] event loop failed: {err}");
    }
    crate::logging::shutdown();
}

pub fn capture_frame() -> HostFrame {
    // Before taking the state lock: a due report does I/O.
    crate::frame_metrics::maybe_report(|line| eprintln!("{line}"));
    let mut state = lock_state();
    read_frame(&mut state)
}

/// The published frame, with the input that has arrived by now.
///
/// A press edge belongs to the *read*. A caller that reads twice must not see
/// the same edge twice (that live-locked sng-roguelite's achievements
/// screen), so reading clears the edges; and a caller must not lose one it
/// never saw, so what is cleared is exactly what is handed over. Handing
/// over the input as it was when the frame was published lost presses: any
/// event can wake an idle app, and a key that arrives between that and the
/// read is not in the published frame.
fn read_frame(state: &mut HostSharedState) -> HostFrame {
    let mut input = state.pending_input.snapshot();
    state.pending_input.clear_transient();
    // Polled for the same reason here rather than when a frame is published,
    // the same place macOS polls.
    input.gamepads = state.gamepads.poll();
    HostFrame {
        input,
        ..state.latest_frame.clone()
    }
}

pub async fn next_frame(demand: FrameDemand) {
    // Historically this registered its wake-up by spawning a fresh OS
    // thread per `next_frame()` call -- one blocked on the shared Condvar,
    // plus (for `FrameDemand::After`) a second doing `thread::sleep`. That
    // ran once per frame (every ~16ms at 60 FPS), permanently churning
    // threads never accounted for in the idle/active game loop cost. Both
    // are now handled on the winit main thread instead: a due `Waker` is
    // stored directly in `HostSharedState::next_frame_wakers` and woken in
    // place wherever `advance_frame_clock` already runs (`resumed`, the
    // timer below, `wake_host()`), and the delay itself is a deferred
    // completion on the shared `loadngo_proactor::Proactor<LinuxPort>`
    // (see `proactor()`/`schedule_frame_timer`), driven by
    // `ControlFlow::WaitUntil` in `LinuxApp::about_to_wait` -- no thread at
    // all.
    struct NextFrameFuture {
        demand: FrameDemand,
        observed_epoch: u64,
        waker_registered: bool,
        timer_registered: bool,
    }

    impl Future for NextFrameFuture {
        type Output = ();

        fn poll(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            {
                let mut state = lock_state();
                if !state.running {
                    return std::task::Poll::Pending;
                }
                if state.frame_epoch > self.observed_epoch {
                    self.observed_epoch = state.frame_epoch;
                    return std::task::Poll::Ready(());
                }
                if !self.waker_registered {
                    self.waker_registered = true;
                    state.next_frame_wakers.push(cx.waker().clone());
                }
                if matches!(self.demand, FrameDemand::Idle | FrameDemand::IdleUntil(_)) {
                    state.idle_frame_pending = true;
                }
            }
            if !self.timer_registered {
                if let FrameDemand::After(delay) | FrameDemand::IdleUntil(delay) = self.demand {
                    self.timer_registered = true;
                    schedule_frame_timer(delay);
                }
            }
            std::task::Poll::Pending
        }
    }

    let observed_epoch = lock_state().frame_epoch;
    NextFrameFuture {
        demand,
        observed_epoch,
        waker_registered: false,
        timer_registered: false,
    }
    .await;
}

fn schedule_frame_timer(delay: std::time::Duration) {
    proactor()
        .handle
        .defer_for(delay, CompletionKind::Timer, 0, move |_| {
            let mut state = lock_state();
            if !state.running {
                return;
            }
            advance_frame_clock(&mut state, "timer");
            let proxy = state.event_proxy.clone();
            drop(state);
            if let Some(proxy) = proxy {
                let _ = proxy.send_event(LinuxUserEvent::Wake);
            }
        })
        .expect("failed to schedule Linux frame timer");
}

/// Advances the frame clock if -- and only if -- a `FrameDemand::Idle`
/// future is parked.
///
/// Without this an idle runtime never observes input at all: a parked
/// `NextFrameFuture` waits for `frame_epoch` to move, and only the frame
/// timer moves it, and an idle runtime has no timer. `sng-mahjong` is the
/// first game to ask for `Idle`, and on Linux it could not be clicked at
/// all -- input reached `pending_input` and stopped there.
///
/// The guard is the whole point. `window_event` deliberately does not bump
/// `frame_epoch`, because doing so on every raw event made `next_frame()`
/// resolve at OS key-repeat rate instead of the caller's requested cadence
/// (see the note at the top of that function). That reasoning is about a
/// *paced* runtime and does not apply to an idle one, which has asked for
/// precisely this behaviour: nothing is scheduled, so wake me when
/// something happens.
fn wake_if_idle() {
    let mut state = lock_state();
    if !state.running || !state.idle_frame_pending {
        return;
    }
    advance_frame_clock(&mut state, "idle-input");
}

pub fn simulate_mouse_with_touch(enabled: bool) {
    let mut state = lock_state();
    state.simulate_mouse_with_touch = enabled;
}

/// A writable, per-app directory for small local persistence (achievement
/// records, local profile state, ...) — created if it doesn't exist yet.
/// Follows the XDG Base Directory spec: `$XDG_DATA_HOME/<app_id>`, falling
/// back to `$HOME/.local/share/<app_id>`. `app_id` should be a stable,
/// filesystem-safe identifier so multiple games on the same machine don't
/// collide.
pub fn app_data_dir(app_id: &str) -> Result<String, String> {
    let base = if let Ok(xdg_data_home) = std::env::var("XDG_DATA_HOME") {
        Path::new(&xdg_data_home).to_path_buf()
    } else {
        let home = std::env::var("HOME").map_err(|err| format!("HOME is not set: {err}"))?;
        Path::new(&home).join(".local").join("share")
    };
    let dir = base.join(app_id);
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    dir.into_os_string()
        .into_string()
        .map_err(|value| format!("app data path is not valid UTF-8: {value:?}"))
}

/// Runs `job` on the host's bounded worker pool; its result comes back as a
/// completion on the host proactor and wakes the event loop, so an app with
/// an idle frame demand takes it at once. See [`crate::Offloaded`].
pub fn offload<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> crate::Offloaded<T> {
    crate::offload::offload_through_with_wake(proactor().handle.clone(), job, wake_host)
}

/// A result another thread will deliver: finish the [`crate::Completer`]
/// from any thread and read the [`crate::Offloaded`] like an offloaded job's.
/// Delivery wakes the event loop, as an offloaded job's does.
pub fn completion<T: Send + 'static>() -> (crate::Completer<T>, crate::Offloaded<T>) {
    let handle = proactor().handle.clone();
    crate::offload::completion_via(move |store| {
        if handle.enqueue_work(move |_| store()).is_ok() {
            wake_host();
        }
    })
}

/// A [`crate::FrameWaker`] any thread can use to get the app a frame.
pub fn frame_waker() -> crate::FrameWaker {
    crate::FrameWaker::new(wake_host)
}

pub async fn load_bytes(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|err| format!("failed to read {path}: {err}"))
}

pub async fn load_text(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|err| format!("failed to read text {path}: {err}"))
}

pub fn asset_exists(path: &str) -> bool {
    Path::new(path).exists()
}

pub fn set_text_cursor_active(active: bool) {
    let mut state = lock_state();
    state.cursor_visible = !active;
    state.pending_redraw = true;
}

/// Makes the window cover its screen with no frame, or takes it back. The
/// window system makes the change, so [`is_fullscreen`] and the surface's
/// size follow over the next frames.
pub fn set_fullscreen(on: bool) {
    lock_state().fullscreen_asked = Some(on);
}

/// Whether the window covers its screen now.
pub fn is_fullscreen() -> bool {
    lock_state().fullscreen
}

/// Hides the pointer until it next moves.
pub fn hide_pointer_until_moved() {
    lock_state().pointer_hide_asked = true;
}

/// Not built yet on Linux: the desktop's own idle settings hold. Wayland
/// has the idle-inhibit protocol for it, X11 the screen saver extension.
pub fn keep_display_on(_on: bool) {}

pub fn set_resize_cursor_active(cursor: Option<bool>) {
    let mut state = lock_state();
    state.resize_cursor = cursor;
    state.pending_redraw = true;
}

pub fn read_clipboard_text() -> Result<Option<String>, String> {
    let mut clipboard = Clipboard::new().map_err(|err| format!("clipboard unavailable: {err}"))?;
    match clipboard.get_text() {
        Ok(text) => Ok(Some(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(err) => Err(format!("failed to read clipboard text: {err}")),
    }
}

pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|err| format!("clipboard unavailable: {err}"))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|err| format!("failed to write clipboard text: {err}"))
}

pub async fn load_font(path: &str) -> Result<DesktopFont, String> {
    load_font_from_path(path)
}

/// See `base_language_tag`'s doc comment in `lib.rs` for the contract.
/// `LANGUAGE` (a GNU gettext extension, colon-separated preference list)
/// takes priority when set, matching standard gettext behavior; falls
/// through to `LC_ALL` then `LANG`, and finally `"en"` if none of them
/// parse to anything usable.
#[must_use]
pub fn system_locale() -> String {
    std::env::var("LANGUAGE")
        .ok()
        .and_then(|value| value.split(':').find_map(crate::base_language_tag))
        .or_else(|| {
            std::env::var("LC_ALL")
                .ok()
                .and_then(|value| crate::base_language_tag(&value))
        })
        .or_else(|| {
            std::env::var("LANG")
                .ok()
                .and_then(|value| crate::base_language_tag(&value))
        })
        .unwrap_or_else(|| "en".to_string())
}

pub fn measure_text_metrics(
    text: &str,
    font: Option<&DesktopFont>,
    font_size: u16,
    font_scale: f32,
) -> TextMetrics {
    measure_text_impl(text, font.unwrap_or(default_font()), font_size, font_scale)
}

pub fn wrap_text_lines(
    text: &str,
    font: Option<&DesktopFont>,
    font_size: u16,
    font_scale: f32,
    max_width: f32,
) -> Vec<String> {
    let font = font.unwrap_or(default_font());
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current_line = String::new();
        for word in raw_line.split_whitespace() {
            if current_line.is_empty() {
                current_line.push_str(word);
                continue;
            }
            let candidate = format!("{current_line} {word}");
            if measure_text_impl(&candidate, font, font_size, font_scale).width <= max_width {
                current_line = candidate;
            } else {
                lines.push(current_line);
                current_line = word.to_string();
            }
        }
        if !current_line.is_empty() {
            lines.push(current_line);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[allow(clippy::too_many_arguments)] // public cross-platform API shared by all backend impls (macos/windows/ios/android/fallback mirror this exact signature) and consumed externally by sng-rusty - restructuring is a real breaking-API change, out of scope for a lint pass
pub fn render_text_lines(
    lines: &[String],
    x: f32,
    y: f32,
    font: Option<&DesktopFont>,
    font_size: u16,
    font_scale: f32,
    color: UiColor,
    line_spacing: f32,
) {
    let line_step = ui_core::multiline_line_step(font_size) * font_scale.max(0.01);
    let line_box_height = ui_core::single_line_text_box_height(font_size) * font_scale.max(0.01);
    let mut ops = Vec::new();
    let mut current_y = y;
    for line in lines {
        ops.push(RenderOp::Text {
            rect: UiRect {
                x,
                y: current_y,
                width: 4096.0,
                height: line_box_height,
            },
            text: line.clone(),
            style: RenderTextStyle {
                color,
                font_size,
                horizontal_align: RenderTextHorizontalAlign::Left,
                vertical_align: RenderTextVerticalAlign::Top,
                layout_mode: RenderTextLayoutMode::SingleLine,
                overflow: RenderTextOverflow::Clip,
                ..RenderTextStyle::default()
            },
        });
        current_y += line_step + line_spacing;
    }
    render_ops(&ops, font);
}

pub fn render_ops(ops: &[RenderOp], _font: Option<&DesktopFont>) {
    let mut commands = Renderer::new(RendererConfig::default()).encode_render_ops(ops);
    if let Some(font_source) = _font.and_then(DesktopFont::source_path).map(str::to_string) {
        apply_font_source_to_commands(&mut commands, &font_source);
    }
    let mut state = lock_state();
    state.commands.extend(commands);
    state.pending_redraw = true;
}

pub fn render_widget_paint_ops(ops: &[PaintOp]) {
    let commands = Renderer::new(RendererConfig::default()).encode_paint_ops(ops);
    let mut state = lock_state();
    state.commands.extend(commands);
    state.pending_redraw = true;
}

pub fn clear(color: UiColor) {
    let mut state = lock_state();
    state.clear_color = color;
    state.commands.clear();
    state.commands.push(FrameCommand::Clear { color });
    state.pending_redraw = true;
}

pub fn draw_plain_text(text: &str, x: f32, y: f32, size: f32, color: UiColor) -> TextMetrics {
    let font_size = size.max(1.0).round() as u16;
    let metrics = measure_text_metrics(text, None, font_size, 1.0);
    render_ops(
        &[RenderOp::Text {
            rect: UiRect {
                x,
                y,
                width: metrics.width.ceil(),
                height: metrics.height.ceil(),
            },
            text: text.to_string(),
            style: RenderTextStyle {
                color,
                font_size,
                ..RenderTextStyle::default()
            },
        }],
        None,
    );
    metrics
}

pub fn blit_texture(texture: &DesktopTexture, rect: UiRect, alpha: f32) {
    let mut state = lock_state();
    let key = texture
        .image_key
        .clone()
        .unwrap_or_else(|| format!("anon:{}", Arc::as_ptr(&texture.image) as usize));
    state.textures.insert(key.clone(), texture.image.clone());
    state.commands.push(FrameCommand::Image(ImageRequest {
        rect,
        clip_rect: None,
        image_key: key,
        alpha,
    }));
    state.pending_redraw = true;
}

pub fn upload_texture(image: &DecodedImage) -> Result<DesktopTexture, String> {
    upload_texture_with_image_key(None, image)
}

pub fn upload_texture_with_image_key(
    image_key: Option<&str>,
    image: &DecodedImage,
) -> Result<DesktopTexture, String> {
    image.validate_rgba8()?;
    let texture = DesktopTexture::new(image_key.map(str::to_string), image.clone());
    if let Some(image_key) = image_key {
        let mut state = lock_state();
        state
            .image_registry
            .insert(image_key.to_string(), image.clone());
        state
            .textures
            .insert(image_key.to_string(), Arc::new(image.clone()));
    }
    Ok(texture)
}

pub fn draw_texture_fit(texture: &DesktopTexture, x: f32, y: f32, width: f32, height: f32) {
    blit_texture(
        texture,
        UiRect {
            x,
            y,
            width,
            height,
        },
        1.0,
    );
}

pub fn draw_rectangle(x: f32, y: f32, w: f32, h: f32, color: UiColor) {
    render_ops(
        &[RenderOp::FillRect {
            rect: UiRect {
                x,
                y,
                width: w,
                height: h,
            },
            color,
        }],
        None,
    );
}

pub fn draw_rectangle_lines(x: f32, y: f32, w: f32, h: f32, thickness: f32, color: UiColor) {
    render_ops(
        &[RenderOp::StrokeRect {
            rect: UiRect {
                x,
                y,
                width: w,
                height: h,
            },
            color,
            thickness: thickness.max(1.0) as i32,
        }],
        None,
    );
}

pub fn draw_text(text: &str, x: f32, y: f32, size: f32, color: UiColor) {
    let _ = draw_plain_text(text, x, y, size, color);
}

pub fn measure_text(text: &str, _font: Option<()>, font_size: u16, font_scale: f32) -> TextMetrics {
    measure_text_metrics(text, None, font_size, font_scale)
}

#[derive(Clone, Copy)]
struct SoftwareTextLineLayout {
    px: f32,
    line_height: f32,
    baseline_offset: f32,
}

fn software_text_line_layout(
    font: &DesktopFont,
    font_size: u16,
    font_scale: f32,
) -> SoftwareTextLineLayout {
    let px = (font_size as f32 * font_scale.max(0.01)).max(1.0);
    if let Some(metrics) = font.font.horizontal_line_metrics(px) {
        return SoftwareTextLineLayout {
            px,
            line_height: metrics.new_line_size.max(px),
            baseline_offset: metrics.ascent.max(0.0),
        };
    }

    SoftwareTextLineLayout {
        px,
        line_height: px,
        baseline_offset: px * 0.8,
    }
}

fn measure_text_impl(
    text: &str,
    font: &DesktopFont,
    font_size: u16,
    font_scale: f32,
) -> TextMetrics {
    let layout = software_text_line_layout(font, font_size, font_scale);
    let mut max_width = 0.0f32;
    let mut line_count = 0usize;
    // Widths come from `loadngo-text-shaping`, which keeps the host font's
    // own advances for what it can draw and shapes Thai, Sinhala and
    // Simplified Chinese with the bundled faces.
    for line in text.split('\n') {
        max_width = max_width.max(loadngo_text_shaping::line_width(
            &font.font, line, layout.px,
        ));
        line_count += 1;
    }
    TextMetrics {
        width: max_width,
        height: layout.line_height.max(1.0) * line_count as f32,
    }
}

struct LinuxApp {
    descriptor: WindowDescriptor,
    icon: Option<WindowIconSet>,
    shared: LinuxHostShared,
    entry: Option<Pin<Box<dyn Future<Output = ()>>>>,
    pool: LocalPool,
    window: Option<Arc<Window>>,
    window_id: Option<WindowId>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    gles_backend: Option<GlesBackend>,
}

impl LinuxApp {
    fn new(
        descriptor: WindowDescriptor,
        icon: Option<WindowIconSet>,
        shared: LinuxHostShared,
        entry: Pin<Box<dyn Future<Output = ()>>>,
    ) -> Self {
        Self {
            descriptor,
            icon,
            shared,
            entry: Some(entry),
            pool: LocalPool::new(),
            window: None,
            window_id: None,
            surface: None,
            gles_backend: None,
        }
    }

    fn publish_frame(&mut self, source: &str) {
        let mut state = self.shared.state.lock().expect("linux host state poisoned");
        advance_frame_clock(&mut state, source);
    }

    fn shutdown_graphics(&mut self) {
        trace_linux(format!(
            "shutdown_graphics gles_backend={} surface={} window={}",
            self.gles_backend.is_some(),
            self.surface.is_some(),
            self.window.is_some()
        ));
        self.gles_backend = None;
        self.surface = None;
        self.window_id = None;
        self.window = None;
    }

    /// Makes the window changes the app asked for since the last time.
    fn apply_window_requests(&self) {
        let Some(window) = &self.window else {
            return;
        };
        let (fullscreen, hide_pointer) = {
            let mut state = lock_state();
            let hide = std::mem::take(&mut state.pointer_hide_asked);
            state.pointer_hidden |= hide;
            (state.fullscreen_asked.take(), hide)
        };
        if let Some(on) = fullscreen {
            window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        }
        if hide_pointer {
            window.set_cursor_visible(false);
        }
        let now = window.fullscreen().is_some();
        lock_state().fullscreen = now;
    }

    fn request_redraw_if_needed(&self) {
        if let Some(window) = &self.window {
            let state = lock_state();
            if state.pending_redraw {
                REDRAW_REQUEST_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                window.request_redraw();
            }
        }
    }
}

static REDRAW_REQUEST_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ABOUT_TO_WAIT_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl ApplicationHandler<LinuxUserEvent> for LinuxApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let mut attrs = WindowAttributes::default()
            .with_title(self.descriptor.title.clone())
            .with_inner_size(LogicalSize::new(
                self.descriptor.width.unwrap_or(1280) as f64,
                self.descriptor.height.unwrap_or(720) as f64,
            ));
        if let Some(class) = self.descriptor.linux_wm_class {
            // The X11 class and the Wayland app_id: what compositor window rules,
            // task bars and .desktop files match on.
            attrs = WindowAttributesExtX11::with_name(attrs, class.to_string(), class.to_string());
            attrs =
                WindowAttributesExtWayland::with_name(attrs, class.to_string(), class.to_string());
        }
        if let Some(icon) = self.icon.clone().and_then(decode_icon) {
            attrs = attrs.with_window_icon(Some(icon));
        }

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("failed to create Linux window"),
        );
        let context = Context::new(window.clone()).expect("failed to create softbuffer context");
        let surface =
            Surface::new(&context, window.clone()).expect("failed to create softbuffer surface");
        let size = window.inner_size();

        {
            let mut state = lock_state();
            state.latest_frame.surface = SurfaceInfo {
                width: size.width as f32,
                height: size.height as f32,
            };
            // With GLES requested, the lines below report whether it bound;
            // software then only draws what GLES cannot.
            if !matches!(requested_render_backend(), DesktopRenderBackendKind::Gles) {
                update_backend_detail(&mut state, "Linux software renderer active");
            }
        }

        if matches!(requested_render_backend(), DesktopRenderBackendKind::Gles) {
            let handles = match (window.display_handle(), window.window_handle()) {
                (Ok(display), Ok(window_handle)) => Some(LinuxEglWindowHandles {
                    display_handle: display.as_raw(),
                    window_handle: window_handle.as_raw(),
                }),
                _ => None,
            };
            if let Some(handles) = handles.as_ref() {
                let mut state = lock_state();
                match (handles.display_handle, handles.window_handle) {
                    (RawDisplayHandle::Wayland(_), RawWindowHandle::Wayland(_)) => {
                        update_backend_detail(
                            &mut state,
                            "Linux GLES requested; attempting Wayland EGL binding",
                        );
                    }
                    (RawDisplayHandle::Xlib(_), RawWindowHandle::Xlib(_))
                    | (RawDisplayHandle::Xcb(_), RawWindowHandle::Xcb(_)) => {
                        update_backend_detail(
                            &mut state,
                            "Linux GLES requested; attempting X11/Xcb EGL binding",
                        );
                    }
                    _ => {
                        update_backend_detail(
                            &mut state,
                            "Linux GLES requested; unsupported native window-handle combination",
                        );
                    }
                }
            }
            match handles.as_ref().map(|handles| {
                GlesBackend::try_bind_linux_window(handles, size.width as i32, size.height as i32)
            }) {
                Some(Ok(backend)) => {
                    self.gles_backend = Some(backend);
                    let mut state = lock_state();
                    update_backend_detail(
                        &mut state,
                        "Linux GLES backend bound to the native window",
                    );
                }
                Some(Err(err)) => {
                    let mut state = lock_state();
                    update_backend_detail(
                        &mut state,
                        format!("Linux GLES backend unavailable: {err}"),
                    );
                }
                None => {
                    let mut state = lock_state();
                    update_backend_detail(
                        &mut state,
                        "Linux GLES backend unavailable: failed to obtain raw window handles",
                    );
                }
            }
        }

        self.window_id = Some(window.id());
        self.surface = Some(surface);
        self.window = Some(window);
        if let Some(entry) = self.entry.take() {
            let shared = self.shared.clone();
            self.pool
                .spawner()
                .spawn_local(async move {
                    entry.await;
                    let mut state = shared.state.lock().expect("linux host state poisoned");
                    state.running = false;
                })
                .expect("failed to spawn Linux runtime future");
        }
        self.publish_frame("resumed");
        self.request_redraw_if_needed();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        // Note: these handlers deliberately do NOT call `publish_frame()` /
        // bump `frame_epoch`. That used to happen on every raw window event
        // (including OS keyboard auto-repeat), which meant `next_frame()`
        // resolved at raw input-event rate instead of the caller's requested
        // `FrameDemand` cadence -- e.g. holding a key down drove the game's
        // simulate+render+present loop at OS key-repeat rate rather than
        // ~60 Hz, degrading both tick pacing and input responsiveness the
        // longer the key stayed held. `pending_input` is still updated
        // directly here so the next real tick (driven by the `next_frame`
        // timer, `resumed`, or an explicit `wake_host()` call) observes the
        // latest state; only `pending_redraw` is set so the compositor can
        // repaint promptly without forcing an extra logical frame.
        //
        // A redraw is the host presenting what the runtime already drew, not
        // something the runtime is waiting for: waking on it made every idle
        // app draw again after each present, at the display's rate.
        let wakes_idle_runtime = !matches!(event, WindowEvent::RedrawRequested);
        match event {
            WindowEvent::CloseRequested => {
                trace_linux("window_event CloseRequested");
                let mut state = self.shared.state.lock().expect("linux host state poisoned");
                state.running = false;
                drop(state);
                self.shutdown_graphics();
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                if let (Some(window), Some(surface)) = (&self.window, &mut self.surface) {
                    let resize_cursor = lock_state().resize_cursor;
                    window.set_cursor(match resize_cursor {
                        Some(true) => CursorIcon::ColResize,
                        Some(false) => CursorIcon::RowResize,
                        None => CursorIcon::Default,
                    });
                    let started = Instant::now();
                    present(surface, window.inner_size(), &mut self.gles_backend);
                    if trace_enabled() {
                        let redraw_requests =
                            REDRAW_REQUEST_COUNT.swap(0, std::sync::atomic::Ordering::Relaxed);
                        let about_to_wait_calls =
                            ABOUT_TO_WAIT_COUNT.swap(0, std::sync::atomic::Ordering::Relaxed);
                        trace_linux(format!(
                            "present duration_ms={:.3} redraw_requests_since_last={redraw_requests} about_to_wait_calls_since_last={about_to_wait_calls}",
                            started.elapsed().as_secs_f64() * 1000.0,
                        ));
                    }
                }
                let mut state = lock_state();
                state.pending_redraw = false;
            }
            WindowEvent::Resized(size) => {
                let mut state = lock_state();
                state.latest_frame.surface = SurfaceInfo {
                    width: size.width as f32,
                    height: size.height as f32,
                };
                state.pending_redraw = true;
                if let Some(backend) = self.gles_backend.as_mut() {
                    backend.update_surface_size(size.width as i32, size.height as i32);
                }
            }
            WindowEvent::Focused(focused) => {
                let mut state = lock_state();
                state.latest_frame.focused = focused;
                if !focused {
                    state.pending_input.clear_keyboard_state();
                }
                state.pending_redraw = true;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let mut state = lock_state();
                state.pending_input.mouse_x = position.x as f32;
                state.pending_input.mouse_y = position.y as f32;
                let resize_cursor = state.resize_cursor;
                let was_hidden = std::mem::take(&mut state.pointer_hidden);
                drop(state);
                if let Some(window) = &self.window {
                    if was_hidden {
                        window.set_cursor_visible(true);
                    }
                    window.set_cursor(match resize_cursor {
                        Some(true) => CursorIcon::ColResize,
                        Some(false) => CursorIcon::RowResize,
                        None => CursorIcon::Default,
                    });
                }
                let mut state = lock_state();
                state.pending_redraw = true;
            }
            WindowEvent::MouseInput {
                state: button_state,
                button,
                ..
            } => {
                let button = match button {
                    MouseButton::Left => Some(ui_core::PointerButton::Primary),
                    MouseButton::Right => Some(ui_core::PointerButton::Secondary),
                    MouseButton::Middle => Some(ui_core::PointerButton::Middle),
                    _ => None,
                };
                if let Some(button) = button {
                    let mut state = lock_state();
                    state.pending_input.mouse_button = button;
                    match button_state {
                        ElementState::Pressed => {
                            state.pending_input.mouse_pressed = true;
                            state.pending_input.mouse_down = true;
                        }
                        ElementState::Released => {
                            state.pending_input.mouse_released = true;
                            state.pending_input.mouse_down = false;
                        }
                    }
                    state.pending_redraw = true;
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let mut state = lock_state();
                match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        state.pending_input.mouse_wheel_x += x;
                        state.pending_input.mouse_wheel_y += y;
                    }
                    MouseScrollDelta::PixelDelta(PhysicalPosition { x, y }) => {
                        state.pending_input.mouse_wheel_x += x as f32 / 24.0;
                        state.pending_input.mouse_wheel_y += y as f32 / 24.0;
                    }
                }
                state.pending_redraw = true;
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                let mut state = lock_state();
                if let Some(filtered) = sanitized_typed_text(&text) {
                    state.pending_input.typed_text.push_str(&filtered);
                }
                state.pending_redraw = true;
            }
            WindowEvent::ModifiersChanged(mods) => {
                let mut state = lock_state();
                state.pending_input.modifiers = Modifiers {
                    shift: mods.state().shift_key(),
                    ctrl: mods.state().control_key(),
                    alt: mods.state().alt_key(),
                    meta: mods.state().super_key(),
                };
                state.pending_redraw = true;
            }
            WindowEvent::HoveredFile(_) => {
                lock_state().pending_input.file_drag_over = true;
            }
            WindowEvent::HoveredFileCancelled => {
                lock_state().pending_input.file_drag_over = false;
            }
            WindowEvent::DroppedFile(path) => {
                let mut state = lock_state();
                state.pending_input.file_drag_over = false;
                state.pending_input.dropped_files.push(path);
                state.pending_redraw = true;
            }
            WindowEvent::KeyboardInput { event, .. } => {
                handle_keyboard_input(event);
                lock_state().pending_redraw = true;
            }
            _ => {}
        }
        // Covers every arm above rather than each one individually: any
        // window event but a redraw may be the thing an idle runtime is
        // waiting for.
        if wakes_idle_runtime {
            wake_if_idle();
        }
        self.request_redraw_if_needed();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        ABOUT_TO_WAIT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Dispatch any proactor deferred work that's now due (this is what
        // actually fires a `FrameDemand::After` timer and wakes the future
        // waiting on it) before giving the async runtime a chance to make
        // progress from that wake-up.
        dispatch_ready(&shared().state, || proactor().drain_ready());
        self.pool.run_until_stalled();
        {
            let state = lock_state();
            if !state.running {
                drop(state);
                self.shutdown_graphics();
                event_loop.exit();
                return;
            }
        }
        self.apply_window_requests();
        self.request_redraw_if_needed();
        // Block until the next deferred deadline (a pending frame timer)
        // instead of busy-polling; a real event, user event (e.g. an
        // external `wake_host()`), or the timer itself elapsing all bring
        // the loop back here.
        event_loop.set_control_flow(match proactor().proactor.next_deadline() {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: LinuxUserEvent) {
        self.request_redraw_if_needed();
    }
}

/// Dispatches what is ready with `drain`, then gives the app a frame if a
/// wake was asked for, in which it finds what was dispatched.
///
/// The order matters. A worker queues its result and then asks for the wake,
/// while this thread may be anywhere, in the app's own frame too. When the
/// wake itself moved the frame clock, a frame under way or about to run used
/// it up before the result was dispatched, and the app went idle with the
/// result waiting (a fractal tour stood still on a Pi, 2027-01-02). Here the
/// request is read before the drain, so the drain is sure to carry its work;
/// one that comes later is answered on the turn its own event brings.
fn dispatch_ready(state: &Mutex<HostSharedState>, drain: impl FnOnce()) {
    let lock = || state.lock().expect("linux host state poisoned");
    let wake_requested = std::mem::take(&mut lock().wake_requested);
    drain();
    let mut state = lock();
    if wake_requested && state.running {
        advance_frame_clock(&mut state, "wake_host");
    }
}

fn advance_frame_clock(state: &mut HostSharedState, source: &str) {
    let now = Instant::now();
    let dt = now.saturating_duration_since(state.last_frame_instant);
    state.last_frame_instant = now;
    crate::frame_metrics::record_interval(dt);
    state.latest_frame = HostFrame {
        timing: FrameTiming {
            delta_seconds: dt.as_secs_f32().max(1.0 / 240.0),
        },
        surface: state.latest_frame.surface,
        input: state.pending_input.snapshot(),
        foreground: true,
        focused: state.latest_frame.focused,
        insets: loadngo_host_core::SafeAreaInsets::default(),
    };
    state.frame_epoch = state.frame_epoch.saturating_add(1);
    state.pending_redraw = true;
    state.idle_frame_pending = false;
    if !state.next_frame_wakers.is_empty() {
        crate::frame_metrics::record_wake();
    }
    for waker in state.next_frame_wakers.drain(..) {
        waker.wake();
    }
    if trace_enabled() {
        trace_linux(format!(
            "advance_frame_clock source={source} epoch={} dt_ms={:.3} key_events={} keys_down={}",
            state.frame_epoch,
            dt.as_secs_f64() * 1000.0,
            state.latest_frame.input.key_events.len(),
            state.latest_frame.input.keys_down.len(),
        ));
    }
}

fn handle_keyboard_input(event: winit::event::KeyEvent) {
    let pressed = event.state == ElementState::Pressed;
    let host_key = map_host_key(&event);
    if trace_enabled() {
        trace_linux(format!(
            "handle_keyboard_input key={host_key:?} pressed={pressed} repeat={}",
            event.repeat,
        ));
    }
    let mut state = lock_state();
    let modifiers = state.pending_input.modifiers;

    if let Some(host_key) = host_key {
        state.pending_input.set_key_down(host_key, pressed);
    }

    match event.physical_key {
        PhysicalKey::Code(KeyCode::Escape) if pressed => state.pending_input.escape_pressed = true,
        PhysicalKey::Code(KeyCode::Space) => {
            state.pending_input.space_down = pressed;
            if pressed {
                state.pending_input.space_pressed = true;
            }
        }
        PhysicalKey::Code(KeyCode::F3) if pressed => state.pending_input.f3_pressed = true,
        PhysicalKey::Code(KeyCode::KeyR) if pressed => state.pending_input.r_pressed = true,
        PhysicalKey::Code(KeyCode::ArrowUp) if pressed => state.pending_input.up_pressed = true,
        PhysicalKey::Code(KeyCode::ArrowDown) if pressed => state.pending_input.down_pressed = true,
        _ => {}
    }

    if pressed {
        if modifiers.ctrl && !modifiers.meta {
            if let WinitKey::Character(text) = &event.logical_key {
                let mut chars = text.chars();
                if let (Some(ch), None) = (chars.next(), chars.next()) {
                    if let Some(code) = InputSnapshot::control_code(ch) {
                        state.pending_input.control_text.push(code);
                    }
                }
            }
        }
        if !modifiers.ctrl && !modifiers.meta {
            if let Some(text) = event.text.as_ref() {
                if let Some(filtered) = sanitized_typed_text(text.as_str()) {
                    state.pending_input.typed_text.push_str(&filtered);
                }
            }
        }
        if let Some(host_key) = host_key {
            state.pending_input.key_events.push(HostKeyEvent {
                key: host_key,
                modifiers,
            });
        }
    }
}

fn map_host_key(event: &winit::event::KeyEvent) -> Option<HostKey> {
    match &event.logical_key {
        WinitKey::Named(NamedKey::Escape) => Some(HostKey::Escape),
        WinitKey::Named(NamedKey::Space) => Some(HostKey::Space),
        WinitKey::Named(NamedKey::ArrowUp) => Some(HostKey::Up),
        WinitKey::Named(NamedKey::ArrowDown) => Some(HostKey::Down),
        WinitKey::Named(NamedKey::ArrowLeft) => Some(HostKey::Left),
        WinitKey::Named(NamedKey::ArrowRight) => Some(HostKey::Right),
        WinitKey::Named(NamedKey::Home) => Some(HostKey::Home),
        WinitKey::Named(NamedKey::End) => Some(HostKey::End),
        WinitKey::Named(NamedKey::PageUp) => Some(HostKey::PageUp),
        WinitKey::Named(NamedKey::PageDown) => Some(HostKey::PageDown),
        WinitKey::Named(NamedKey::Enter) => Some(HostKey::Enter),
        WinitKey::Named(NamedKey::Tab) => Some(HostKey::Tab),
        WinitKey::Named(NamedKey::Backspace) => Some(HostKey::Backspace),
        WinitKey::Named(NamedKey::Delete) => Some(HostKey::Delete),
        WinitKey::Character(text) => match text.to_ascii_uppercase().as_str() {
            "A" => Some(HostKey::A),
            "C" => Some(HostKey::C),
            "D" => Some(HostKey::D),
            "F" => Some(HostKey::F),
            "R" => Some(HostKey::R),
            "S" => Some(HostKey::S),
            "T" => Some(HostKey::T),
            "V" => Some(HostKey::V),
            "W" => Some(HostKey::W),
            "X" => Some(HostKey::X),
            "O" => Some(HostKey::O),
            "Q" => Some(HostKey::Q),
            "N" => Some(HostKey::N),
            "L" => Some(HostKey::L),
            "Y" => Some(HostKey::Y),
            "Z" => Some(HostKey::Z),
            _ => None,
        },
        _ => match event.physical_key {
            PhysicalKey::Code(KeyCode::F3) => Some(HostKey::F3),
            _ => None,
        },
    }
}

fn present(
    surface: &mut Surface<Arc<Window>, Arc<Window>>,
    size: PhysicalSize<u32>,
    gles_backend: &mut Option<GlesBackend>,
) {
    let width = size.width.max(1);
    let height = size.height.max(1);

    let (clear_color, commands, textures, generated_cache, gles_upload_cache) = {
        let mut state = lock_state();
        (
            state.clear_color,
            // `render_ops`/`render_widget_paint_ops` always append to
            // `state.commands` (each call queues that call's commands
            // *in addition to* whatever's already pending — see their own
            // `.extend()` calls), the same producer/consumer shape
            // `macos.rs`'s `pending_commands` and `android.rs`'s
            // `queued_commands` use. Those two platforms correctly drain
            // their equivalent queue on flush via `std::mem::take`; this
            // one used to `.clone()` instead, silently leaving every
            // frame's commands piled on top of the last forever. Confirmed
            // as the root cause of the present-latency growth documented
            // in docs/LINUX_X11_PRESENT_LATENCY.md: `gles_commands_len`
            // (this list, after `prepare_gles_frame`) grew from single
            // digits to 680+ over a ~9s idle run while the game's own
            // per-frame op count stayed flat at 45-62 the whole time.
            std::mem::take(&mut state.commands),
            state.textures.clone(),
            state.generated_texture_cache.clone(),
            state.gles_upload_cache.clone(),
        )
    };

    // A `RedrawRequested` can legitimately fire (compositor-driven expose/
    // damage, a resize, ...) before anything new has been queued since the
    // last present — `commands` is then genuinely empty, not "an
    // intentionally blank frame" (that case still has at least one
    // `FrameCommand::Clear`). Presenting anyway used to draw a default
    // black-clear frame here (see `present_scene`'s own "no Clear command
    // present" fallback), producing a real, user-visible flicker once the
    // `state.commands` drain fix above stopped masking it with stale
    // leftover content. Skipping the swap entirely when there's truly
    // nothing new leaves the already-displayed frame on screen untouched,
    // matching the guard `macos.rs`'s `flush_selected_backend`,
    // `android.rs`'s `flush_queued_frame`, and `ios.rs` already have.
    if commands.is_empty() {
        return;
    }

    if let Some(backend) = gles_backend.as_mut() {
        let prepare_started = Instant::now();
        let (gles_commands, gles_textures, next_generated_cache) =
            prepare_gles_frame(&commands, &textures, generated_cache);
        let prepare_ms = prepare_started.elapsed().as_secs_f64() * 1000.0;
        let generated_cache_len = next_generated_cache.len();
        let mut next_gles_upload_cache = gles_upload_cache;
        {
            let mut state = lock_state();
            state.generated_texture_cache = next_generated_cache;
        }
        backend.update_surface_size(width as i32, height as i32);
        let sync_started = Instant::now();
        backend.sync_image_resources(gles_uploads(&gles_textures, &mut next_gles_upload_cache));
        let sync_ms = sync_started.elapsed().as_secs_f64() * 1000.0;
        {
            let mut state = lock_state();
            state.gles_upload_cache = next_gles_upload_cache;
        }
        if backend.supports_commands(&gles_commands) {
            let render_started = Instant::now();
            let render_result =
                Renderer::new(RendererConfig::default()).render(backend, &gles_commands);
            let render_ms = render_started.elapsed().as_secs_f64() * 1000.0;
            trace_linux(format!(
                "present gles_split prepare_ms={prepare_ms:.3} sync_ms={sync_ms:.3} render_ms={render_ms:.3} gles_commands_len={} gles_textures_len={} generated_cache_len={generated_cache_len}",
                gles_commands.len(),
                gles_textures.len()
            ));
            match render_result {
                Ok(()) => {
                    let mut state = lock_state();
                    state.last_backend_used = DesktopRenderBackendKind::Gles;
                    update_backend_detail(
                        &mut state,
                        "Linux GLES backend rendered the queued frame",
                    );
                    return;
                }
                Err(err) => {
                    let mut state = lock_state();
                    update_backend_detail(
                        &mut state,
                        format!("Linux GLES render failed, falling back to software: {err}"),
                    );
                }
            }
        } else {
            let mut state = lock_state();
            let reason = describe_unsupported_gles_command(&gles_commands).unwrap_or("Unknown");
            update_backend_detail(
                &mut state,
                format!(
                    "Linux GLES backend rejected queued frame because it contains unsupported {reason} commands; falling back to software"
                ),
            );
        }
    }

    surface
        .resize(
            std::num::NonZeroU32::new(width).expect("nonzero width"),
            std::num::NonZeroU32::new(height).expect("nonzero height"),
        )
        .expect("failed to resize Linux surface");

    let mut buffer = surface
        .buffer_mut()
        .expect("failed to lock Linux surface buffer");
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    let mut canvas = RgbaCanvas::new(&mut rgba, width as usize, height as usize);
    canvas.clear(clear_color);
    for command in commands.iter() {
        canvas.draw_command(
            command,
            |key| textures.get(key).map(|image| RgbaImage::from(&**image)),
            draw_text_request,
        );
    }

    let (rgba_chunks, _remainder) = rgba.as_chunks::<4>();
    for (dst, chunk) in buffer.iter_mut().zip(rgba_chunks) {
        *dst = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
    }
    buffer.present().expect("failed to present Linux surface");
    let mut state = lock_state();
    state.last_backend_used = DesktopRenderBackendKind::Software;
    update_backend_detail(
        &mut state,
        "Linux software renderer rendered the queued frame",
    );
}

type TextureCache = HashMap<String, Arc<DecodedImage>>;

/// The bytes handed to GLES for each image, by the image's address, with the
/// image itself: as long as an entry is here its address cannot pass to
/// another image, which would then be taken for this one.
type GlesUploadCache = HashMap<usize, (Arc<DecodedImage>, Arc<[u8]>)>;

/// What GLES needs of `textures`. Leaves only those in `cache`.
fn gles_uploads(
    textures: &TextureCache,
    cache: &mut GlesUploadCache,
) -> Vec<(String, loadngo_gfx_gles::GlesImageResource)> {
    let mut active = HashSet::with_capacity(textures.len());
    let uploads = textures
        .iter()
        .map(|(key, image)| {
            let identity = Arc::as_ptr(image) as usize;
            active.insert(identity);
            let (_, rgba8) = cache
                .entry(identity)
                .or_insert_with(|| (Arc::clone(image), Arc::from(image.rgba8.as_slice())));
            (
                key.clone(),
                loadngo_gfx_gles::GlesImageResource {
                    width: image.width as i32,
                    height: image.height as i32,
                    rgba8: Arc::clone(rgba8),
                    identity,
                },
            )
        })
        .collect();
    cache.retain(|identity, _| active.contains(identity));
    uploads
}

fn prepare_gles_frame(
    commands: &[FrameCommand],
    textures: &TextureCache,
    generated_cache: TextureCache,
) -> (Vec<FrameCommand>, TextureCache, TextureCache) {
    let mut next_commands = Vec::with_capacity(commands.len());
    let mut next_textures = textures.clone();
    let mut next_generated_cache = TextureCache::new();

    for command in commands {
        match command {
            FrameCommand::Text(request) => {
                let image_key = generated_text_cache_key(request);
                let image = next_generated_cache
                    .get(&image_key)
                    .or_else(|| generated_cache.get(&image_key))
                    .cloned()
                    .or_else(|| rasterize_text_command(request).map(|(_, image)| Arc::new(image)));
                if let Some(image) = image {
                    let draw_rect =
                        rasterized_text_draw_rect(request, image.width as f32, image.height as f32);
                    let Some(clip_rect) = loadngo_renderer::text_texture_clip_rect(request) else {
                        continue;
                    };
                    let clip_rect = Some(clip_rect);
                    next_generated_cache.insert(image_key.clone(), image.clone());
                    next_textures.insert(image_key.clone(), image);
                    next_commands.push(FrameCommand::Image(ImageRequest {
                        rect: draw_rect,
                        clip_rect,
                        image_key,
                        alpha: 1.0,
                    }));
                } else {
                    next_commands.push(command.clone());
                }
            }
            FrameCommand::Line { .. } => next_commands.push(command.clone()),
            FrameCommand::Circle { .. } => next_commands.push(command.clone()),
            FrameCommand::Arc { .. } => next_commands.push(command.clone()),
            FrameCommand::Polyline { .. } => next_commands.push(command.clone()),
            // The GPU backend draws particles as batched geometry; see
            // `ParticleBatch` in `gfx-gles`/`gfx-dx12`.
            FrameCommand::ParticleBatch { .. } => next_commands.push(command.clone()),
            _ => next_commands.push(command.clone()),
        }
    }

    (next_commands, next_textures, next_generated_cache)
}

fn generated_text_cache_key(request: &TextRequest) -> String {
    let mut hasher = DefaultHasher::new();
    request.text.hash(&mut hasher);
    request.font_source.hash(&mut hasher);
    request.rect.width.to_bits().hash(&mut hasher);
    request.rect.height.to_bits().hash(&mut hasher);
    request.style.font_size.hash(&mut hasher);
    request.style.horizontal_align.hash(&mut hasher);
    request.style.vertical_align.hash(&mut hasher);
    request.style.layout_mode.hash(&mut hasher);
    request.style.overflow.hash(&mut hasher);
    request.style.color.r.hash(&mut hasher);
    request.style.color.g.hash(&mut hasher);
    request.style.color.b.hash(&mut hasher);
    request.style.color.a.hash(&mut hasher);
    format!("generated://text/{:016x}", hasher.finish())
}

fn rasterized_text_draw_rect(
    request: &TextRequest,
    texture_width: f32,
    texture_height: f32,
) -> UiRect {
    // Padding is symmetric around the text box, so it is recovered from the
    // texture size rather than assumed -- see `text_texture_layout`.
    loadngo_renderer::text_texture_draw_rect(request.rect, texture_width, texture_height)
}

fn rasterize_text_command(request: &TextRequest) -> Option<(UiRect, DecodedImage)> {
    let font = resolve_text_request_font(request);
    let measured = measure_text_impl(&request.text, &font, request.style.font_size, 1.0);
    let layout = software_text_line_layout(&font, request.style.font_size, 1.0);
    let line_box_height = ui_core::single_line_text_box_height(request.style.font_size);
    let line_step = ui_core::multiline_line_step(request.style.font_size);
    let line_count = match request.style.layout_mode {
        RenderTextLayoutMode::SingleLine => 1usize,
        RenderTextLayoutMode::MultiLine => request.text.lines().count().max(1),
    };
    let first_line_height = match request.style.vertical_metric_mode {
        RenderTextVerticalMetricMode::LogicalLineBox => line_box_height,
        RenderTextVerticalMetricMode::VisibleInk => layout.line_height.max(1.0),
    };
    let content_height = first_line_height + line_step * line_count.saturating_sub(1) as f32;
    let texture = loadngo_renderer::text_texture_layout(
        request.rect,
        content_height,
        measured.width,
        measured.height,
    );
    let tex_width = texture.texture_width.ceil() as usize;
    let tex_height = texture.texture_height.ceil() as usize;
    let mut rgba = vec![0u8; tex_width * tex_height * 4];
    let mut local_request = request.clone();
    local_request.rect = texture.local_rect;
    // Deliberately dropped: this buffer is a private texture with its own
    // (0, 0) origin, so `local_request.rect` is texture-local while the
    // caller's `clip_rect` is in screen space. Testing one against the
    // other silently eats whatever part of the text happens to fall
    // "outside" — for a text block at (40, 80) that was the first four
    // lines and the leftmost 38px, which is how this shipped looking like
    // a layout bug. The real clip is applied where the texture is placed
    // on screen, via `text_texture_clip_rect` in `prepare_gles_frame`.
    // `android.rs` already carries this same note at its own glyph loop.
    local_request.clip_rect = None;
    draw_text_request(
        &mut RgbaCanvas::new(&mut rgba, tex_width, tex_height),
        &local_request,
    );
    Some((
        texture.draw_rect,
        DecodedImage::new(tex_width as u32, tex_height as u32, rgba),
    ))
}

#[allow(dead_code)] // only caller (append_rasterized_polyline_images below) is itself not yet wired into the render dispatch - preserved, not removed, pending that wiring
fn rasterize_line_command(
    from: Point,
    to: Point,
    color: UiColor,
    thickness: i32,
    index: usize,
) -> Option<(String, UiRect, DecodedImage)> {
    let raster = rasterize_line(from, to, color, thickness)?;
    Some((
        format!("generated://line/{index}"),
        raster.rect,
        DecodedImage::new(raster.width as u32, raster.height as u32, raster.pixels),
    ))
}

#[allow(dead_code)] // implemented polyline-to-rasterized-image fallback, not yet called from the render dispatch
fn append_rasterized_polyline_images(
    commands: &mut Vec<FrameCommand>,
    textures: &mut HashMap<String, Arc<DecodedImage>>,
    points: &[Point],
    color: UiColor,
    thickness: i32,
    closed: bool,
    generated_index: &mut usize,
) {
    if points.len() < 2 {
        return;
    }
    for segment in points.windows(2) {
        if let Some((image_key, rect, image)) =
            rasterize_line_command(segment[0], segment[1], color, thickness, *generated_index)
        {
            *generated_index += 1;
            textures.insert(image_key.clone(), Arc::new(image));
            commands.push(FrameCommand::Image(ImageRequest {
                rect,
                clip_rect: None,
                image_key,
                alpha: 1.0,
            }));
        }
    }
    if closed {
        if let Some((image_key, rect, image)) = rasterize_line_command(
            *points.last().unwrap_or(&points[0]),
            points[0],
            color,
            thickness,
            *generated_index,
        ) {
            *generated_index += 1;
            textures.insert(image_key.clone(), Arc::new(image));
            commands.push(FrameCommand::Image(ImageRequest {
                rect,
                clip_rect: None,
                image_key,
                alpha: 1.0,
            }));
        }
    }
}

fn draw_text_request(canvas: &mut RgbaCanvas<'_>, request: &TextRequest) {
    let font = resolve_text_request_font(request);
    let clip_rect = request
        .clip_rect
        .and_then(|clip| intersect_rects(clip, request.rect))
        .or(Some(request.rect));
    let layout = software_text_line_layout(&font, request.style.font_size, 1.0);
    let measured_line_height = layout.line_height.max(1.0);
    let line_box_height = ui_core::single_line_text_box_height(request.style.font_size);
    let line_step = ui_core::multiline_line_step(request.style.font_size);
    let baseline_offset = match request.style.vertical_metric_mode {
        RenderTextVerticalMetricMode::LogicalLineBox => {
            layout.baseline_offset + (line_box_height - measured_line_height).max(0.0) * 0.5
        }
        RenderTextVerticalMetricMode::VisibleInk => layout.baseline_offset,
    };
    let normalized_text = match request.style.layout_mode {
        RenderTextLayoutMode::SingleLine => request.text.replace('\n', " "),
        RenderTextLayoutMode::MultiLine => request.text.clone(),
    };
    let lines: Vec<&str> = normalized_text.split('\n').collect();
    let first_line_height = match request.style.vertical_metric_mode {
        RenderTextVerticalMetricMode::LogicalLineBox => line_box_height,
        RenderTextVerticalMetricMode::VisibleInk => measured_line_height,
    };
    let total_height = first_line_height + line_step * lines.len().saturating_sub(1) as f32;
    let mut origin_y = request.rect.y;
    origin_y += match request.style.vertical_align {
        RenderTextVerticalAlign::Top => 0.0,
        RenderTextVerticalAlign::Middle => (request.rect.height - total_height).max(0.0) * 0.5,
        RenderTextVerticalAlign::Bottom => (request.rect.height - total_height).max(0.0),
    };

    for (line_index, line) in lines.iter().enumerate() {
        let rendered = apply_overflow(
            line,
            &font,
            request.style.font_size,
            request.rect.width,
            request.style.overflow.clone(),
        );
        let metrics = measure_text_impl(&rendered, &font, request.style.font_size, 1.0);
        let start_x = match request.style.horizontal_align {
            RenderTextHorizontalAlign::Left => request.rect.x.round() as i32,
            RenderTextHorizontalAlign::Center => (request.rect.x
                + (request.rect.width - metrics.width).max(0.0) * 0.5)
                .round() as i32,
            RenderTextHorizontalAlign::Right => {
                (request.rect.x + (request.rect.width - metrics.width).max(0.0)).round() as i32
            }
        };
        let baseline_y = origin_y + line_index as f32 * line_step + baseline_offset;
        draw_text_line(
            canvas,
            &rendered,
            start_x,
            baseline_y,
            &font,
            request.style.font_size,
            request.style.color,
            clip_rect,
        );
    }
}

fn apply_font_source_to_commands(commands: &mut [FrameCommand], font_source: &str) {
    for command in commands {
        if let FrameCommand::Text(request) = command {
            request.font_source = Some(font_source.to_string());
        }
    }
}

fn resolve_text_request_font(request: &TextRequest) -> DesktopFont {
    let Some(font_source) = request.font_source.as_deref() else {
        return default_font().clone();
    };
    if default_font().source_path() == Some(font_source) {
        return default_font().clone();
    }
    let mut cache = font_cache().lock().expect("linux font cache poisoned");
    if let Some(font) = cache.get(font_source) {
        return font.clone();
    }
    let loaded = load_font_from_path(font_source).unwrap_or_else(|_| default_font().clone());
    cache.insert(font_source.to_string(), loaded.clone());
    loaded
}

fn apply_overflow(
    text: &str,
    font: &DesktopFont,
    font_size: u16,
    max_width: f32,
    overflow: RenderTextOverflow,
) -> String {
    // Policy lives in `crate::text_overflow` so every backend agrees on it;
    // this backend supplies only its own measurement. See that module for
    // why three private copies of this was a problem.
    crate::fit_text_to_width(text, max_width, &overflow, |candidate| {
        measure_text_impl(candidate, font, font_size, 1.0).width
    })
}

#[allow(clippy::too_many_arguments)] // private single-call-site text rasterization helper; params are the real independent inputs
fn draw_text_line(
    canvas: &mut RgbaCanvas<'_>,
    text: &str,
    x: i32,
    baseline_y: f32,
    font: &DesktopFont,
    font_size: u16,
    color: UiColor,
    clip_rect: Option<UiRect>,
) {
    let layout = software_text_line_layout(font, font_size, 1.0);
    let shaped = loadngo_text_shaping::layout_line(&font.font, text, layout.px);
    for placed in &shaped.glyphs {
        let (metrics, bitmap) = loadngo_text_shaping::rasterize(&font.font, placed, layout.px);
        let glyph_x = (x as f32 + placed.x).round() as i32 + metrics.xmin;
        let glyph_y =
            (baseline_y - placed.y - metrics.height as f32 - metrics.ymin as f32).round() as i32;
        for gy in 0..metrics.height {
            for gx in 0..metrics.width {
                let alpha = bitmap[gy * metrics.width + gx] as f32 / 255.0;
                let px = glyph_x + gx as i32;
                let py = glyph_y + gy as i32;
                let inside_clip = clip_rect.is_none_or(|clip| {
                    (px as f32) >= clip.x
                        && (px as f32) < clip.x + clip.width
                        && (py as f32) >= clip.y
                        && (py as f32) < clip.y + clip.height
                });
                if inside_clip {
                    canvas.blend_pixel(px, py, color, alpha);
                }
            }
        }
    }
}

/// This host has no system menu bar: returns `false`, and the app draws a
/// `ui_core::MenuBarModel` instead. See `ui_core::menu`.
pub fn set_menu_bar(_menu_bar: &ui_core::MenuBar) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use loadngo_renderer::{FrameCommand, TextDirection, TextRequest, TextScript};

    #[test]
    fn a_wake_gives_the_app_its_frame_after_what_came_with_it() {
        let state = Mutex::new(HostSharedState::default());
        let epoch = || state.lock().unwrap().frame_epoch;
        state.lock().unwrap().wake_requested = true;
        let before = epoch();
        dispatch_ready(&state, || {
            assert_eq!(epoch(), before, "the frame would miss the result");
            // Another worker finishes now: its result may miss this drain.
            state.lock().unwrap().wake_requested = true;
        });
        assert_eq!(epoch(), before + 1);
        dispatch_ready(&state, || {});
        assert_eq!(epoch(), before + 2, "the later request is not lost");
        dispatch_ready(&state, || {});
        assert_eq!(epoch(), before + 2, "one frame for each request");
    }

    #[test]
    fn a_press_after_the_wake_reaches_the_app_once() {
        let mut state = HostSharedState::default();
        // Something else wakes an idle app; the key comes before it reads.
        advance_frame_clock(&mut state, "test");
        state.pending_input.typed_text.push('t');
        state.pending_input.space_pressed = true;
        state.pending_input.space_down = true;
        state.pending_input.mouse_pressed = true;
        let input = read_frame(&mut state).input;
        assert_eq!(input.typed_text, "t");
        assert!(input.space_pressed && input.space_down && input.mouse_pressed);

        // Neither another read nor the next frame brings the edges again.
        let again = read_frame(&mut state).input;
        advance_frame_clock(&mut state, "test");
        let next = read_frame(&mut state).input;
        for input in [again, next] {
            assert!(input.typed_text.is_empty());
            assert!(!input.space_pressed && !input.mouse_pressed);
            assert!(input.space_down, "held is not an edge");
        }
    }

    #[test]
    fn a_replaced_image_is_never_taken_for_the_one_before() {
        let mut textures = TextureCache::new();
        let mut cache = GlesUploadCache::new();
        let mut before = None;
        for round in 0..64_u8 {
            // Each image takes the last one's place under the same key, in
            // storage the allocator likes to hand out again at once.
            let side = if round % 2 == 0 { 2 } else { 4 };
            textures.remove("tile");
            let image = DecodedImage::new(side, side, vec![round; (side * side * 4) as usize]);
            textures.insert("tile".to_string(), Arc::new(image));
            let uploads = gles_uploads(&textures, &mut cache);
            let (_, upload) = &uploads[0];
            assert_eq!(upload.rgba8.len(), (side * side * 4) as usize);
            assert!(upload.rgba8.iter().all(|byte| *byte == round), "{round}");
            assert_ne!(Some(upload.identity), before, "the change goes unseen");
            before = Some(upload.identity);
            assert_eq!(cache.len(), 1);
        }
    }

    fn sample_text_request() -> TextRequest {
        TextRequest {
            rect: UiRect {
                x: 0.0,
                y: 0.0,
                width: 120.0,
                height: 32.0,
            },
            clip_rect: None,
            text: "Custom font".to_string(),
            style: RenderTextStyle {
                color: UiColor::rgba(255, 255, 255, 255),
                font_size: 18,
                horizontal_align: RenderTextHorizontalAlign::Left,
                vertical_align: RenderTextVerticalAlign::Top,
                layout_mode: RenderTextLayoutMode::SingleLine,
                overflow: RenderTextOverflow::Clip,
                ..Default::default()
            },
            font_source: None,
            direction: TextDirection::Auto,
            script: TextScript::Auto,
            language: None,
        }
    }

    #[test]
    fn generated_text_cache_key_changes_with_font_source() {
        let mut request = sample_text_request();
        let without_font = generated_text_cache_key(&request);
        request.font_source = Some("/tmp/custom-font-a.ttf".to_string());
        let with_font_a = generated_text_cache_key(&request);
        request.font_source = Some("/tmp/custom-font-b.ttf".to_string());
        let with_font_b = generated_text_cache_key(&request);

        assert_ne!(without_font, with_font_a);
        assert_ne!(with_font_a, with_font_b);
    }

    #[test]
    fn render_ops_applies_font_source_to_text_commands() {
        let mut commands = vec![
            FrameCommand::Text(sample_text_request()),
            FrameCommand::Clear {
                color: UiColor::rgba(0, 0, 0, 255),
            },
        ];

        apply_font_source_to_commands(&mut commands, "/tmp/custom-font.ttf");

        match &commands[0] {
            FrameCommand::Text(request) => {
                assert_eq!(request.font_source.as_deref(), Some("/tmp/custom-font.ttf"));
            }
            _ => panic!("first command should remain text"),
        }
        assert!(matches!(commands[1], FrameCommand::Clear { .. }));
    }

    #[test]
    fn draw_text_request_respects_clip_rect_in_software_path() {
        let mut request = sample_text_request();
        request.rect = UiRect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 40.0,
        };
        request.clip_rect = Some(UiRect {
            x: 60.0,
            y: 0.0,
            width: 140.0,
            height: 40.0,
        });
        request.text = "Custom font clipping".to_string();

        let width = 240usize;
        let height = 48usize;
        let mut rgba = vec![0u8; width * height * 4];
        draw_text_request(&mut RgbaCanvas::new(&mut rgba, width, height), &request);

        let left_alpha: usize = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(idx, _)| idx % width < 60)
            .map(|(_, px)| px[3] as usize)
            .sum();
        let clipped_alpha: usize = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(idx, _)| idx % width >= 60 && idx % width < 200)
            .map(|(_, px)| px[3] as usize)
            .sum();

        assert_eq!(left_alpha, 0);
        assert!(clipped_alpha > 0);
    }

    #[test]
    fn a_multi_line_block_away_from_the_origin_keeps_its_first_lines() {
        // The shipped bug: a text block's screen-space clip was handed to
        // the rasterizer along with a texture-local rect, so the further
        // down and right the block sat, the more of its top-left the
        // rasterizer silently ate. A panel at (40, 80) lost its first four
        // lines and its leftmost 38px, which reads as a layout bug and had
        // been wrong in `text_input_harness` for as long as it existed.
        let mut request = sample_text_request();
        request.rect = UiRect {
            x: 40.0,
            y: 80.0,
            width: 288.0,
            height: 320.0,
        };
        // What `TextBlockModel::paint` sends: clip == the content rect.
        request.clip_rect = Some(request.rect);
        request.style.layout_mode = RenderTextLayoutMode::MultiLine;
        request.text = (0..12)
            .map(|index| format!("line {index} MMMM"))
            .collect::<Vec<_>>()
            .join("\n");

        let (_, image) = rasterize_text_command(&request).expect("text should rasterize");
        let texture_width = image.width as usize;
        let line_step = ui_core::multiline_line_step(request.style.font_size);
        let local_top = (image.height as f32 - request.rect.height) * 0.5;

        // Ink must exist in every line's band, the first one included.
        for line_index in 0..12 {
            let band_top = (local_top + line_step * line_index as f32).floor() as usize;
            let band_bottom = (local_top + line_step * (line_index as f32 + 1.0)).ceil() as usize;
            let alpha: usize = image
                .rgba8
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    let row = index / texture_width;
                    row >= band_top && row < band_bottom.min(image.height as usize)
                })
                .map(|(_, pixel)| pixel[3] as usize)
                .sum();
            assert!(alpha > 0, "line {line_index} was rasterized blank");
        }

        // And the left edge of the text box must not be shaved off: the
        // first glyph column sits within a few pixels of the box's left.
        let local_left = (texture_width as f32 - request.rect.width) * 0.5;
        let left_edge_alpha: usize = image
            .rgba8
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                let column = index % texture_width;
                column >= local_left as usize && column < local_left as usize + 40
            })
            .map(|(_, pixel)| pixel[3] as usize)
            .sum();
        assert!(
            left_edge_alpha > 0,
            "the left edge of the block was clipped"
        );
    }
    fn ink_pixels(request: &TextRequest) -> usize {
        let (_, image) = rasterize_text_command(request).expect("text should rasterize");
        image
            .rgba8
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 64)
            .count()
    }

    #[test]
    fn latin_measuring_is_what_it_was_before_shaping() {
        let font = default_font();
        let text = "Living Room 4";
        let px = software_text_line_layout(font, 18, 1.0).px;
        let by_hand: f32 = text
            .chars()
            .map(|ch| {
                let metrics = font.font.metrics(ch, px);
                metrics.advance_width.max(metrics.width as f32)
            })
            .sum();
        assert_eq!(measure_text_impl(text, font, 18, 1.0).width, by_hand);
        // Two lines: the wider one sets the width, the count sets the height.
        let two = measure_text_impl("Living Room 4\nab", font, 18, 1.0);
        assert_eq!(two.width, by_hand);
        assert_eq!(
            two.height,
            measure_text_impl(text, font, 18, 1.0).height * 2.0
        );
    }

    #[test]
    fn thai_sinhala_and_chinese_measure_and_draw_with_the_bundled_faces() {
        let font = default_font();
        for text in ["ห้องนั่งเล่น", "ශ්\u{200D}රී ලංකා", "你好，世界"]
        {
            let width = measure_text_impl(text, font, 18, 1.0).width;
            assert!(width > 18.0, "{text:?} measured {width}");
            let mut request = sample_text_request();
            request.text = text.to_string();
            request.rect.width = 400.0;
            assert!(ink_pixels(&request) > 80, "{text:?} drew almost nothing");
        }
    }

    #[test]
    fn thai_marks_are_placed_by_the_shaper_not_given_their_own_advance() {
        // "ที่" is one consonant with a vowel and a tone mark stacked above
        // it. Drawn character by character it would be three advances wide.
        let font = default_font();
        let one = measure_text_impl("ท", font, 24, 1.0).width;
        let stacked = measure_text_impl("ที่", font, 24, 1.0).width;
        assert!(
            (stacked - one).abs() < one * 0.2,
            "stacked marks widened the cluster: {one} vs {stacked}"
        );
    }
}
