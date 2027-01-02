use std::{
    cell::RefCell,
    env,
    ffi::{CStr, CString},
    future::Future,
    path::Path,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use loadngo_gfx_metal::{
    measure_font_line_metrics as metal_measure_font_line_metrics,
    measure_text_metrics as metal_measure_text_metrics, register_image_resource, FontLineMetrics,
    MetalBackend,
};
use loadngo_host_core::{
    AssetIoBackend, DecodedImage, DesktopGraphicsBackend, DesktopPlatformBackend, FrameDemand,
    FrameTiming, GamepadButton, GamepadSnapshot, GamepadStick, GamepadTrigger, HostFrame, HostKey,
    HostKeyEvent, InputSnapshot, PointF, RenderOp, RenderTextStyle, SurfaceInfo, TextMetrics,
    WindowDescriptor, WindowIconSet,
};
use loadngo_proactor::{CompletionKind, KqueuePort};
use loadngo_renderer::{FrameCommand, Renderer, RendererConfig};
use objc2::{
    class, define_class,
    encode::{Encode, Encoding},
    msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject},
    sel, MainThreadMarker, MainThreadOnly,
};
use objc2_game_controller::{GCController, GCExtendedGamepad};
use std::path::PathBuf;
use ui_core::{
    geometry::{Color as UiColor, Rect as UiRect},
    paint::PaintOp,
};

use crate::proactor_driver::HostProactor;

#[derive(Clone)]
pub struct DesktopFont {
    source_path: Option<String>,
}

impl DesktopFont {
    fn new(source_path: Option<String>) -> Self {
        Self { source_path }
    }

    pub fn source_path(&self) -> Option<&str> {
        self.source_path.as_deref()
    }
}

#[derive(Clone)]
pub struct DesktopTexture {
    image_key: String,
    width: f32,
    height: f32,
}

impl DesktopTexture {
    fn new(image_key: String, width: f32, height: f32) -> Self {
        Self {
            image_key,
            width,
            height,
        }
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn height(&self) -> f32 {
        self.height
    }

    pub fn image_key(&self) -> &str {
        &self.image_key
    }
}

pub struct LoadngoPlatformHost;
pub struct LoadngoAssetIo;
pub struct LoadngoGraphicsHost;
pub struct LoadngoDesktopHost;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopRenderBackendKind {
    Macroquad,
    Metal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopRenderBackendStatus {
    pub requested: DesktopRenderBackendKind,
    pub last_used: DesktopRenderBackendKind,
    pub metal_initialized: bool,
    pub metal_surface_bound: bool,
    pub detail: String,
}

struct DesktopBackendRuntime {
    requested: DesktopRenderBackendKind,
    last_used: DesktopRenderBackendKind,
    metal: Option<MetalBackend>,
    pending_commands: Vec<FrameCommand>,
    pending_font_source: Option<String>,
    last_submitted_commands: Option<Vec<FrameCommand>>,
    last_submitted_font_source: Option<String>,
    /// Revision of each image key the last presented frame drew. An identical
    /// command list can still need a new frame, because a live image keeps one
    /// stable key (`camera/live`) and swaps the pixels behind it.
    last_submitted_image_revisions: Vec<(String, u64)>,
    detail: String,
}

impl DesktopBackendRuntime {
    fn new() -> Self {
        Self {
            requested: requested_render_backend(),
            last_used: DesktopRenderBackendKind::Metal,
            metal: None,
            pending_commands: Vec::new(),
            pending_font_source: None,
            last_submitted_commands: None,
            last_submitted_font_source: None,
            last_submitted_image_revisions: Vec::new(),
            detail: "loadngo Metal backend waiting for the first frame".to_string(),
        }
    }

    fn ensure_metal_ready(&mut self) -> Result<&mut MetalBackend, String> {
        if self.metal.is_none() {
            let mut backend =
                MetalBackend::try_bind_system_default().map_err(|err| err.to_string())?;
            backend
                .try_bind_host_surface()
                .map_err(|err| err.to_string())?;
            self.detail = "loadngo Metal backend initialized and surface-bound".to_string();
            self.metal = Some(backend);
        }
        self.metal
            .as_mut()
            .ok_or_else(|| "Metal backend is unavailable".to_string())
    }

    fn status(&self) -> DesktopRenderBackendStatus {
        DesktopRenderBackendStatus {
            requested: self.requested,
            last_used: self.last_used,
            metal_initialized: self.metal.is_some(),
            metal_surface_bound: self
                .metal
                .as_ref()
                .map(|backend| backend.has_bound_surface())
                .unwrap_or(false),
            detail: self.detail.clone(),
        }
    }
}

#[derive(Clone)]
struct InputState {
    snapshot: InputSnapshot,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            snapshot: InputSnapshot {
                mouse_x: 0.0,
                mouse_y: 0.0,
                mouse_wheel_x: 0.0,
                mouse_wheel_y: 0.0,
                mouse_wheel_precise: false,
                mouse_pressed: false,
                mouse_down: false,
                mouse_released: false,
                mouse_button: ui_core::PointerButton::Primary,
                touches: [None; 8],
                escape_pressed: false,
                space_pressed: false,
                space_down: false,
                f3_pressed: false,
                r_pressed: false,
                up_pressed: false,
                down_pressed: false,
                modifiers: ui_core::Modifiers::default(),
                key_events: Vec::new(),
                keys_down: Vec::new(),
                typed_text: String::new(),
                gamepads: Vec::new(),
                menu_commands: Vec::new(),
                control_text: String::new(),
                dropped_files: Vec::new(),
                file_drag_over: false,
            },
        }
    }
}

impl InputState {
    fn clear_keyboard_state(&mut self) {
        self.snapshot.clear_keyboard_state();
    }

    fn clear_transients(&mut self) {
        self.snapshot.mouse_wheel_x = 0.0;
        self.snapshot.mouse_wheel_y = 0.0;
        self.snapshot.mouse_wheel_precise = false;
        self.snapshot.mouse_pressed = false;
        self.snapshot.mouse_released = false;
        self.snapshot.escape_pressed = false;
        self.snapshot.space_pressed = false;
        self.snapshot.f3_pressed = false;
        self.snapshot.r_pressed = false;
        self.snapshot.up_pressed = false;
        self.snapshot.down_pressed = false;
        self.snapshot.key_events.clear();
        self.snapshot.typed_text.clear();
        self.snapshot.menu_commands.clear();
        self.snapshot.control_text.clear();
        self.snapshot.dropped_files.clear();
        self.snapshot.touches = [None; 8];
    }

    fn apply_key_down(&mut self, key_code: u16, modifiers: ui_core::Modifiers, typed_text: &str) {
        self.snapshot.modifiers = modifiers;
        let host_key = host_key_from_key_code(key_code);
        if let Some(host_key) = host_key {
            if !self.snapshot.keys_down.contains(&host_key) {
                self.snapshot.keys_down.push(host_key);
            }
            self.snapshot.key_events.push(HostKeyEvent {
                key: host_key,
                modifiers,
            });
            match host_key {
                HostKey::Escape => self.snapshot.escape_pressed = true,
                HostKey::Space => {
                    if !self.snapshot.space_down {
                        self.snapshot.space_pressed = true;
                    }
                    self.snapshot.space_down = true;
                }
                HostKey::F3 => self.snapshot.f3_pressed = true,
                HostKey::R => self.snapshot.r_pressed = true,
                HostKey::Up => self.snapshot.up_pressed = true,
                HostKey::Down => self.snapshot.down_pressed = true,
                _ => {}
            }
        }
        if !typed_text.is_empty() && !modifiers.ctrl && !modifiers.meta {
            self.snapshot.typed_text.push_str(typed_text);
        }
    }

    fn apply_key_up(&mut self, key_code: u16, modifiers: ui_core::Modifiers) {
        self.snapshot.modifiers = modifiers;
        if let Some(host_key) = host_key_from_key_code(key_code) {
            self.snapshot.keys_down.retain(|key| *key != host_key);
        }
        if key_code == KEYCODE_SPACE {
            self.snapshot.space_down = false;
        }
    }
}

/// Polls the `GameController` framework's `GCController.controllers()` list
/// every frame and normalizes it into `loadngo-host-core`'s `GamepadSnapshot`
/// shape — the first real backend for `loadngo/docs/GAMEPAD_INPUT.md`'s
/// design. Poll-based rather than delegate/notification-based: it fits the
/// existing `capture_frame()`-per-frame model directly, with no separate
/// callback plumbing to keep in sync with the render loop.
struct GamepadTracker {
    tracked: Vec<TrackedGamepad>,
    next_id: u32,
}

struct TrackedGamepad {
    /// Pointer identity of the underlying `GCController` object. Apple's
    /// framework hands back the same object instance for the same physical
    /// device across calls to `controllers()`, so this is stable for the
    /// life of one connection without needing a device-unique identifier
    /// this binding doesn't expose.
    key: usize,
    id: u32,
    last_buttons_down: Vec<GamepadButton>,
}

impl GamepadTracker {
    fn new() -> Self {
        Self {
            tracked: Vec::new(),
            next_id: 0,
        }
    }

    fn poll(&mut self) -> Vec<GamepadSnapshot> {
        let controllers = unsafe { GCController::controllers() };
        let mut seen_keys = Vec::new();
        let mut snapshots = Vec::new();

        for controller in controllers.to_vec() {
            let Some(extended) = (unsafe { controller.extendedGamepad() }) else {
                continue;
            };
            let key = &*controller as *const _ as usize;
            seen_keys.push(key);

            let id = match self.tracked.iter().find(|tracked| tracked.key == key) {
                Some(tracked) => tracked.id,
                None => {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.tracked.push(TrackedGamepad {
                        key,
                        id,
                        last_buttons_down: Vec::new(),
                    });
                    id
                }
            };

            let (buttons_down, left_stick, right_stick, left_trigger, right_trigger) =
                read_extended_gamepad(&extended);
            let previous_down = self
                .tracked
                .iter()
                .find(|tracked| tracked.key == key)
                .map(|tracked| tracked.last_buttons_down.clone())
                .unwrap_or_default();
            let buttons_pressed = buttons_down
                .iter()
                .copied()
                .filter(|button| !previous_down.contains(button))
                .collect();
            if let Some(tracked) = self.tracked.iter_mut().find(|tracked| tracked.key == key) {
                tracked.last_buttons_down = buttons_down.clone();
            }

            snapshots.push(GamepadSnapshot {
                id,
                connected: true,
                left_stick,
                right_stick,
                left_trigger,
                right_trigger,
                buttons_down,
                buttons_pressed,
            });
        }

        // A pad that disappeared from `controllers()` since the last poll
        // gets exactly one neutral, `connected: false` snapshot so a button
        // held (or a stick deflected) at the moment it went offline never
        // reads as stuck on the frame after — per GAMEPAD_INPUT.md's
        // decided stale-state-on-disconnect requirement.
        let disconnected_ids: Vec<u32> = self
            .tracked
            .iter()
            .filter(|tracked| !seen_keys.contains(&tracked.key))
            .map(|tracked| tracked.id)
            .collect();
        self.tracked
            .retain(|tracked| seen_keys.contains(&tracked.key));
        snapshots.extend(disconnected_ids.into_iter().map(GamepadSnapshot::cleared));

        snapshots
    }
}

/// Reads one `GCExtendedGamepad`'s current state. Face buttons are read
/// through the same positional accessors (`buttonA`/`buttonB`/`buttonX`/
/// `buttonY`) regardless of what a DualShock/DualSense/Xbox pad prints on
/// them — `GCExtendedGamepad` already normalizes brand layouts to this one
/// positional shape, which is exactly the `GamepadButton::South/East/West/
/// North` naming `GAMEPAD_INPUT.md` calls for.
fn read_extended_gamepad(
    gamepad: &GCExtendedGamepad,
) -> (
    Vec<GamepadButton>,
    GamepadStick,
    GamepadStick,
    GamepadTrigger,
    GamepadTrigger,
) {
    unsafe {
        let mut buttons = Vec::new();
        let mut push_if_pressed = |pressed: bool, button: GamepadButton| {
            if pressed {
                buttons.push(button);
            }
        };

        push_if_pressed(gamepad.buttonA().isPressed(), GamepadButton::South);
        push_if_pressed(gamepad.buttonB().isPressed(), GamepadButton::East);
        push_if_pressed(gamepad.buttonX().isPressed(), GamepadButton::West);
        push_if_pressed(gamepad.buttonY().isPressed(), GamepadButton::North);
        push_if_pressed(
            gamepad.leftShoulder().isPressed(),
            GamepadButton::LeftShoulder,
        );
        push_if_pressed(
            gamepad.rightShoulder().isPressed(),
            GamepadButton::RightShoulder,
        );
        if let Some(button) = gamepad.leftThumbstickButton() {
            push_if_pressed(button.isPressed(), GamepadButton::LeftStick);
        }
        if let Some(button) = gamepad.rightThumbstickButton() {
            push_if_pressed(button.isPressed(), GamepadButton::RightStick);
        }
        let dpad = gamepad.dpad();
        push_if_pressed(dpad.up().isPressed(), GamepadButton::DPadUp);
        push_if_pressed(dpad.down().isPressed(), GamepadButton::DPadDown);
        push_if_pressed(dpad.left().isPressed(), GamepadButton::DPadLeft);
        push_if_pressed(dpad.right().isPressed(), GamepadButton::DPadRight);
        push_if_pressed(gamepad.buttonMenu().isPressed(), GamepadButton::Start);
        if let Some(button) = gamepad.buttonOptions() {
            push_if_pressed(button.isPressed(), GamepadButton::Select);
        }
        if let Some(button) = gamepad.buttonHome() {
            push_if_pressed(button.isPressed(), GamepadButton::Guide);
        }

        // GameController's `yAxis` reports the joystick's native convention
        // (pushing up is +1), but every other y coordinate `loadngo` hands
        // a game is y-down (see `event_point_in_view`'s
        // `bounds.size.height - point_in_view.y` flip for mouse input on
        // this same platform). Negate here so `GamepadStick::raw` matches
        // that one convention too, instead of leaking AppKit's mouse-only
        // flip while gamepad stays un-normalized.
        let left_thumbstick = gamepad.leftThumbstick();
        let right_thumbstick = gamepad.rightThumbstick();
        let left_stick = GamepadStick {
            raw: PointF {
                x: left_thumbstick.xAxis().value(),
                y: -left_thumbstick.yAxis().value(),
            },
        };
        let right_stick = GamepadStick {
            raw: PointF {
                x: right_thumbstick.xAxis().value(),
                y: -right_thumbstick.yAxis().value(),
            },
        };
        let left_trigger = GamepadTrigger {
            raw: gamepad.leftTrigger().value(),
        };
        let right_trigger = GamepadTrigger {
            raw: gamepad.rightTrigger().value(),
        };

        (
            buttons,
            left_stick,
            right_stick,
            left_trigger,
            right_trigger,
        )
    }
}

struct AppState {
    window: Retained<AnyObject>,
    view: Retained<AnyObject>,
    input: InputState,
    gamepads: GamepadTracker,
    timing: FrameTiming,
    surface: SurfaceInfo,
    last_tick: Instant,
    frame_epoch: u64,
    event_epoch: u64,
    next_frame_wakers: Vec<Waker>,
    entry_future: Option<Pin<Box<dyn Future<Output = ()>>>>,
    should_close: bool,
    /// Whether the app is active and the window key, as of the last event
    /// pump.
    focused: bool,
    /// Whether the last pointer position reported to the app was inside the
    /// view. A key window gets mouse-moved events from anywhere on screen;
    /// the first one outside is reported, so hover clears, and the rest are
    /// not, so an idle app does not run a frame for each.
    pointer_inside: bool,
}

thread_local! {
    static DESKTOP_BACKEND_RUNTIME: RefCell<Option<DesktopBackendRuntime>> = const { RefCell::new(None) };
    static APP_STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
    static MAC_PROACTOR: RefCell<Option<HostProactor<KqueuePort>>> = const { RefCell::new(None) };
    static TEXTURE_COUNTER: RefCell<u64> = const { RefCell::new(0) };
    static CURSOR_PREFERS_TEXT: RefCell<bool> = const { RefCell::new(false) };
    static CURSOR_RESIZE: RefCell<Option<bool>> = const { RefCell::new(None) };
    /// AppKit's token for [`keep_display_on`], held while it is on.
    static DISPLAY_ACTIVITY: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
}

const NS_WINDOW_STYLE_MASK_TITLED: u64 = 1 << 0;
const NS_WINDOW_STYLE_MASK_CLOSABLE: u64 = 1 << 1;
const NS_WINDOW_STYLE_MASK_MINIATURIZABLE: u64 = 1 << 2;
const NS_WINDOW_STYLE_MASK_RESIZABLE: u64 = 1 << 3;
const NS_WINDOW_STYLE_MASK_FULL_SCREEN: u64 = 1 << 14;
const NS_ACTIVITY_IDLE_DISPLAY_SLEEP_DISABLED: u64 = 1 << 40;
const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY: usize = 1 << 7;
const NS_BACKING_STORE_BUFFERED: u64 = 2;
const NSEVENT_MASK_ANY: usize = usize::MAX;
const NSEVENT_TYPE_LEFT_MOUSE_DOWN: u64 = 1;
const NSEVENT_TYPE_LEFT_MOUSE_UP: u64 = 2;
const NSEVENT_TYPE_RIGHT_MOUSE_DOWN: u64 = 3;
const NSEVENT_TYPE_RIGHT_MOUSE_UP: u64 = 4;
const NSEVENT_TYPE_MOUSE_MOVED: u64 = 5;
const NSEVENT_TYPE_LEFT_MOUSE_DRAGGED: u64 = 6;
const NSEVENT_TYPE_RIGHT_MOUSE_DRAGGED: u64 = 7;
const NSEVENT_TYPE_KEY_DOWN: u64 = 10;
const NSEVENT_TYPE_KEY_UP: u64 = 11;
const NSEVENT_TYPE_SCROLL_WHEEL: u64 = 22;
const NSEVENT_TYPE_OTHER_MOUSE_DOWN: u64 = 25;
const NSEVENT_TYPE_OTHER_MOUSE_UP: u64 = 26;
const NSEVENT_TYPE_OTHER_MOUSE_DRAGGED: u64 = 27;
const WINDOW_RESIZE_CURSOR_MARGIN: f64 = 6.0;
const KEYCODE_ESCAPE: u16 = 53;
const KEYCODE_SPACE: u16 = 49;
const KEYCODE_R: u16 = 15;
const KEYCODE_A: u16 = 0;
const KEYCODE_D: u16 = 2;
const KEYCODE_C: u16 = 8;
const KEYCODE_F: u16 = 3;
const KEYCODE_S: u16 = 1;
const KEYCODE_T: u16 = 17;
const KEYCODE_W: u16 = 13;
const KEYCODE_X: u16 = 7;
const KEYCODE_O: u16 = 31;
const KEYCODE_Q: u16 = 12;
const KEYCODE_N: u16 = 45;
const KEYCODE_L: u16 = 37;
const KEYCODE_V: u16 = 9;
const KEYCODE_Y: u16 = 16;
const KEYCODE_Z: u16 = 6;
const KEYCODE_F3: u16 = 99;
const KEYCODE_TAB: u16 = 48;
const KEYCODE_ENTER: u16 = 36;
const KEYCODE_BACKSPACE: u16 = 51;
const KEYCODE_DELETE: u16 = 117;
const KEYCODE_LEFT: u16 = 123;
const KEYCODE_RIGHT: u16 = 124;
const KEYCODE_UP: u16 = 126;
const KEYCODE_DOWN: u16 = 125;
const KEYCODE_HOME: u16 = 115;
const KEYCODE_END: u16 = 119;
const KEYCODE_PAGE_UP: u16 = 116;
const KEYCODE_PAGE_DOWN: u16 = 121;
const NSEVENT_MODIFIER_FLAG_SHIFT: u64 = 1 << 17;
const NSEVENT_MODIFIER_FLAG_CONTROL: u64 = 1 << 18;
const NSEVENT_MODIFIER_FLAG_OPTION: u64 = 1 << 19;
const NSEVENT_MODIFIER_FLAG_COMMAND: u64 = 1 << 20;
fn new_mac_proactor() -> HostProactor<KqueuePort> {
    HostProactor::new(KqueuePort::new().expect("failed to create macOS kqueue port"))
}

impl DesktopPlatformBackend for LoadngoPlatformHost {
    fn launch<F>(window: WindowDescriptor, icon: Option<WindowIconSet>, entry: F)
    where
        F: Future<Output = ()> + 'static,
    {
        launch(window, icon, entry);
    }

    fn capture_frame() -> HostFrame {
        capture_frame()
    }

    fn next_frame(demand: FrameDemand) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(NextFrameFuture::new(demand))
    }

    fn simulate_mouse_with_touch(enabled: bool) {
        simulate_mouse_with_touch(enabled);
    }
}

impl AssetIoBackend for LoadngoAssetIo {
    fn load_bytes(path: &str) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>>>> {
        let path = path.to_string();
        Box::pin(async move {
            std::fs::read(&path).map_err(|err| format!("failed to read {path}: {err}"))
        })
    }

    fn load_text(path: &str) -> Pin<Box<dyn Future<Output = Result<String, String>>>> {
        let path = path.to_string();
        Box::pin(async move {
            std::fs::read_to_string(&path)
                .map_err(|err| format!("failed to read text {path}: {err}"))
        })
    }
}

impl DesktopGraphicsBackend for LoadngoGraphicsHost {
    type FontHandle = DesktopFont;
    type TextureHandle = DesktopTexture;

    fn load_font(path: &str) -> Pin<Box<dyn Future<Output = Result<Self::FontHandle, String>>>> {
        let path = path.to_string();
        Box::pin(async move {
            std::fs::metadata(&path).map_err(|err| format!("failed to stat font {path}: {err}"))?;
            Ok(DesktopFont::new(Some(path)))
        })
    }

    fn measure_text(
        text: &str,
        font: Option<&Self::FontHandle>,
        font_size: u16,
        font_scale: f32,
    ) -> TextMetrics {
        measure_text_metrics(text, font, font_size, font_scale)
    }

    fn render_ops(ops: &[RenderOp], font: Option<&Self::FontHandle>) {
        render_ops(ops, font);
    }

    fn upload_texture(image: &DecodedImage) -> Result<Self::TextureHandle, String> {
        upload_texture(image)
    }

    fn blit_texture(texture: &Self::TextureHandle, rect: UiRect, alpha: f32) {
        blit_texture(texture, rect, alpha);
    }
}

impl DesktopPlatformBackend for LoadngoDesktopHost {
    fn launch<F>(window: WindowDescriptor, icon: Option<WindowIconSet>, entry: F)
    where
        F: Future<Output = ()> + 'static,
    {
        LoadngoPlatformHost::launch(window, icon, entry);
    }

    fn capture_frame() -> HostFrame {
        LoadngoPlatformHost::capture_frame()
    }

    fn next_frame(demand: FrameDemand) -> Pin<Box<dyn Future<Output = ()>>> {
        LoadngoPlatformHost::next_frame(demand)
    }

    fn simulate_mouse_with_touch(enabled: bool) {
        LoadngoPlatformHost::simulate_mouse_with_touch(enabled);
    }
}

impl AssetIoBackend for LoadngoDesktopHost {
    fn load_bytes(path: &str) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>>>> {
        LoadngoAssetIo::load_bytes(path)
    }

    fn load_text(path: &str) -> Pin<Box<dyn Future<Output = Result<String, String>>>> {
        LoadngoAssetIo::load_text(path)
    }
}

impl DesktopGraphicsBackend for LoadngoDesktopHost {
    type FontHandle = DesktopFont;
    type TextureHandle = DesktopTexture;

    fn load_font(path: &str) -> Pin<Box<dyn Future<Output = Result<Self::FontHandle, String>>>> {
        LoadngoGraphicsHost::load_font(path)
    }

    fn measure_text(
        text: &str,
        font: Option<&Self::FontHandle>,
        font_size: u16,
        font_scale: f32,
    ) -> TextMetrics {
        LoadngoGraphicsHost::measure_text(text, font, font_size, font_scale)
    }

    fn render_ops(ops: &[RenderOp], font: Option<&Self::FontHandle>) {
        LoadngoGraphicsHost::render_ops(ops, font);
    }

    fn upload_texture(image: &DecodedImage) -> Result<Self::TextureHandle, String> {
        LoadngoGraphicsHost::upload_texture(image)
    }

    fn blit_texture(texture: &Self::TextureHandle, rect: UiRect, alpha: f32) {
        LoadngoGraphicsHost::blit_texture(texture, rect, alpha);
    }
}

fn requested_render_backend() -> DesktopRenderBackendKind {
    let _ = env::var("LOADNGO_DESKTOP_BACKEND");
    DesktopRenderBackendKind::Metal
}

fn with_desktop_backend_runtime<R>(f: impl FnOnce(&mut DesktopBackendRuntime) -> R) -> R {
    DESKTOP_BACKEND_RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let runtime = runtime.get_or_insert_with(DesktopBackendRuntime::new);
        f(runtime)
    })
}

pub fn desktop_render_backend_status() -> DesktopRenderBackendStatus {
    with_desktop_backend_runtime(|runtime| runtime.status())
}

fn with_mac_proactor<R>(f: impl FnOnce(&HostProactor<KqueuePort>) -> R) -> R {
    MAC_PROACTOR.with(|proactor| {
        let proactor = proactor.borrow();
        let proactor = proactor
            .as_ref()
            .expect("macOS proactor is not initialized for loadngo host-desktop");
        f(proactor)
    })
}

fn runtime_waker() -> Waker {
    with_mac_proactor(HostProactor::waker)
}

/// Subtype of the application-defined event that wakes the AppKit wait for
/// the persistent log's worker. It is not input, so it runs no idle frame.
const WAKE_SUBTYPE_LOG: i16 = 31201;
/// Subtype of the application-defined event posted once an offloaded job's
/// result is queued: it wakes the AppKit wait so the result is dispatched,
/// and counts as an event, so an idle frame runs and can take the result.
const WAKE_SUBTYPE_OFFLOAD: i16 = 31202;

/// A function, callable from any thread, that posts an application-defined
/// event with `subtype` to wake the AppKit wait. Must be called on the main
/// thread; NSApplication lives for the process, and Apple's
/// postEvent:atStart: explicitly supports posting from subthreads.
fn app_wake_poster(subtype: i16) -> impl Fn() + Send + Sync + Clone + 'static {
    let app: *mut AnyObject = unsafe { msg_send![class!(NSApplication), sharedApplication] };
    let app_address = app as usize;
    move || {
        objc2::rc::autoreleasepool(|_| unsafe {
            let event: *mut AnyObject = msg_send![class!(NSEvent),
                otherEventWithType: 15u64, location: CGPoint { x: 0.0, y: 0.0 },
                modifierFlags: 0usize, timestamp: 0.0f64, windowNumber: 0isize,
                context: std::ptr::null_mut::<AnyObject>(), subtype: subtype,
                data1: 0isize, data2: 0isize];
            let app = app_address as *mut AnyObject;
            let _: () = msg_send![app, postEvent: event, atStart: false];
        });
    }
}

pub(crate) fn create_persistent_log(
    config: loadngo_proactor::PersistentLogConfig,
) -> Result<loadngo_proactor::PersistentLog, String> {
    let wake = app_wake_poster(WAKE_SUBTYPE_LOG);
    with_mac_proactor(|proactor| {
        loadngo_proactor::PersistentLog::new_with_wake(proactor.handle.clone(), config, wake)
    })
    .map_err(|error| error.to_string())
}

pub fn launch(
    window: WindowDescriptor,
    icon: Option<WindowIconSet>,
    entry: impl Future<Output = ()> + 'static,
) {
    MAC_PROACTOR.with(|proactor| {
        *proactor.borrow_mut() = Some(new_mac_proactor());
    });
    crate::logging::initialize(&window);
    // Setup's autoreleased objects are drained here; what must live on is retained in
    // the app state.
    objc2::rc::autoreleasepool(|_| start(window, icon, entry));
    run_event_loop();
    crate::logging::shutdown();
    APP_STATE.with(|state| {
        state.borrow_mut().take();
    });
    MAC_PROACTOR.with(|proactor| {
        proactor.borrow_mut().take();
    });
}

/// The window, the app state, the Metal binding and the entry future's first poll.
fn start(
    window: WindowDescriptor,
    icon: Option<WindowIconSet>,
    entry: impl Future<Output = ()> + 'static,
) {
    let (window_obj, view_obj, surface) = create_window(&window, icon.as_ref());
    APP_STATE.with(|state| {
        *state.borrow_mut() = Some(AppState {
            window: window_obj,
            view: view_obj,
            input: InputState::default(),
            gamepads: GamepadTracker::new(),
            timing: FrameTiming {
                delta_seconds: 1.0 / 60.0,
            },
            surface,
            last_tick: Instant::now(),
            frame_epoch: 0,
            event_epoch: 0,
            next_frame_wakers: Vec::new(),
            entry_future: Some(Box::pin(entry)),
            should_close: false,
            focused: true,
            pointer_inside: true,
        });
    });
    APP_STATE.with(|state| {
        if let Some(state) = state.borrow().as_ref() {
            with_desktop_backend_runtime(|runtime| {
                if runtime.requested == DesktopRenderBackendKind::Metal && runtime.metal.is_none() {
                    if let Ok(mut backend) = MetalBackend::try_bind_system_default() {
                        let view_ptr = (&*state.view) as *const AnyObject as *mut AnyObject;
                        if backend.try_bind_host_view_surface(view_ptr).is_ok() {
                            runtime.detail =
                                "loadngo Metal backend initialized and surface-bound".to_string();
                            runtime.metal = Some(backend);
                        }
                    }
                }
            });
        }
    });
    if poll_entry_future() {
        APP_STATE.with(|state| {
            if let Some(state) = state.borrow_mut().as_mut() {
                state.should_close = true;
            }
        });
    }
}

/// Turns the window into a desktop widget: no title bar, just below ordinary windows, on
/// every Space, left out of the Dock and window cycling, and moved to the top-right corner
/// of its screen's visible area (below the menu bar). The macOS counterpart of the labwc
/// window rule `scripts/install-system-monitor.sh` installs on Linux. Call it from the
/// entry future, after `launch` has created the window; a no-op before that.
pub fn make_desktop_widget() {
    APP_STATE.with(|state| {
        let state = state.borrow();
        let Some(state) = state.as_ref() else {
            return;
        };
        // SAFETY: plain AppKit messages to the live application and window objects, on
        // the main thread that created them.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            // NSApplicationActivationPolicyAccessory: no Dock icon or menu bar.
            let _: bool = msg_send![app, setActivationPolicy: 1isize];
            let window = &*state.window;
            let _: () = msg_send![window, setStyleMask: 0usize]; // borderless
                                                                 // One below kCGNormalWindowLevel: under every ordinary window, above the desktop.
            let _: () = msg_send![window, setLevel: -1isize];
            // canJoinAllSpaces | stationary | ignoresCycle
            let behavior: usize = (1 << 0) | (1 << 4) | (1 << 6);
            let _: () = msg_send![window, setCollectionBehavior: behavior];
            let _: () = msg_send![window, setMovableByWindowBackground: true];
            let screen: *mut AnyObject = msg_send![window, screen];
            if !screen.is_null() {
                let visible: CGRect = msg_send![screen, visibleFrame];
                let frame: CGRect = msg_send![window, frame];
                let margin = 12.0;
                let origin = CGPoint {
                    x: visible.origin.x + visible.size.width - frame.size.width - margin,
                    y: visible.origin.y + visible.size.height - frame.size.height - margin,
                };
                let _: () = msg_send![window, setFrameOrigin: origin];
            }
            let _: () = msg_send![window, orderFront: std::ptr::null_mut::<AnyObject>()];
        }
    });
}

/// Nudges the host to produce a frame sooner than its next scheduled one.
///
/// A no-op on macOS: this backend's frame loop is driven by its own display
/// callback rather than by a wakeable event queue, so there is nothing to
/// signal. It exists so callers can wake the host unconditionally instead of
/// carrying a `cfg` -- the Linux backend genuinely needs it, since it parks
/// on a winit event loop. A caller that misses a wake here simply waits out
/// its existing `FrameDemand`.
pub fn wake_host() {}

pub fn capture_frame() -> HostFrame {
    APP_STATE.with(|state| {
        let mut state = state.borrow_mut();
        let state = state
            .as_mut()
            .expect("loadngo host-desktop app state is missing");
        state.input.snapshot.gamepads = state.gamepads.poll();
        let frame = HostFrame {
            timing: state.timing,
            surface: state.surface,
            input: state.input.snapshot.clone(),
            foreground: true,
            focused: state.focused,
            insets: loadngo_host_core::SafeAreaInsets::default(),
        };
        state.input.clear_transients();
        frame
    })
}

pub fn set_text_cursor_active(active: bool) {
    CURSOR_PREFERS_TEXT.with(|prefers_text| {
        *prefers_text.borrow_mut() = active;
    });
    APP_STATE.with(|state| {
        if let Some(state) = state.borrow().as_ref() {
            update_window_cursor(&state.window);
        }
    });
}

/// Puts the window in the system's full screen, a space of its own with no
/// title bar or menu bar, or takes it out. AppKit animates the change, so
/// [`is_fullscreen`] and the surface's size follow over the next frames.
pub fn set_fullscreen(on: bool) {
    if is_fullscreen() == on {
        return;
    }
    // Messaged outside the state's borrow: AppKit may lay the window out,
    // and call back into the host, before this returns.
    let window = APP_STATE.with(|state| {
        let state = state.borrow();
        state.as_ref().map(|state| state.window.clone())
    });
    if let Some(window) = window {
        // SAFETY: plain AppKit messages to the live window, on the main
        // thread that created it.
        unsafe {
            let behavior: usize = msg_send![&*window, collectionBehavior];
            let _: () = msg_send![
                &*window,
                setCollectionBehavior: behavior | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY
            ];
            let _: () = msg_send![&*window, toggleFullScreen: std::ptr::null_mut::<AnyObject>()];
        }
    }
}

/// Whether the window is in full screen now, however it got there.
pub fn is_fullscreen() -> bool {
    APP_STATE.with(|state| {
        state.borrow().as_ref().is_some_and(|state| {
            // SAFETY: a plain AppKit getter on the live window.
            let style: u64 = unsafe { msg_send![&*state.window, styleMask] };
            style & NS_WINDOW_STYLE_MASK_FULL_SCREEN != 0
        })
    })
}

/// Hides the pointer until it next moves.
pub fn hide_pointer_until_moved() {
    // SAFETY: a plain AppKit class message on the main thread.
    unsafe {
        let _: () = msg_send![class!(NSCursor), setHiddenUntilMouseMoves: true];
    }
}

/// Keeps the display from going dark or to a screen saver while nobody
/// touches anything, for something that is watched rather than used. Turn it
/// off again as soon as it stops; the end of the process does so too.
pub fn keep_display_on(on: bool) {
    DISPLAY_ACTIVITY.with(|held| {
        let mut held = held.borrow_mut();
        if held.is_some() == on {
            return;
        }
        // SAFETY: plain Foundation messages on the main thread; the token is
        // retained until it is handed back.
        unsafe {
            let process: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            if let Some(activity) = held.take() {
                let _: () = msg_send![process, endActivity: &*activity];
            } else {
                let reason = ns_string("Something is playing");
                let activity: *mut AnyObject = msg_send![
                    process,
                    beginActivityWithOptions: NS_ACTIVITY_IDLE_DISPLAY_SLEEP_DISABLED,
                    reason: &*reason
                ];
                *held = Retained::retain(activity);
            }
        }
    });
}

pub fn set_resize_cursor_active(cursor: Option<bool>) {
    CURSOR_RESIZE.with(|current| *current.borrow_mut() = cursor);
    APP_STATE.with(|state| {
        if let Some(state) = state.borrow().as_ref() {
            update_window_cursor(&state.window);
        }
    });
}

pub fn read_clipboard_text() -> Result<Option<String>, String> {
    let output = std::process::Command::new("pbpaste")
        .arg("-Prefer")
        .arg("txt")
        .output()
        .map_err(|err| format!("failed to run pbpaste: {err}"))?;
    if !output.status.success() {
        return Err(format!("pbpaste exited with status {}", output.status));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|err| format!("clipboard text is not valid utf-8: {err}"))?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    use std::io::Write;

    let mut child = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to run pbcopy: {err}"))?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|err| format!("failed to write clipboard text: {err}"))?;
    }
    let status = child
        .wait()
        .map_err(|err| format!("failed waiting for pbcopy: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("pbcopy exited with status {status}"))
    }
}

/// A writable, per-app directory for small local persistence (achievement
/// records, local profile state, ...) — created if it doesn't exist yet.
/// `app_id` should be a stable, filesystem-safe identifier (e.g. the app's
/// bundle id) so multiple games on the same machine don't collide.
pub fn app_data_dir(app_id: &str) -> Result<String, String> {
    let home = env::var("HOME").map_err(|err| format!("HOME is not set: {err}"))?;
    let dir = Path::new(&home)
        .join("Library")
        .join("Application Support")
        .join(app_id);
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    dir.into_os_string()
        .into_string()
        .map_err(|value| format!("app data path is not valid UTF-8: {value:?}"))
}

/// Runs `job` on the host's bounded worker pool; its result comes back as a
/// completion on the host proactor, and an app waiting on an idle frame gets
/// a frame to take it in. See [`crate::Offloaded`].
pub fn offload<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> crate::Offloaded<T> {
    crate::offload::offload_through_with_wake(
        with_mac_proactor(|proactor| proactor.handle.clone()),
        job,
        app_wake_poster(WAKE_SUBTYPE_OFFLOAD),
    )
}

/// A result another thread will deliver: finish the [`crate::Completer`]
/// from any thread and read the [`crate::Offloaded`] like an offloaded job's.
/// On macOS a delivered result runs a frame, as an offloaded job's does.
pub fn completion<T: Send + 'static>() -> (crate::Completer<T>, crate::Offloaded<T>) {
    let handle = with_mac_proactor(|proactor| proactor.handle.clone());
    let wake = app_wake_poster(WAKE_SUBTYPE_OFFLOAD);
    crate::offload::completion_via(move |store| {
        if handle.enqueue_work(move |_| store()).is_ok() {
            wake();
        }
    })
}

/// A [`crate::FrameWaker`] any thread can use to get the app a frame.
pub fn frame_waker() -> crate::FrameWaker {
    let wake = app_wake_poster(WAKE_SUBTYPE_OFFLOAD);
    crate::FrameWaker::new(wake)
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

pub async fn load_font(path: &str) -> Result<DesktopFont, String> {
    std::fs::metadata(path).map_err(|err| format!("failed to stat font {path}: {err}"))?;
    Ok(DesktopFont::new(Some(path.to_string())))
}

/// See `base_language_tag`'s doc comment in `lib.rs` for the contract.
/// Queries `[NSLocale preferredLanguages]` — the user's actual System
/// Settings > Language & Region preference order — rather than `LANG`/
/// `LC_ALL`, which are frequently unset or stale in a GUI-launched
/// macOS app's environment (unlike a process launched from a shell).
#[must_use]
pub fn system_locale() -> String {
    unsafe {
        let languages: *mut AnyObject = msg_send![class!(NSLocale), preferredLanguages];
        let first: *mut AnyObject = msg_send![languages, firstObject];
        ns_string_to_rust(first)
            .and_then(|raw| crate::base_language_tag(&raw))
            .unwrap_or_else(|| "en".to_string())
    }
}

pub fn measure_text_metrics(
    text: &str,
    font: Option<&DesktopFont>,
    font_size: u16,
    font_scale: f32,
) -> TextMetrics {
    metal_measure_text_metrics(
        text,
        font.and_then(DesktopFont::source_path),
        font_size as f32 * font_scale,
    )
    .unwrap_or(TextMetrics {
        width: text.chars().count() as f32 * font_size as f32 * font_scale * 0.6,
        height: font_size as f32 * font_scale,
    })
}

pub fn measure_font_line_metrics(
    font: Option<&DesktopFont>,
    font_size: u16,
    font_scale: f32,
) -> FontLineMetrics {
    metal_measure_font_line_metrics(
        font.and_then(DesktopFont::source_path),
        font_size as f32 * font_scale,
    )
    .unwrap_or(FontLineMetrics {
        ascent: font_size as f32 * font_scale * 0.8,
        descent: font_size as f32 * font_scale * 0.2,
        leading: 0.0,
        ink_top_from_baseline: font_size as f32 * font_scale * 0.8,
        ink_bottom_from_baseline: font_size as f32 * font_scale * 0.2,
        ink_height: font_size as f32 * font_scale,
        baseline_from_top: font_size as f32 * font_scale * 0.8,
        line_height: font_size as f32 * font_scale,
        line_box_height: ui_core::single_line_text_box_height(font_size) * font_scale.max(0.0),
        line_step: ui_core::multiline_line_step(font_size) * font_scale.max(0.0),
        raster_pad_top: 0.0,
        raster_pad_bottom: 0.0,
    })
}

pub fn wrap_text_lines(
    text: &str,
    font: Option<&DesktopFont>,
    font_size: u16,
    font_scale: f32,
    max_width: f32,
) -> Vec<String> {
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
            let candidate = format!("{} {}", current_line, word);
            if measure_text_metrics(&candidate, font, font_size, font_scale).width <= max_width {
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

#[allow(clippy::too_many_arguments)] // public cross-platform API shared by all backend impls (linux/windows/ios/android/fallback mirror this exact signature) and consumed externally by sng-rusty - restructuring is a real breaking-API change, out of scope for a lint pass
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
    let mut ops = Vec::new();
    let line_height = ui_core::multiline_line_step(font_size) * font_scale.max(0.0);
    let line_box_height = ui_core::single_line_text_box_height(font_size) * font_scale.max(0.0);
    let mut current_y = y;
    for line in lines {
        if !line.is_empty() {
            let metrics = measure_text_metrics(line, font, font_size, font_scale);
            ops.push(RenderOp::Text {
                rect: ui_core::geometry::Rect {
                    x,
                    y: current_y,
                    width: metrics.width.max(1.0),
                    height: line_box_height,
                },
                text: line.clone(),
                style: RenderTextStyle {
                    color,
                    font_size,
                    horizontal_align: loadngo_host_core::RenderTextHorizontalAlign::Left,
                    vertical_align: loadngo_host_core::RenderTextVerticalAlign::Top,
                    vertical_metric_mode:
                        loadngo_host_core::RenderTextVerticalMetricMode::LogicalLineBox,
                    layout_mode: loadngo_host_core::RenderTextLayoutMode::SingleLine,
                    overflow: loadngo_host_core::RenderTextOverflow::Clip,
                },
            });
        }
        current_y += line_height + line_spacing;
    }
    render_ops(&ops, font);
}

pub fn render_ops(ops: &[RenderOp], font: Option<&DesktopFont>) {
    let renderer = Renderer::new(RendererConfig::default());
    let commands = renderer.encode_render_ops(ops);
    render_commands(&commands, font);
}

pub fn render_widget_paint_ops(ops: &[PaintOp]) {
    let renderer = Renderer::new(RendererConfig::default());
    let commands = renderer.encode_paint_ops(ops);
    render_commands(&commands, None);
}

pub fn clear(color: UiColor) {
    render_commands(&[FrameCommand::Clear { color }], None);
}

pub fn draw_plain_text(text: &str, x: f32, y: f32, size: f32, color: UiColor) -> TextMetrics {
    let (font_size, font_scale) = font_size_and_scale(size);
    let metrics = measure_text_metrics(text, None, font_size, font_scale);
    let line_box_height = ui_core::single_line_text_box_height(font_size) * font_scale.max(0.0);
    render_commands(
        &[FrameCommand::Text(loadngo_renderer::TextRequest {
            rect: ui_core::geometry::Rect {
                x,
                y,
                width: metrics.width.max(1.0),
                height: line_box_height,
            },
            clip_rect: None,
            text: text.to_string(),
            style: RenderTextStyle {
                color,
                font_size,
                horizontal_align: loadngo_host_core::RenderTextHorizontalAlign::Left,
                vertical_align: loadngo_host_core::RenderTextVerticalAlign::Top,
                vertical_metric_mode:
                    loadngo_host_core::RenderTextVerticalMetricMode::LogicalLineBox,
                layout_mode: loadngo_host_core::RenderTextLayoutMode::SingleLine,
                overflow: loadngo_host_core::RenderTextOverflow::Clip,
            },
            font_source: None,
            direction: loadngo_renderer::TextDirection::Auto,
            script: loadngo_renderer::TextScript::Auto,
            language: None,
        })],
        None,
    );
    metrics
}

pub fn blit_texture(texture: &DesktopTexture, rect: UiRect, alpha: f32) {
    render_commands(
        &[FrameCommand::Image(loadngo_renderer::ImageRequest {
            image_key: texture.image_key.clone(),
            rect,
            clip_rect: None,
            alpha,
        })],
        None,
    );
}

pub fn upload_texture(image: &DecodedImage) -> Result<DesktopTexture, String> {
    upload_texture_with_image_key(None, image)
}

pub fn upload_texture_with_image_key(
    image_key: Option<&str>,
    image: &DecodedImage,
) -> Result<DesktopTexture, String> {
    image.validate_rgba8()?;
    let image_key = match image_key {
        Some(key) => key.to_string(),
        None => TEXTURE_COUNTER.with(|counter| {
            let mut counter = counter.borrow_mut();
            *counter += 1;
            format!("__loadngo_uploaded_texture_{}", *counter)
        }),
    };
    register_image_resource(&image_key, image);
    Ok(DesktopTexture::new(
        image_key,
        image.width as f32,
        image.height as f32,
    ))
}

pub fn draw_texture_fit(texture: &DesktopTexture, x: f32, y: f32, width: f32, height: f32) {
    let scale = (width / texture.width())
        .min(height / texture.height())
        .max(0.01);
    let draw_w = texture.width() * scale;
    let draw_h = texture.height() * scale;
    let draw_x = x + (width - draw_w) * 0.5;
    let draw_y = y + (height - draw_h) * 0.5;
    blit_texture(
        texture,
        UiRect {
            x: draw_x,
            y: draw_y,
            width: draw_w,
            height: draw_h,
        },
        1.0,
    );
}

pub fn draw_rectangle(x: f32, y: f32, w: f32, h: f32, color: UiColor) {
    render_commands(
        &[FrameCommand::FillRect {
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
    render_commands(
        &[FrameCommand::StrokeRect {
            rect: UiRect {
                x,
                y,
                width: w,
                height: h,
            },
            color,
            thickness: thickness.max(1.0).round() as i32,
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

pub async fn next_frame(demand: FrameDemand) {
    NextFrameFuture::new(demand).await;
}

pub fn simulate_mouse_with_touch(_enabled: bool) {}

fn render_commands(commands: &[FrameCommand], font: Option<&DesktopFont>) {
    if commands.is_empty() {
        return;
    }
    with_desktop_backend_runtime(|runtime| {
        runtime.pending_commands.extend_from_slice(commands);
        if let Some(source) = font.and_then(DesktopFont::source_path) {
            runtime.pending_font_source = Some(source.to_string());
        }
        runtime.detail = "loadngo Metal backend queued the current frame commands".to_string();
    });
}

fn flush_selected_backend() {
    with_desktop_backend_runtime(|runtime| {
        if runtime.pending_commands.is_empty() {
            return;
        }

        let pending_commands = std::mem::take(&mut runtime.pending_commands);
        let pending_font_source = runtime.pending_font_source.take();
        let pending_image_revisions = loadngo_gfx_metal::frame_image_revisions(&pending_commands);
        let unchanged_frame = runtime
            .last_submitted_commands
            .as_ref()
            .is_some_and(|last| last == &pending_commands)
            && runtime.last_submitted_font_source == pending_font_source
            && runtime.last_submitted_image_revisions == pending_image_revisions;
        if unchanged_frame {
            return;
        }
        let backend = match runtime.ensure_metal_ready() {
            Ok(backend) => backend,
            Err(err) => {
                runtime.detail = format!("Metal backend unavailable: {err}");
                return;
            }
        };
        backend.set_text_font_source(pending_font_source.as_deref());
        match Renderer::new(RendererConfig::default()).render(backend, &pending_commands) {
            Ok(()) => {
                runtime.last_submitted_commands = Some(pending_commands);
                runtime.last_submitted_font_source = pending_font_source;
                runtime.last_submitted_image_revisions = pending_image_revisions;
                runtime.last_used = DesktopRenderBackendKind::Metal;
            }
            Err(err) => {
                runtime.detail = format!("Metal backend render failed: {err}");
            }
        }
    });
}

fn font_size_and_scale(size: f32) -> (u16, f32) {
    let clamped = size.max(1.0);
    let font_size = clamped.round().min(u16::MAX as f32) as u16;
    let font_scale = (clamped / font_size as f32).max(0.01);
    (font_size, font_scale)
}

fn create_window(
    window: &WindowDescriptor,
    icon: Option<&WindowIconSet>,
) -> (Retained<AnyObject>, Retained<AnyObject>, SurfaceInfo) {
    unsafe {
        promote_process_to_foreground();
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![app, finishLaunching];
        // No window tabs: loadngo apps have one window, and AppKit would
        // otherwise add Show Tab Bar / Show All Tabs to a View menu.
        let _: () = msg_send![class!(NSWindow), setAllowsAutomaticWindowTabbing: false];
        install_main_menu(&[]);
        if let Some(icon) = icon {
            if let Some(image) = ns_image_from_rgba(&icon.big_rgba8, 64, 64) {
                let _: () = msg_send![app, setApplicationIconImage: &*image];
            }
        }

        let width = window.width.unwrap_or(1280) as f64;
        let height = window.height.unwrap_or(720) as f64;
        let frame = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width, height },
        };
        let style_mask = NS_WINDOW_STYLE_MASK_TITLED
            | NS_WINDOW_STYLE_MASK_CLOSABLE
            | NS_WINDOW_STYLE_MASK_MINIATURIZABLE
            | NS_WINDOW_STYLE_MASK_RESIZABLE;
        let window_raw: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window_raw: *mut AnyObject = msg_send![
            window_raw,
            initWithContentRect: frame,
            styleMask: style_mask,
            backing: NS_BACKING_STORE_BUFFERED,
            defer: false
        ];
        let window_obj = Retained::from_raw(window_raw)
            .expect("NSWindow allocation should succeed for loadngo host-desktop");
        let title = ns_string(&window.title);
        let _: () = msg_send![&*window_obj, setTitle: &*title];
        let _: () = msg_send![&*window_obj, setReleasedWhenClosed: false];
        let _: () = msg_send![&*window_obj, setAcceptsMouseMovedEvents: true];
        let _: () = msg_send![&*window_obj, center];
        let _: () =
            msg_send![&*window_obj, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
        let _: () = msg_send![app, activateIgnoringOtherApps: true];

        // The content view is loadngo's own NSView subclass, which accepts
        // files dragged from Finder.
        let view_ptr: *mut AnyObject = msg_send![file_drop_view_class(), alloc];
        let view_ptr: *mut AnyObject = msg_send![view_ptr, initWithFrame: frame];
        let _: () = msg_send![&*window_obj, setContentView: view_ptr];
        // The window retains its content view.
        let _: () = msg_send![view_ptr, release];
        let file_url = ns_string("public.file-url");
        let types: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: &*file_url];
        let _: () = msg_send![view_ptr, registerForDraggedTypes: types];
        let view_ptr: *mut AnyObject = msg_send![&*window_obj, contentView];
        let _: () = msg_send![&*window_obj, invalidateCursorRectsForView: view_ptr];
        let view_obj = Retained::retain(view_ptr)
            .expect("contentView should be retainable for loadngo host-desktop");
        let bounds: CGRect = msg_send![&*view_obj, bounds];
        (
            window_obj,
            view_obj,
            SurfaceInfo {
                width: bounds.size.width as f32,
                height: bounds.size.height as f32,
            },
        )
    }
}

fn promote_process_to_foreground() {
    unsafe {
        let mut psn = ProcessSerialNumber {
            high_long_of_psn: 0,
            low_long_of_psn: 0,
        };
        let status = GetCurrentProcess(&mut psn);
        if status == 0 {
            let _ = TransformProcessType(&mut psn, K_PROCESS_TRANSFORM_TO_FOREGROUND_APPLICATION);
            let _ = SetFrontProcess(&psn);
        }
    }
}

fn ns_image_from_rgba(rgba: &[u8], width: usize, height: usize) -> Option<Retained<AnyObject>> {
    if rgba.len() != width * height * 4 {
        return None;
    }
    unsafe {
        let rep_alloc: *mut AnyObject = msg_send![class!(NSBitmapImageRep), alloc];
        if rep_alloc.is_null() {
            return None;
        }
        let rep_raw: *mut AnyObject = msg_send![
            rep_alloc,
            initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>(),
            pixelsWide: width,
            pixelsHigh: height,
            bitsPerSample: 8usize,
            samplesPerPixel: 4usize,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: &*ns_string("NSCalibratedRGBColorSpace"),
            bitmapFormat: 0usize,
            bytesPerRow: width * 4,
            bitsPerPixel: 32usize
        ];
        let rep = Retained::from_raw(rep_raw)?;
        let bitmap_data: *mut u8 = msg_send![&*rep, bitmapData];
        if bitmap_data.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(rgba.as_ptr(), bitmap_data, rgba.len());

        let image_alloc: *mut AnyObject = msg_send![class!(NSImage), alloc];
        if image_alloc.is_null() {
            return None;
        }
        let image_raw: *mut AnyObject = msg_send![
            image_alloc,
            initWithSize: CGSize {
                width: width as f64,
                height: height as f64,
            }
        ];
        let image = Retained::from_raw(image_raw)?;
        let _: () = msg_send![&*image, addRepresentation: &*rep];
        Some(image)
    }
}

/// This host runs its own loop instead of `NSApplication::run`, so nothing else drains
/// the objects AppKit and Metal autorelease (the wait's `NSDate`, drawables, command
/// buffers): each iteration gets its own pool. Without one they were never freed; the
/// desktop widget reached 1 GB after three days (Codex, `system-stats/DIAGNOSTICS.md`).
fn run_event_loop() {
    while objc2::rc::autoreleasepool(|_| run_event_loop_once()) {}
}

/// One wait-for-events, proactor drain and entry poll; false once the app should close.
fn run_event_loop_once() -> bool {
    let should_break = APP_STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .map(|s| s.should_close)
            .unwrap_or(true)
    });
    if should_break {
        return false;
    }
    let timeout = with_mac_proactor(|proactor| {
        proactor
            .proactor
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    });
    pump_events_until(timeout);
    drain_proactor();
    if poll_entry_future() {
        APP_STATE.with(|state| {
            if let Some(state) = state.borrow_mut().as_mut() {
                state.should_close = true;
            }
        });
    }
    true
}

fn pump_events_until(timeout: Option<Duration>) {
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let mode = ns_string("kCFRunLoopDefaultMode");
        let first_wait = ns_date_for_timeout(timeout);
        let event: *mut AnyObject = msg_send![
            app,
            nextEventMatchingMask: NSEVENT_MASK_ANY,
            untilDate: &*first_wait,
            inMode: &*mode,
            dequeue: true
        ];
        if !event.is_null() {
            dispatch_event(app, event);
            let distant_past: *mut AnyObject = msg_send![class!(NSDate), distantPast];
            loop {
                let event: *mut AnyObject = msg_send![
                    app,
                    nextEventMatchingMask: NSEVENT_MASK_ANY,
                    untilDate: distant_past,
                    inMode: &*mode,
                    dequeue: true
                ];
                if event.is_null() {
                    break;
                }
                dispatch_event(app, event);
            }
        }
        let _: () = msg_send![app, updateWindows];
    }
    APP_STATE.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            let visible: bool = unsafe { msg_send![&*state.window, isVisible] };
            if !visible {
                state.should_close = true;
            }
            let is_key_window: bool = unsafe { msg_send![&*state.window, isKeyWindow] };
            if !is_key_window {
                state.input.clear_keyboard_state();
            }
            // A window can be key within an app that is not active: launched
            // from a shell, the app may never be brought to the front.
            let app: *mut AnyObject =
                unsafe { msg_send![class!(NSApplication), sharedApplication] };
            let app_active: bool = unsafe { msg_send![app, isActive] };
            state.focused = is_key_window && app_active;
            let bounds: CGRect = unsafe { msg_send![&*state.view, bounds] };
            state.surface = SurfaceInfo {
                width: bounds.size.width as f32,
                height: bounds.size.height as f32,
            };
            update_window_cursor(&state.window);
        }
    });
}

// ----- file drops -----

/// NSDragOperationCopy and NSDragOperationNone.
const DRAG_OPERATION_COPY: usize = 1;
const DRAG_OPERATION_NONE: usize = 0;

/// A plain NSView subclass whose only addition is being a dragging
/// destination for file URLs. Built at run time so the host needs no AppKit
/// bindings crate.
fn file_drop_view_class() -> &'static objc2::runtime::AnyClass {
    static CLASS: std::sync::OnceLock<&'static objc2::runtime::AnyClass> =
        std::sync::OnceLock::new();
    CLASS.get_or_init(|| {
        let mut builder = objc2::runtime::ClassBuilder::new(c"LoadngoContentView", class!(NSView))
            .expect("LoadngoContentView is defined once");
        unsafe {
            builder.add_method(
                sel!(draggingEntered:),
                dragging_updated as unsafe extern "C-unwind" fn(_, _, _) -> _,
            );
            builder.add_method(
                sel!(draggingUpdated:),
                dragging_updated as unsafe extern "C-unwind" fn(_, _, _) -> _,
            );
            builder.add_method(
                sel!(draggingExited:),
                dragging_exited as unsafe extern "C-unwind" fn(_, _, _),
            );
            builder.add_method(
                sel!(performDragOperation:),
                perform_drag_operation as unsafe extern "C-unwind" fn(_, _, _) -> _,
            );
        }
        builder.register()
    })
}

/// The file paths on a drag's pasteboard; empty when it carries no files.
unsafe fn dragged_paths(info: *mut AnyObject) -> Vec<PathBuf> {
    let pasteboard: *mut AnyObject = msg_send![info, draggingPasteboard];
    if pasteboard.is_null() {
        return Vec::new();
    }
    let classes: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: class!(NSURL)];
    let urls: *mut AnyObject = msg_send![
        pasteboard,
        readObjectsForClasses: classes,
        options: std::ptr::null_mut::<AnyObject>()
    ];
    if urls.is_null() {
        return Vec::new();
    }
    let count: usize = msg_send![urls, count];
    let mut paths = Vec::with_capacity(count);
    for index in 0..count {
        let url: *mut AnyObject = msg_send![urls, objectAtIndex: index];
        let is_file: bool = msg_send![url, isFileURL];
        if !is_file {
            continue;
        }
        let path: *mut AnyObject = msg_send![url, path];
        if let Some(path) = ns_string_to_rust(path) {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

/// Updates the drag state from a dragging callback and wakes an idle frame.
unsafe fn record_drag(
    view: *mut AnyObject,
    info: *mut AnyObject,
    over: bool,
    dropped: Vec<PathBuf>,
) {
    let point_in_window: CGPoint = msg_send![info, draggingLocation];
    let point: CGPoint = msg_send![
        view,
        convertPoint: point_in_window,
        fromView: std::ptr::null_mut::<AnyObject>()
    ];
    let bounds: CGRect = msg_send![view, bounds];
    APP_STATE.with(|state| {
        // AppKit calls these while dispatching an event, outside any borrow
        // of the host state; a drag update that does find it borrowed is
        // dropped, and the next one carries the same information.
        let Ok(mut state) = state.try_borrow_mut() else {
            return;
        };
        let Some(state) = state.as_mut() else {
            return;
        };
        state.input.snapshot.mouse_x = point.x as f32;
        state.input.snapshot.mouse_y = (bounds.size.height - point.y) as f32;
        state.input.snapshot.file_drag_over = over;
        state.input.snapshot.dropped_files.extend(dropped);
        state.event_epoch = state.event_epoch.saturating_add(1);
        for waker in state.next_frame_wakers.drain(..) {
            waker.wake();
        }
    });
}

unsafe extern "C-unwind" fn dragging_updated(
    this: *mut AnyObject,
    _sel: objc2::runtime::Sel,
    info: *mut AnyObject,
) -> usize {
    if dragged_paths(info).is_empty() {
        return DRAG_OPERATION_NONE;
    }
    record_drag(this, info, true, Vec::new());
    DRAG_OPERATION_COPY
}

unsafe extern "C-unwind" fn dragging_exited(
    this: *mut AnyObject,
    _sel: objc2::runtime::Sel,
    info: *mut AnyObject,
) {
    record_drag(this, info, false, Vec::new());
}

unsafe extern "C-unwind" fn perform_drag_operation(
    this: *mut AnyObject,
    _sel: objc2::runtime::Sel,
    info: *mut AnyObject,
) -> objc2::runtime::Bool {
    let paths = dragged_paths(info);
    let accepted = !paths.is_empty();
    record_drag(this, info, false, paths);
    objc2::runtime::Bool::new(accepted)
}

// ----- menu bar -----

define_class!(
    /// Receives every loadngo menu item's action; the item's tag names the
    /// command.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    struct LoadngoMenuTarget;

    impl LoadngoMenuTarget {
        #[unsafe(method(loadngoMenuItem:))]
        fn menu_item(&self, sender: *mut AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            menu_item_chosen(tag);
        }
    }
);

thread_local! {
    static MENU_TARGET: RefCell<Option<Retained<LoadngoMenuTarget>>> = const { RefCell::new(None) };
    /// What the application menu's Quit sends; `None` quits.
    static MENU_QUIT: RefCell<Option<ui_core::MenuCommand>> = const { RefCell::new(None) };
}

/// The tag of the application menu's Quit item.
const QUIT_TAG: isize = -1;
const NSEVENT_MODIFIER_FLAG_SHIFT_MASK: usize = 1 << 17;
const NSEVENT_MODIFIER_FLAG_OPTION_MASK: usize = 1 << 19;
const NSEVENT_MODIFIER_FLAG_COMMAND_MASK: usize = 1 << 20;

fn menu_item_chosen(tag: isize) {
    let command = if tag == QUIT_TAG {
        MENU_QUIT.with(|quit| *quit.borrow())
    } else {
        Some(ui_core::MenuCommand(tag as u32))
    };
    APP_STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return;
        };
        match command {
            Some(command) => state.input.snapshot.menu_commands.push(command),
            None => state.should_close = true,
        }
        state.event_epoch = state.event_epoch.saturating_add(1);
        for waker in state.next_frame_wakers.drain(..) {
            waker.wake();
        }
    });
}

fn menu_target() -> Retained<LoadngoMenuTarget> {
    MENU_TARGET.with(|target| {
        target
            .borrow_mut()
            .get_or_insert_with(|| {
                let mtm =
                    MainThreadMarker::new().expect("loadngo menus are built on the main thread");
                unsafe { msg_send![LoadngoMenuTarget::alloc(mtm), init] }
            })
            .clone()
    })
}

/// A new, empty NSMenu that keeps the enabled state each item is given.
unsafe fn new_menu(title: &str) -> Retained<AnyObject> {
    let title = ns_string(title);
    let menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
    let menu: *mut AnyObject = msg_send![menu, initWithTitle: &*title];
    let menu = Retained::from_raw(menu).expect("NSMenu allocation");
    let _: () = msg_send![&*menu, setAutoenablesItems: false];
    menu
}

/// Adds an item to `menu`. With `tag` the item sends `loadngoMenuItem:` to
/// the loadngo target; otherwise `action` goes up the responder chain.
unsafe fn add_menu_item(
    menu: &AnyObject,
    title: &str,
    action: objc2::runtime::Sel,
    key: &str,
    modifiers: usize,
    tag: Option<isize>,
    enabled: bool,
) {
    let title = ns_string(title);
    let key = ns_string(key);
    let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
    let item: *mut AnyObject =
        msg_send![item, initWithTitle: &*title, action: action, keyEquivalent: &*key];
    let item = Retained::from_raw(item).expect("NSMenuItem allocation");
    let _: () = msg_send![&*item, setKeyEquivalentModifierMask: modifiers];
    if let Some(tag) = tag {
        let target = menu_target();
        let _: () = msg_send![&*item, setTarget: &*target];
        let _: () = msg_send![&*item, setTag: tag];
    }
    let _: () = msg_send![&*item, setEnabled: enabled];
    let _: () = msg_send![menu, addItem: &*item];
}

unsafe fn add_separator(menu: &AnyObject) {
    let item: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![menu, addItem: item];
}

/// Adds `submenu` to the menu bar `main_menu` under its title.
unsafe fn add_submenu(main_menu: &AnyObject, submenu: &AnyObject) {
    let item: *mut AnyObject = msg_send![class!(NSMenuItem), new];
    let item = Retained::from_raw(item).expect("NSMenuItem allocation");
    let _: () = msg_send![&*item, setSubmenu: submenu];
    let _: () = msg_send![main_menu, addItem: &*item];
}

fn shortcut_mask(shortcut: &ui_core::Shortcut) -> usize {
    let mut mask = NSEVENT_MODIFIER_FLAG_COMMAND_MASK;
    if shortcut.shift {
        mask |= NSEVENT_MODIFIER_FLAG_SHIFT_MASK;
    }
    if shortcut.alt {
        mask |= NSEVENT_MODIFIER_FLAG_OPTION_MASK;
    }
    mask
}

/// Shows `menu_bar` in the system menu bar, between the standard
/// application menu (Hide, Hide Others, Show All, Quit) and Window menu
/// (Minimize, Zoom). Chosen items arrive as `InputSnapshot::menu_commands`.
/// Returns `true`: macOS shows the menus itself. Call again when titles or
/// enabled states change; each call rebuilds the menu bar.
pub fn set_menu_bar(menu_bar: &ui_core::MenuBar) -> bool {
    MENU_QUIT.with(|quit| *quit.borrow_mut() = menu_bar.quit);
    install_main_menu(&menu_bar.menus);
    true
}

/// The standard menus every loadngo app gets at launch, before the app sets
/// its own.
fn install_main_menu(app_menus: &[ui_core::Menu]) {
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let process: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
        let name: *mut AnyObject = msg_send![process, processName];
        let name = ns_string_to_rust(name).unwrap_or_default();
        let main_menu = new_menu("");

        let app_menu = new_menu(&name);
        let none = 0usize;
        let cmd = NSEVENT_MODIFIER_FLAG_COMMAND_MASK;
        add_menu_item(
            &app_menu,
            &format!("Hide {name}"),
            sel!(hide:),
            "h",
            cmd,
            None,
            true,
        );
        add_menu_item(
            &app_menu,
            "Hide Others",
            sel!(hideOtherApplications:),
            "h",
            cmd | NSEVENT_MODIFIER_FLAG_OPTION_MASK,
            None,
            true,
        );
        add_menu_item(
            &app_menu,
            "Show All",
            sel!(unhideAllApplications:),
            "",
            none,
            None,
            true,
        );
        add_separator(&app_menu);
        add_menu_item(
            &app_menu,
            &format!("Quit {name}"),
            sel!(loadngoMenuItem:),
            "q",
            cmd,
            Some(QUIT_TAG),
            true,
        );
        add_submenu(&main_menu, &app_menu);

        for menu in app_menus {
            let submenu = new_menu(&menu.title);
            for item in &menu.items {
                match item {
                    ui_core::MenuItem::Separator => add_separator(&submenu),
                    ui_core::MenuItem::Command {
                        command,
                        title,
                        shortcut,
                        enabled,
                    } => {
                        let (key, mask) = shortcut.map_or((String::new(), none), |shortcut| {
                            (shortcut.key.to_string(), shortcut_mask(&shortcut))
                        });
                        add_menu_item(
                            &submenu,
                            title,
                            sel!(loadngoMenuItem:),
                            &key,
                            mask,
                            Some(command.0 as isize),
                            *enabled,
                        );
                    }
                }
            }
            add_submenu(&main_menu, &submenu);
        }

        let window_menu = new_menu("Window");
        add_menu_item(
            &window_menu,
            "Minimize",
            sel!(performMiniaturize:),
            "m",
            cmd,
            None,
            true,
        );
        add_menu_item(
            &window_menu,
            "Zoom",
            sel!(performZoom:),
            "",
            none,
            None,
            true,
        );
        add_submenu(&main_menu, &window_menu);

        let _: () = msg_send![app, setMainMenu: &*main_menu];
        let _: () = msg_send![app, setWindowsMenu: &*window_menu];
    }
}

/// Offers a Cmd key press to the menu bar first, as AppKit does; true when
/// a menu item took it, so the app never also sees the key.
unsafe fn menu_takes_key(app: *mut AnyObject, event: *mut AnyObject) -> bool {
    let flags: u64 = msg_send![event, modifierFlags];
    if flags & NSEVENT_MODIFIER_FLAG_COMMAND == 0 {
        return false;
    }
    let main_menu: *mut AnyObject = msg_send![app, mainMenu];
    if main_menu.is_null() {
        return false;
    }
    msg_send![main_menu, performKeyEquivalent: event]
}

/// Routes one AppKit event: key equivalents to the menu bar, everything else
/// into loadngo's input state and, where AppKit needs it, on to the app.
unsafe fn dispatch_event(app: *mut AnyObject, event: *mut AnyObject) {
    let event_type: u64 = msg_send![event, type];
    if event_type == NSEVENT_TYPE_KEY_DOWN && menu_takes_key(app, event) {
        return;
    }
    handle_event(event);
    if should_forward_event_to_app(event_type) {
        let _: () = msg_send![app, sendEvent: event];
    }
}

fn should_forward_event_to_app(event_type: u64) -> bool {
    !matches!(event_type, NSEVENT_TYPE_KEY_DOWN | NSEVENT_TYPE_KEY_UP)
}

fn drain_proactor() {
    with_mac_proactor(HostProactor::drain_ready);
}

/// The button of a mouse-down or mouse-up event; `None` for back, forward
/// and other extra buttons.
fn event_button(event: *mut AnyObject, event_type: u64) -> Option<ui_core::PointerButton> {
    match event_type {
        NSEVENT_TYPE_LEFT_MOUSE_DOWN | NSEVENT_TYPE_LEFT_MOUSE_UP => {
            Some(ui_core::PointerButton::Primary)
        }
        NSEVENT_TYPE_RIGHT_MOUSE_DOWN | NSEVENT_TYPE_RIGHT_MOUSE_UP => {
            Some(ui_core::PointerButton::Secondary)
        }
        _ => {
            let number: isize = unsafe { msg_send![event, buttonNumber] };
            (number == 2).then_some(ui_core::PointerButton::Middle)
        }
    }
}

fn handle_event(event: *mut AnyObject) {
    let event_type: u64 = unsafe { msg_send![event, type] };
    if event_type == 15 {
        let subtype: i16 = unsafe { msg_send![event, subtype] };
        if subtype == WAKE_SUBTYPE_LOG {
            return;
        }
        // WAKE_SUBTYPE_OFFLOAD falls through: it changes no input, but
        // advances the event epoch below so an idle frame runs.
    }
    APP_STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return;
        };
        let modifiers = event_modifiers(event);
        match event_type {
            NSEVENT_TYPE_LEFT_MOUSE_DOWN
            | NSEVENT_TYPE_RIGHT_MOUSE_DOWN
            | NSEVENT_TYPE_OTHER_MOUSE_DOWN => {
                let Some(button) = event_button(event, event_type) else {
                    return;
                };
                let (x, y, inside) = event_point_in_view(&state.view, event);
                state.input.snapshot.mouse_button = button;
                state.input.snapshot.modifiers = modifiers;
                state.input.snapshot.mouse_x = x;
                state.input.snapshot.mouse_y = y;
                if inside {
                    state.input.snapshot.mouse_pressed = true;
                    state.input.snapshot.mouse_down = true;
                }
            }
            NSEVENT_TYPE_LEFT_MOUSE_UP
            | NSEVENT_TYPE_RIGHT_MOUSE_UP
            | NSEVENT_TYPE_OTHER_MOUSE_UP => {
                let Some(button) = event_button(event, event_type) else {
                    return;
                };
                let (x, y, inside) = event_point_in_view(&state.view, event);
                state.input.snapshot.mouse_button = button;
                state.input.snapshot.modifiers = modifiers;
                state.input.snapshot.mouse_x = x;
                state.input.snapshot.mouse_y = y;
                if inside {
                    state.input.snapshot.mouse_released = true;
                }
                state.input.snapshot.mouse_down = false;
            }
            NSEVENT_TYPE_MOUSE_MOVED
            | NSEVENT_TYPE_LEFT_MOUSE_DRAGGED
            | NSEVENT_TYPE_RIGHT_MOUSE_DRAGGED
            | NSEVENT_TYPE_OTHER_MOUSE_DRAGGED => {
                let (x, y, inside) = event_point_in_view(&state.view, event);
                let dragging = event_type != NSEVENT_TYPE_MOUSE_MOVED;
                if !reports_pointer_motion(inside, dragging, state.pointer_inside) {
                    return;
                }
                state.pointer_inside = inside;
                state.input.snapshot.modifiers = modifiers;
                state.input.snapshot.mouse_x = x;
                state.input.snapshot.mouse_y = y;
            }
            NSEVENT_TYPE_SCROLL_WHEEL => {
                let (_, _, inside) = event_point_in_view(&state.view, event);
                if inside {
                    let delta_x: f64 = unsafe { msg_send![event, scrollingDeltaX] };
                    let delta_y: f64 = unsafe { msg_send![event, scrollingDeltaY] };
                    // A trackpad or Magic Mouse reports a precise, continuous
                    // delta in points; a detented wheel reports whole
                    // notches. Callers need to know which, or they'll scale
                    // a pixel delta as though it were a notch -- see
                    // `InputSnapshot::mouse_wheel_precise`.
                    let precise: bool = unsafe { msg_send![event, hasPreciseScrollingDeltas] };
                    state.input.snapshot.modifiers = modifiers;
                    state.input.snapshot.mouse_wheel_x += delta_x as f32;
                    state.input.snapshot.mouse_wheel_y += delta_y as f32;
                    state.input.snapshot.mouse_wheel_precise = precise;
                }
            }
            NSEVENT_TYPE_KEY_DOWN => {
                let key_code: u16 = unsafe { msg_send![event, keyCode] };
                let typed_text = typed_text_from_event(event);
                state.input.apply_key_down(key_code, modifiers, &typed_text);
                if modifiers.ctrl && !modifiers.meta {
                    if let Some(code) = control_code_from_event(event) {
                        state.input.snapshot.control_text.push(code);
                    }
                }
            }
            NSEVENT_TYPE_KEY_UP => {
                let key_code: u16 = unsafe { msg_send![event, keyCode] };
                state.input.apply_key_up(key_code, modifiers);
            }
            _ => {}
        }
        state.event_epoch = state.event_epoch.saturating_add(1);
        for waker in state.next_frame_wakers.drain(..) {
            waker.wake();
        }
    });
}

/// Whether pointer motion goes to the app: inside the view, while a button
/// drags (a drag may leave the window), or the first move outside it.
fn reports_pointer_motion(inside: bool, dragging: bool, was_inside: bool) -> bool {
    inside || dragging || was_inside
}

fn point_in_view_bounds(bounds: CGRect, point_in_view: CGPoint) -> bool {
    point_in_view.x >= bounds.origin.x
        && point_in_view.x <= bounds.origin.x + bounds.size.width
        && point_in_view.y >= bounds.origin.y
        && point_in_view.y <= bounds.origin.y + bounds.size.height
}

fn event_point_in_view(view: &Retained<AnyObject>, event: *mut AnyObject) -> (f32, f32, bool) {
    unsafe {
        let point_in_window: CGPoint = msg_send![event, locationInWindow];
        let point_in_view: CGPoint = msg_send![&**view, convertPoint: point_in_window, fromView: std::ptr::null_mut::<AnyObject>()];
        let bounds: CGRect = msg_send![&**view, bounds];
        let inside = point_in_view_bounds(bounds, point_in_view);
        (
            point_in_view.x as f32,
            (bounds.size.height - point_in_view.y) as f32,
            inside,
        )
    }
}

fn advance_frame_clock() {
    APP_STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return;
        };
        let now = Instant::now();
        let dt = now.duration_since(state.last_tick).as_secs_f32();
        state.last_tick = now;
        state.timing = FrameTiming {
            delta_seconds: if dt > 0.0 { dt } else { 1.0 / 60.0 },
        };
        state.frame_epoch = state.frame_epoch.saturating_add(1);
        for waker in state.next_frame_wakers.drain(..) {
            waker.wake();
        }
    });
}

fn schedule_next_frame_tick(delay: Duration) {
    with_mac_proactor(|proactor| {
        let _ = proactor
            .handle
            .defer_for(delay, CompletionKind::Timer, 0, |_| advance_frame_clock());
    });
}

fn poll_entry_future() -> bool {
    let waker = runtime_waker();
    let mut cx = Context::from_waker(&waker);
    let mut future = APP_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.as_mut()?.entry_future.take()
    });

    let Some(mut future) = future.take() else {
        return true;
    };

    match future.as_mut().poll(&mut cx) {
        Poll::Ready(()) => true,
        Poll::Pending => {
            APP_STATE.with(|state| {
                if let Some(state) = state.borrow_mut().as_mut() {
                    state.entry_future = Some(future);
                }
            });
            false
        }
    }
}

struct NextFrameFuture {
    demand: FrameDemand,
    observed_event_epoch: u64,
    target_frame_epoch: u64,
    flushed: bool,
    scheduled: bool,
}

impl NextFrameFuture {
    fn new(demand: FrameDemand) -> Self {
        let (observed_event_epoch, target_frame_epoch) = APP_STATE.with(|state| {
            state
                .borrow()
                .as_ref()
                .map(|state| (state.event_epoch, state.frame_epoch.saturating_add(1)))
                .unwrap_or((0, 1))
        });
        Self {
            demand,
            observed_event_epoch,
            target_frame_epoch,
            flushed: false,
            scheduled: false,
        }
    }
}

impl Future for NextFrameFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.flushed {
            flush_selected_backend();
            self.flushed = true;
        }
        let ready = APP_STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else {
                return true;
            };
            match self.demand {
                FrameDemand::Idle => {
                    if state.event_epoch > self.observed_event_epoch {
                        true
                    } else {
                        state.next_frame_wakers.push(cx.waker().clone());
                        false
                    }
                }
                FrameDemand::After(_) => {
                    if state.frame_epoch >= self.target_frame_epoch {
                        true
                    } else {
                        state.next_frame_wakers.push(cx.waker().clone());
                        false
                    }
                }
                FrameDemand::IdleUntil(_) => {
                    if state.event_epoch > self.observed_event_epoch
                        || state.frame_epoch >= self.target_frame_epoch
                    {
                        true
                    } else {
                        state.next_frame_wakers.push(cx.waker().clone());
                        false
                    }
                }
            }
        });
        if !ready {
            if !self.scheduled {
                if let FrameDemand::After(delay) | FrameDemand::IdleUntil(delay) = self.demand {
                    schedule_next_frame_tick(delay);
                    self.scheduled = true;
                }
            }
            return Poll::Pending;
        }
        Poll::Ready(())
    }
}

fn ns_string(value: &str) -> Retained<AnyObject> {
    let cstr = CString::new(value).expect("NSString source should not contain interior NUL");
    unsafe { msg_send![class!(NSString), stringWithUTF8String: cstr.as_ptr()] }
}

fn event_modifiers(event: *mut AnyObject) -> ui_core::Modifiers {
    let flags: u64 = unsafe { msg_send![event, modifierFlags] };
    ui_core::Modifiers {
        shift: flags & NSEVENT_MODIFIER_FLAG_SHIFT != 0,
        ctrl: flags & NSEVENT_MODIFIER_FLAG_CONTROL != 0,
        alt: flags & NSEVENT_MODIFIER_FLAG_OPTION != 0,
        meta: flags & NSEVENT_MODIFIER_FLAG_COMMAND != 0,
    }
}

fn host_key_from_key_code(key_code: u16) -> Option<HostKey> {
    Some(match key_code {
        KEYCODE_ESCAPE => HostKey::Escape,
        KEYCODE_SPACE => HostKey::Space,
        KEYCODE_R => HostKey::R,
        KEYCODE_A => HostKey::A,
        KEYCODE_D => HostKey::D,
        KEYCODE_C => HostKey::C,
        KEYCODE_F => HostKey::F,
        KEYCODE_S => HostKey::S,
        KEYCODE_T => HostKey::T,
        KEYCODE_W => HostKey::W,
        KEYCODE_X => HostKey::X,
        KEYCODE_O => HostKey::O,
        KEYCODE_Q => HostKey::Q,
        KEYCODE_N => HostKey::N,
        KEYCODE_L => HostKey::L,
        KEYCODE_V => HostKey::V,
        KEYCODE_Y => HostKey::Y,
        KEYCODE_Z => HostKey::Z,
        KEYCODE_F3 => HostKey::F3,
        KEYCODE_TAB => HostKey::Tab,
        KEYCODE_ENTER => HostKey::Enter,
        KEYCODE_BACKSPACE => HostKey::Backspace,
        KEYCODE_DELETE => HostKey::Delete,
        KEYCODE_LEFT => HostKey::Left,
        KEYCODE_RIGHT => HostKey::Right,
        KEYCODE_UP => HostKey::Up,
        KEYCODE_DOWN => HostKey::Down,
        KEYCODE_HOME => HostKey::Home,
        KEYCODE_END => HostKey::End,
        KEYCODE_PAGE_UP => HostKey::PageUp,
        KEYCODE_PAGE_DOWN => HostKey::PageDown,
        _ => return None,
    })
}

fn typed_text_from_event(event: *mut AnyObject) -> String {
    let characters: *mut AnyObject = unsafe { msg_send![event, characters] };
    let Some(text) = ns_string_to_rust(characters) else {
        return String::new();
    };
    text.chars()
        .filter(|&ch| is_printable_text_input_char(ch))
        .collect()
}

/// The control code of a Ctrl key press: the key's character without
/// modifiers, mapped as a terminal maps it.
fn control_code_from_event(event: *mut AnyObject) -> Option<char> {
    let characters: *mut AnyObject = unsafe { msg_send![event, charactersIgnoringModifiers] };
    let text = ns_string_to_rust(characters)?;
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    InputSnapshot::control_code(ch)
}

fn ns_string_to_rust(ns_string: *mut AnyObject) -> Option<String> {
    if ns_string.is_null() {
        return None;
    }
    let ptr: *const std::ffi::c_char = unsafe { msg_send![ns_string, UTF8String] };
    if ptr.is_null() {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned(),
    )
}

fn is_printable_text_input_char(ch: char) -> bool {
    let code = ch as u32;
    !ch.is_control()
        && !matches!(
            code,
            0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
        )
}

fn ns_date_for_timeout(timeout: Option<Duration>) -> Retained<AnyObject> {
    unsafe {
        match timeout {
            Some(duration) if duration.is_zero() => {
                let date: *mut AnyObject = msg_send![class!(NSDate), distantPast];
                Retained::retain(date).expect("NSDate distantPast should be retainable")
            }
            Some(duration) => {
                let seconds = duration.as_secs_f64();
                let date: *mut AnyObject =
                    msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: seconds];
                Retained::retain(date)
                    .expect("NSDate dateWithTimeIntervalSinceNow should be retainable")
            }
            None => {
                let date: *mut AnyObject = msg_send![class!(NSDate), distantFuture];
                Retained::retain(date).expect("NSDate distantFuture should be retainable")
            }
        }
    }
}

fn update_window_cursor(window: &Retained<AnyObject>) {
    unsafe {
        let mouse_location: CGPoint = msg_send![class!(NSEvent), mouseLocation];
        let frame: CGRect = msg_send![&**window, frame];
        let left = frame.origin.x;
        let right = frame.origin.x + frame.size.width;
        let bottom = frame.origin.y;
        let top = frame.origin.y + frame.size.height;

        let near_left = (mouse_location.x - left).abs() <= WINDOW_RESIZE_CURSOR_MARGIN;
        let near_right = (mouse_location.x - right).abs() <= WINDOW_RESIZE_CURSOR_MARGIN;
        let near_bottom = (mouse_location.y - bottom).abs() <= WINDOW_RESIZE_CURSOR_MARGIN;
        let near_top = (mouse_location.y - top).abs() <= WINDOW_RESIZE_CURSOR_MARGIN;
        let inside_x = mouse_location.x >= left && mouse_location.x <= right;
        let inside_y = mouse_location.y >= bottom && mouse_location.y <= top;
        let prefers_text = CURSOR_PREFERS_TEXT.with(|prefers_text| *prefers_text.borrow());
        let resize = CURSOR_RESIZE.with(|resize| *resize.borrow());

        let cursor: *mut AnyObject = if let Some(horizontal) = resize {
            if horizontal {
                msg_send![class!(NSCursor), resizeLeftRightCursor]
            } else {
                msg_send![class!(NSCursor), resizeUpDownCursor]
            }
        } else if (near_left || near_right) && inside_y {
            msg_send![class!(NSCursor), resizeLeftRightCursor]
        } else if (near_top || near_bottom) && inside_x {
            msg_send![class!(NSCursor), resizeUpDownCursor]
        } else if prefers_text {
            msg_send![class!(NSCursor), IBeamCursor]
        } else {
            msg_send![class!(NSCursor), arrowCursor]
        };
        if !cursor.is_null() {
            let _: () = msg_send![cursor, set];
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
struct ProcessSerialNumber {
    high_long_of_psn: u32,
    low_long_of_psn: u32,
}

unsafe impl Encode for CGPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

const K_PROCESS_TRANSFORM_TO_FOREGROUND_APPLICATION: u32 = 1;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn GetCurrentProcess(psn: *mut ProcessSerialNumber) -> i32;
    fn TransformProcessType(psn: *mut ProcessSerialNumber, transform_state: u32) -> i32;
    fn SetFrontProcess(psn: *const ProcessSerialNumber) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_texture_registers_dimensions() {
        let image = DecodedImage::new(4, 2, vec![255; 4 * 2 * 4]);
        let texture = upload_texture(&image).expect("texture upload should succeed");
        assert_eq!(texture.width(), 4.0);
        assert_eq!(texture.height(), 2.0);
        assert!(texture
            .image_key()
            .starts_with("__loadngo_uploaded_texture_"));
    }

    #[test]
    fn point_in_view_bounds_rejects_title_bar_outside_content() {
        let bounds = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize {
                width: 1280.0,
                height: 720.0,
            },
        };

        assert!(point_in_view_bounds(bounds, CGPoint { x: 640.0, y: 360.0 }));
        assert!(!point_in_view_bounds(
            bounds,
            CGPoint { x: 640.0, y: 760.0 }
        ));
        assert!(!point_in_view_bounds(
            bounds,
            CGPoint { x: -10.0, y: 360.0 }
        ));
    }

    #[test]
    fn pointer_motion_elsewhere_on_screen_is_reported_once_then_dropped() {
        // Inside the view, and any drag, always reach the app.
        assert!(reports_pointer_motion(true, false, true));
        assert!(reports_pointer_motion(true, false, false));
        assert!(reports_pointer_motion(false, true, false));
        // Leaving the view is reported once, so hover clears...
        assert!(reports_pointer_motion(false, false, true));
        // ...and further motion outside it wakes nothing.
        assert!(!reports_pointer_motion(false, false, false));
    }

    #[test]
    fn input_state_preserves_simultaneous_held_keys_until_key_up() {
        let mut input = InputState::default();
        let modifiers = ui_core::Modifiers::default();

        input.apply_key_down(KEYCODE_D, modifiers, "d");
        input.apply_key_down(KEYCODE_LEFT, modifiers, "");
        input.clear_transients();

        assert!(input.snapshot.key_down(HostKey::D));
        assert!(input.snapshot.key_down(HostKey::Left));
        input.apply_key_up(KEYCODE_D, modifiers);
        assert!(!input.snapshot.key_down(HostKey::D));
        assert!(input.snapshot.key_down(HostKey::Left));
    }

    #[test]
    fn input_state_reports_t_as_pressed_then_held_until_key_up() {
        let mut input = InputState::default();
        let modifiers = ui_core::Modifiers::default();

        input.apply_key_down(KEYCODE_T, modifiers, "t");
        assert!(input.snapshot.key_pressed(HostKey::T));
        assert!(input.snapshot.key_down(HostKey::T));

        input.clear_transients();
        assert!(!input.snapshot.key_pressed(HostKey::T));
        assert!(input.snapshot.key_down(HostKey::T));

        input.apply_key_up(KEYCODE_T, modifiers);
        assert!(!input.snapshot.key_down(HostKey::T));
    }

    #[test]
    fn input_state_discards_held_and_queued_keyboard_input_on_focus_loss() {
        let mut input = InputState::default();
        let modifiers = ui_core::Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
            meta: false,
        };

        input.apply_key_down(KEYCODE_D, modifiers, "d");
        input.apply_key_down(KEYCODE_LEFT, modifiers, "");
        input.clear_keyboard_state();

        assert!(!input.snapshot.key_down(HostKey::D));
        assert!(!input.snapshot.key_down(HostKey::Left));
        assert!(input.snapshot.key_events.is_empty());
        assert!(input.snapshot.typed_text.is_empty());
        assert_eq!(input.snapshot.modifiers, ui_core::Modifiers::default());
    }
}
