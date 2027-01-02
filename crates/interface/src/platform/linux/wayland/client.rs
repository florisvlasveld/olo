mod tablet;

use anyhow::Context as _;
use std::{
    cell::{RefCell, RefMut},
    hash::Hash,
    os::fd::{AsRawFd, BorrowedFd},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use crate::util::ResultExt;
use calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use calloop_wayland_source::WaylandSource;
use filedescriptor::Pipe;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use wayland_backend::client::{ObjectId, WaylandError};
use wayland_backend::protocol::WEnum;
use wayland_client::event_created_child;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_pointer::AxisSource;
use wayland_client::protocol::{wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_output, wl_region};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::ext::session_lock::v1::client::{ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1};
use wayland_protocols::wp::cursor_shape::v1::client::{wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1};
use wayland_protocols::wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1};
use wayland_protocols::wp::idle_inhibit::zv1::client::{zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;
use wayland_protocols::wp::pointer_gestures::zv1::client::{zwp_pointer_gesture_pinch_v1, zwp_pointer_gesture_swipe_v1, zwp_pointer_gestures_v1};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{ContentHint, ContentPurpose};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1};
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1, xdg_wm_dialog_v1};
use wayland_protocols::xdg::foreign::zv2::client::{zxdg_exported_v2, zxdg_exporter_v2, zxdg_imported_v2, zxdg_importer_v2};
use wayland_protocols::xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1;
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_plasma::blur::client::{org_kde_kwin_blur, org_kde_kwin_blur_manager};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb::ffi::XKB_KEYMAP_FORMAT_TEXT_V1;
use xkbcommon::xkb::{self, KEYMAP_COMPILE_NO_FLAGS, Keycode};

use olo_protocol::letters;

use super::{
    display::WaylandDisplay,
    window::{ImeInput, WaylandWindowStatePtr},
};

use crate::platform::{PlatformWindow, blade::BladeContext, local_uri_paths};
use crate::{
    Bounds, Capslock, CursorStyle, DOUBLE_CLICK_INTERVAL, DevicePixels, DisplayId, FileDropEvent, ForegroundExecutor, KeyDownEvent, KeyUpEvent, Keystroke, LinuxCommon, LinuxKeyboardLayout, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, Pixels, PlatformDisplay, PlatformInput, PlatformKeyboardLayout, Point,
    SCROLL_LINES, ScrollDelta, ScrollWheelEvent, Size, TouchPhase, WindowId, WindowParams, point, px, size,
};
use crate::{
    SharedString,
    platform::WHEEL_NOTCH,
    platform::linux::{
        LinuxClient, get_xkb_compose_state, is_within_click_distance,
        layout::{self, MIN_KEYCODE},
        read_fd,
        wayland::{
            clipboard::{Clipboard, DataOffer, FILE_LIST_MIME_TYPE, TEXT_MIME_TYPES},
            cursor::Cursor,
            serial::{SerialKind, SerialTracker},
            window::WaylandWindow,
        },
    },
};

const UNKNOWN_KEYBOARD_LAYOUT_NAME: SharedString = SharedString::new_static("unknown");

#[derive(Clone)]
pub struct Globals {
    pub qh: QueueHandle<WaylandClientStatePtr>,
    pub(super) registry: Rc<GlobalList>,
    pub activation: Option<xdg_activation_v1::XdgActivationV1>,
    pub compositor: wl_compositor::WlCompositor,
    pub cursor_shape_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    pub data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub wm_base: xdg_wm_base::XdgWmBase,
    pub shm: wl_shm::WlShm,
    pub seat: wl_seat::WlSeat,
    pub viewporter: Option<wp_viewporter::WpViewporter>,
    pub fractional_scale_manager: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    /// Olo: tags for windows (`floating`, `under-pointer`), which
    /// app_server places and tiles by.
    pub toplevel_tags: Option<xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1>,
    /// Olo: locking the session (the lock screen).
    pub session_lock_manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    /// Olo: dialogs (alerts, panels): never tabs, modal or not.
    pub wm_dialog: Option<xdg_wm_dialog_v1::XdgWmDialogV1>,
    /// Olo: other programs' windows, to open ours over (a portal's
    /// dialogs).
    pub xdg_importer: Option<zxdg_importer_v2::ZxdgImporterV2>,
    /// Olo: ours, for another program's windows to open over (a file
    /// panel's look, `Window::export_handle`).
    pub xdg_exporter: Option<zxdg_exporter_v2::ZxdgExporterV2>,
    /// Olo: surfaces of the desktop's own (Deskbar, notifications).
    pub layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pub text_input_manager: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    /// Olo: keeping the screen awake while a window shows (a video).
    pub idle_inhibit_manager: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,
    /// Olo: for `Window::set_keyboard_capture`.
    pub shortcuts_inhibit_manager: Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    /// Olo: pinches (a touchpad's, a touch screen's as app_server makes
    /// them).
    pub pointer_gestures: Option<zwp_pointer_gestures_v1::ZwpPointerGesturesV1>,
    /// Olo: each display's size in points (a fractional scale's too).
    pub xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    /// Olo: the compositor cancels a copy it refuses (olo-copy-answers-v1,
    /// which only app_server's direct socket has).
    pub answers_copies: bool,
    /// Olo: other programs' pictures shown over a window, in GPU memory
    /// (`Window::place_external`).
    pub subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    pub linux_dmabuf: Option<super::dmabuf::Dmabuf>,
    /// Olo: whether a person sees a window (olo-surface-sight-v1,
    /// `WindowCx::watch_sight`): app_server's direct socket alone has it.
    pub sight: Option<super::sight::OloSurfaceSightManagerV1>,
    /// Olo asks app_server to accent the active frame of a toplevel.
    pub window_style: Option<super::window_style::OloWindowStyleV1>,
    /// Olo: Deskbar's Close All as one request (olo-close-group-v1,
    /// `on_close_all_requested`). Bound, it tells app_server this program
    /// takes one; only app_server's direct socket has it. Nothing is asked
    /// of it: its events are the whole of it.
    #[allow(dead_code)]
    pub close_group: Option<super::close_group::OloCloseGroupManagerV1>,
    /// Olo: windows raised as one act (olo-raise-group-v1,
    /// `crate::RaiseGroup`); only app_server's direct socket has it.
    pub raise_group: Option<super::raise_group::OloRaiseGroupManagerV1>,
    _key_cancel: Option<key_cancel::OloKeyCancelV1>,
    _pointer_entry: Option<pointer_entry::OloPointerEntryV1>,
    /// Olo: asked before the session ends (olo-session-end-v1,
    /// `on_session_ending`). Bound, it tells app_server this program
    /// answers; only app_server's direct socket has it.
    pub session_end: Option<super::session_end::OloSessionEndManagerV1>,
    pub executor: ForegroundExecutor,
}

impl Globals {
    fn new(globals: GlobalList, executor: ForegroundExecutor, qh: QueueHandle<WaylandClientStatePtr>, seat: wl_seat::WlSeat) -> Self {
        Globals {
            activation: globals.bind(&qh, 1..=1, ()).ok(),
            compositor: globals.bind(&qh, wl_surface::REQ_SET_BUFFER_SCALE_SINCE..=wl_surface::EVT_PREFERRED_BUFFER_SCALE_SINCE, ()).unwrap(),
            cursor_shape_manager: globals.bind(&qh, 1..=1, ()).ok(),
            data_device_manager: globals.bind(&qh, WL_DATA_DEVICE_MANAGER_VERSION..=WL_DATA_DEVICE_MANAGER_VERSION, ()).ok(),
            shm: globals.bind(&qh, 1..=1, ()).unwrap(),
            seat,
            // (6: a window out of sight is told so, `suspended`.)
            wm_base: globals.bind(&qh, 2..=6, ()).unwrap(),
            viewporter: globals.bind(&qh, 1..=1, ()).ok(),
            fractional_scale_manager: globals.bind(&qh, 1..=1, ()).ok(),
            decoration_manager: globals.bind(&qh, 1..=1, ()).ok(),
            toplevel_tags: globals.bind(&qh, 1..=1, ()).ok(),
            layer_shell: globals.bind(&qh, 1..=4, ()).ok(),
            wm_dialog: globals.bind(&qh, 1..=1, ()).ok(),
            xdg_importer: globals.bind(&qh, 1..=1, ()).ok(),
            xdg_exporter: globals.bind(&qh, 1..=1, ()).ok(),
            session_lock_manager: globals.bind(&qh, 1..=1, ()).ok(),
            text_input_manager: globals.bind(&qh, 1..=1, ()).ok(),
            idle_inhibit_manager: globals.bind(&qh, 1..=1, ()).ok(),
            shortcuts_inhibit_manager: globals.bind(&qh, 1..=1, ()).ok(),
            pointer_gestures: globals.bind(&qh, 1..=3, ()).ok(),
            xdg_output_manager: globals.bind(&qh, 3..=3, ()).ok(),
            answers_copies: globals.contents().with_list(|list| list.iter().any(|g| g.interface == "olo_copy_answers_v1")),
            subcompositor: globals.bind(&qh, 1..=1, ()).ok(),
            linux_dmabuf: super::dmabuf::Dmabuf::bind(&globals, &qh),
            sight: globals.bind(&qh, 1..=1, ()).ok(),
            window_style: globals.bind(&qh, 1..=1, ()).ok(),
            close_group: globals.bind(&qh, 1..=1, ()).ok(),
            raise_group: globals.bind(&qh, 1..=1, ()).ok(),
            _key_cancel: globals.bind(&qh, 1..=2, ()).ok(),
            _pointer_entry: globals.bind(&qh, 1..=1, ()).ok(),
            session_end: globals.bind(&qh, 1..=1, ()).ok(),
            registry: Rc::new(globals),
            executor,
            qh,
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct InProgressOutput {
    name: Option<String>,
    scale: Option<i32>,
    position: Option<Point<DevicePixels>>,
    size: Option<Size<DevicePixels>>,
    physical_mm: Size<i32>,
    subpixel: Option<wl_output::Subpixel>,
    transform: Option<wl_output::Transform>,
    refresh_mhz: i32,
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    /// Olo: when this connection first heard of it ([`Output::arrival`]).
    arrival: u64,
}

/// Olo: the next display's [`Output::arrival`].
static NEXT_ARRIVAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl InProgressOutput {
    /// A display just offered, numbered as it arrives.
    fn arrived() -> Self {
        InProgressOutput { arrival: NEXT_ARRIVAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed), ..Self::default() }
    }

    fn complete(&self) -> Option<Output> {
        if let Some((position, size)) = self.position.zip(self.size) {
            let scale = self.scale.unwrap_or(1);
            Some(Output {
                name: self.name.clone(),
                scale,
                bounds: Bounds::new(position, size),
                physical_mm: self.physical_mm,
                subpixel: self.subpixel,
                transform: self.transform,
                refresh_mhz: self.refresh_mhz,
                logical: self.logical_position.zip(self.logical_size).map(|((x, y), (w, h))| [x, y, w, h]),
                arrival: self.arrival,
            })
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct Output {
    pub name: Option<String>,
    pub scale: i32,
    pub bounds: Bounds<DevicePixels>,
    /// Olo: its size in millimetres (0 if unknown), its colour stripes'
    /// order (as app_server knows or guesses it) and its rotation: what
    /// a window's text is drawn for.
    pub physical_mm: Size<i32>,
    pub subpixel: Option<wl_output::Subpixel>,
    pub transform: Option<wl_output::Transform>,
    /// Olo: its refresh rate in millihertz (0 if unknown): how long a
    /// frame shows, for easing a wheel's notches in.
    pub refresh_mhz: i32,
    /// Olo: where it is and how big, in points (x, y, width, height),
    /// as xdg-output says: at a fractional scale, not its mode over the
    /// whole number wl_output gives.
    pub logical: Option<[i32; 4]>,
    /// Olo: a number given as this connection first heard of it, never
    /// given again: a display unplugged and plugged back in is a new one,
    /// whatever its name.
    pub arrival: u64,
}

impl Output {
    /// Where it is and how big, in points.
    pub fn bounds_in_points(&self) -> Bounds<Pixels> {
        match self.logical {
            Some([x, y, w, h]) => Bounds::new(point(px(x as f32), px(y as f32)), size(px(w as f32), px(h as f32))),
            None => self.bounds.to_pixels(self.scale as f32),
        }
    }
}

impl Output {
    /// How text is best drawn on it, as Olo decides for every display
    /// (`olo_protocol::panels::text_mode`: Preferences ▸ Display shows the
    /// same choice and why), unless the person chose otherwise
    /// (`crate::set_display_text_rendering`). `OLO_TEXT_RENDERING`
    /// (`hinted`, `unhinted`, `rgb`, `bgr`) says otherwise, for tests.
    pub fn text_rendering(&self, lcd_possible: bool, surface_scale: f32) -> crate::TextRendering {
        use crate::{SubpixelLayout, TextRendering};
        use olo_protocol::panels::{self, Subpixel, TextMode};
        let chosen = std::env::var("OLO_TEXT_RENDERING")
            .ok()
            .and_then(|forced| match forced.as_str() {
                "hinted" => Some(TextRendering::Hinted),
                "unhinted" => Some(TextRendering::Unhinted),
                "rgb" => Some(TextRendering::Subpixel(SubpixelLayout::Rgb)),
                "bgr" => Some(TextRendering::Subpixel(SubpixelLayout::Bgr)),
                _ => None,
            })
            .or_else(|| self.name.as_deref().and_then(crate::text_system::display_text_rendering));
        let rendering = chosen.unwrap_or_else(|| {
            let (rotation, mirrored) = match self.transform {
                Some(wl_output::Transform::_90) => (90, false),
                Some(wl_output::Transform::_180) => (180, false),
                Some(wl_output::Transform::_270) => (270, false),
                Some(wl_output::Transform::Flipped) => (0, true),
                Some(wl_output::Transform::Flipped90) => (90, true),
                Some(wl_output::Transform::Flipped180) => (180, true),
                Some(wl_output::Transform::Flipped270) => (270, true),
                _ => (0, false),
            };
            // (Mirrored across, a display's stripes run the other way.)
            let subpixel = match (self.subpixel, mirrored) {
                (Some(wl_output::Subpixel::HorizontalRgb), false) => Subpixel::Rgb,
                (Some(wl_output::Subpixel::HorizontalRgb), true) => Subpixel::Bgr,
                (Some(wl_output::Subpixel::HorizontalBgr), false) => Subpixel::Bgr,
                (Some(wl_output::Subpixel::HorizontalBgr), true) => Subpixel::Rgb,
                (Some(wl_output::Subpixel::VerticalRgb), _) => Subpixel::VerticalRgb,
                (Some(wl_output::Subpixel::VerticalBgr), _) => Subpixel::VerticalBgr,
                (Some(wl_output::Subpixel::None), _) => Subpixel::None,
                _ => Subpixel::Unknown,
            };
            let ppi = panels::ppi(self.bounds.size.width.0, self.physical_mm.width);
            // Without physical dimensions the policy uses the actual
            // surface scale. wl_output rounds 1.25, 1.5 and 1.75 up to 2.
            match panels::text_mode(ppi, f64::from(surface_scale), subpixel, rotation).0 {
                TextMode::Hinted | TextMode::Auto => TextRendering::Hinted,
                TextMode::Unhinted => TextRendering::Unhinted,
                TextMode::Subpixel(Subpixel::Bgr) => TextRendering::Subpixel(SubpixelLayout::Bgr),
                TextMode::Subpixel(_) => TextRendering::Subpixel(SubpixelLayout::Rgb),
            }
        });
        match rendering {
            TextRendering::Subpixel(_) if !lcd_possible => TextRendering::Hinted,
            rendering => rendering,
        }
    }
}

/// Wayland sends one edit in several events. A commit can finish one
/// composition and start another in the same batch.
#[derive(Default)]
struct PendingIme {
    marked: Option<String>,
    commit: Option<String>,
    remove: (u32, u32),
}

impl PendingIme {
    fn deliver(self, window: &WaylandWindowStatePtr, was_composing: bool) {
        if self.remove != (0, 0) {
            // The deletion and commit form one replacement. If focus changed
            // and the field no longer offers text, discard both.
            if let Some(context) = window.ime_surrounding() {
                if was_composing {
                    window.handle_ime(ImeInput::DeleteText);
                }
                window.handle_ime(ImeInput::ReplaceSurrounding {
                    text: self.commit.unwrap_or_default(),
                    before: self.remove.0 as usize,
                    after: self.remove.1 as usize,
                    context: std::sync::Arc::downgrade(&context),
                });
            }
        } else if let Some(text) = self.commit {
            // Some input methods also handle ordinary letter keys. Keep
            // those available to shortcuts outside a composition.
            if text.len() == 1 && !was_composing && self.marked.is_none() {
                window.handle_input(PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: Keystroke { modifiers: Modifiers::default(), key: text.clone(), key_char: Some(text), names: None, composing: false },
                    is_held: false,
                }));
            } else {
                window.handle_ime(ImeInput::InsertText(text));
            }
        } else if was_composing && self.marked.is_none() {
            window.handle_ime(ImeInput::DeleteText);
        }
        if let Some(text) = self.marked {
            window.handle_ime(ImeInput::SetMarkedText(text));
        }
    }
}

pub(crate) struct WaylandClientState {
    serial_tracker: SerialTracker,
    pub(super) globals: Globals,
    /// Olo: the session's lock while this app holds it, and the
    /// connection (to send its end at once).
    session_lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    connection: Connection,
    /// Olo: the compositor's connection is gone (told once).
    lost: bool,
    /// Olo: made with the first window (an agent with none, the polkit
    /// agent's resident self, holds no GPU device: no driver threads, a
    /// third of the memory).
    gpu_context: Option<BladeContext>,
    /// Olo: the context being made on a thread of its own since the
    /// client started (`BladeContext::ahead`), for the first window.
    gpu_context_ahead: Option<std::thread::JoinHandle<anyhow::Result<BladeContext>>>,
    wl_seat: wl_seat::WlSeat, // TODO: Multi seat support
    wl_pointer: Option<wl_pointer::WlPointer>,
    /// Olo: the pointer's pinches, and the last scale one said.
    pinch: Option<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1>,
    pinch_scale: f32,
    /// Olo: the pointer's swipes (a touchpad's three fingers or more),
    /// and the one going on: its fingers, and how far it has gone.
    swipe: Option<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1>,
    swiped: (u32, f64, f64),
    wl_keyboard: Option<wl_keyboard::WlKeyboard>,
    cursor_shape_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    data_device: Option<wl_data_device::WlDataDevice>,
    text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    /// Olo: the compositor offers an input method to the window with the
    /// keyboard (text-input's `enter`), and what the text-input is turned
    /// on for now (None: off): it is on only while a text field there has
    /// the keyboard (`settle_ime`).
    ime_on: Option<crate::TextPurpose>,
    pre_edit_text: Option<String>,
    ime_surface: Option<ObjectId>,
    pending_ime: PendingIme,
    composing: bool,
    // Surface to Window mapping
    windows: FxHashMap<ObjectId, WaylandWindowStatePtr>,
    /// Olo: the windows of a Close All heard so far, until its `close`
    /// (olo-close-group-v1).
    close_group: Vec<WindowId>,
    /// Olo: the groups of windows being raised as one act, by the app's
    /// number for each (`crate::RaiseGroup`), until each is done.
    raise_groups: FxHashMap<u64, RaiseGroupMade>,
    // Output to scale mapping
    outputs: FxHashMap<ObjectId, Output>,
    /// Olo: the outputs themselves, for a layer surface to sit on one.
    wl_outputs: FxHashMap<ObjectId, wl_output::WlOutput>,
    in_progress_outputs: FxHashMap<ObjectId, InProgressOutput>,
    /// Olo: each output by its registry name, to forget it when the
    /// compositor removes it (a display unplugged).
    output_globals: FxHashMap<u32, ObjectId>,
    /// Olo: each output's xdg_output (its size in points), destroyed with
    /// it when the compositor removes it.
    xdg_outputs: FxHashMap<ObjectId, zxdg_output_v1::ZxdgOutputV1>,
    keyboard_layout: LinuxKeyboardLayout,
    keymap_state: Option<xkb::State>,
    compose_state: Option<xkb::compose::State>,
    drag: DragState,
    /// Olo: a drag out of one of our windows, while it lasts.
    drag_out: Option<DragOut>,
    click: ClickState,
    repeat: KeyRepeat,
    pub modifiers: Modifiers,
    pens: FxHashMap<ObjectId, tablet::Pen>,
    pub capslock: Capslock,
    axis_source: AxisSource,
    /// Olo: what the scroll going on comes from (fingers, their glide).
    scroll_kind: crate::ScrollKind,
    pub mouse_location: Option<Point<Pixels>>,
    /// Only a matching wl_pointer.enter can arm the guard. A compositor
    /// without this event accepts a click as soon as the window opens.
    stationary_entry: Option<(ObjectId, u32)>,
    continuous_scroll_delta: Option<Point<Pixels>>,
    /// A wheel's notches this pointer frame.
    discrete_scroll_delta: Option<Point<f32>>,
    vertical_modifier: f32,
    horizontal_modifier: f32,
    scroll_event_received: bool,
    /// Olo: the fingers (or the glide after them) stopped this frame.
    scroll_stopped: bool,
    /// Olo: fingers on the touchpad (or a glide) between a first move
    /// and a stop: their scrolls are one gesture.
    scrolling: bool,
    enter_token: Option<()>,
    button_pressed: Option<MouseButton>,
    mouse_focused_window: Option<WaylandWindowStatePtr>,
    keyboard_focused_window: Option<WaylandWindowStatePtr>,
    alt_keys: crate::platform::AltKeys,
    /// Left and right Control. XKB combines them into one modifier.
    controls: [bool; 2],
    /// Serial, key and the Control and Shift states before translation.
    terminal_command: Option<(u32, u32, bool, bool)>,
    loop_handle: LoopHandle<'static, WaylandClientStatePtr>,
    cursor_style: Option<CursorStyle>,
    clipboard: Clipboard,
    data_offers: Vec<DataOffer<WlDataOffer>>,
    /// Olo: what each drag's source allows (its offer's source_actions).
    offer_actions: FxHashMap<ObjectId, DndAction>,
    cursor: Cursor,
    /// Olo: tokens asked for with `Window::activation_token`, by request.
    token_requests: FxHashMap<u64, Box<dyn FnOnce(Option<String>)>>,
    next_token_request: u64,
    /// Olo: the `XDG_ACTIVATION_TOKEN` this program was started with,
    /// until its first window uses it.
    startup_token: Option<String>,
    /// Olo: those waiting for a window's exported handle
    /// (`Window::export_handle`), by its surface.
    export_requests: FxHashMap<ObjectId, Vec<Box<dyn FnOnce(Option<String>)>>>,
    event_loop: Option<EventLoop<'static, WaylandClientStatePtr>>,
    command_source: Option<calloop::RegistrationToken>,
    common: LinuxCommon,
    /// Olo: quit while holding the clipboard: running on, windowless,
    /// until something else is copied (or ours is taken off).
    lingering: bool,
    /// Olo: the act that asked last whether the session may end, until it
    /// stops (olo-session-end-v1).
    session_end_asked: Option<u32>,
    /// Olo: the program has quit (`session_end_quit`): it agrees to
    /// whatever act asks.
    session_end_quit: bool,
    /// Olo: the program let go of the session's end, and app_server
    /// hasn't said yet that it has read that (`session_end_let_go`).
    session_end_unread: bool,
    /// Clipboard writes accepted before the source was cancelled.
    pastes: usize,
    /// Quit waits for app_server's reply and those writes to finish.
    stop_timeout: Option<calloop::RegistrationToken>,
    /// Olo: the loop wakes to send the rest of what was asked of
    /// app_server, which a full socket didn't take (`send_all`).
    sending_rest: bool,
}

/// Olo: a drag out of one of our windows (`PlatformWindow::start_drag`):
/// its source, data, the action the place under it would take, the
/// surface showing its picture (with the buffer and pool behind it), and
/// who to tell when it's over.
struct DragOut {
    source: wl_data_source::WlDataSource,
    types: Vec<(String, std::sync::Arc<[u8]>)>,
    /// What it lets a drop do.
    allowed: DndAction,
    action: Option<crate::DragAction>,
    icon: Option<(wl_surface::WlSurface, wl_buffer::WlBuffer, wl_shm_pool::WlShmPool)>,
    done: Option<futures::channel::oneshot::Sender<Option<crate::DragAction>>>,
}

pub struct DragState {
    data_offer: Option<wl_data_offer::WlDataOffer>,
    window: Option<WaylandWindowStatePtr>,
    position: Point<Pixels>,
    /// The view or file receiver under the pointer has to accept the drag.
    types: Vec<String>,
    selected_action: Option<crate::DragAction>,
    serial: u32,
    from_us: bool,
    accept: Option<crate::platform::DropTarget>,
}

/// Olo: a surface showing a drag's picture, from shared memory: the
/// surface, its buffer and the pool (kept until the drag is over).
fn drag_icon(globals: &Globals, image: &crate::DragImage) -> Option<(wl_surface::WlSurface, wl_buffer::WlBuffer, wl_shm_pool::WlShmPool)> {
    use std::{
        io::Write as _,
        os::fd::{AsFd as _, FromRawFd as _, OwnedFd},
    };
    let (w, h) = (image.width as usize, image.height as usize);
    if w == 0 || h == 0 || image.rgba.len() < w * h * 4 {
        return None;
    }
    // SAFETY: a new anonymous file, owned from here.
    let fd = unsafe {
        let fd = libc::memfd_create(c"olo-drag-icon".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return None;
        }
        OwnedFd::from_raw_fd(fd)
    };
    // Premultiplied BGRA in memory, as ARGB8888 is.
    let bgra: Vec<u8> = image.rgba[..w * h * 4].as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
    let mut file = std::fs::File::from(fd);
    file.write_all(&bgra).ok()?;
    let size = (w * h * 4) as i32;
    let pool = globals.shm.create_pool(file.as_fd(), size, &globals.qh, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888, &globals.qh, ());
    let surface = globals.compositor.create_surface(&globals.qh, ());
    surface.set_buffer_scale(image.scale.max(1) as i32);
    // The pointer's place on it: the picture is drawn up and left of it.
    let (dx, dy) = (-(f32::from(image.hotspot.x).round() as i32), -(f32::from(image.hotspot.y).round() as i32));
    if surface.version() >= 5 {
        surface.attach(Some(&buffer), 0, 0);
        surface.offset(dx, dy);
    } else {
        surface.attach(Some(&buffer), dx, dy);
    }
    surface.damage_buffer(0, 0, w as i32, h as i32);
    surface.commit();
    Some((surface, buffer, pool))
}

pub struct ClickState {
    last_mouse_button: Option<MouseButton>,
    last_click: Instant,
    last_location: Point<Pixels>,
    current_count: usize,
}

pub(crate) struct KeyRepeat {
    /// Repeats a second by this client's own timer; 0 where the
    /// compositor makes them (wl_keyboard version 10: key events in the
    /// "repeated" state), or none are wanted.
    characters_per_second: u32,
    delay: Duration,
    current_id: u64,
    current_keycode: Option<crate::platform::PhysicalKey>,
    /// What the key held down types, as its press made it (a composed
    /// character and all): what a repeat of it types again.
    current_keystroke: Option<Keystroke>,
}

/// Olo: the window a new window opened with `params` names as its
/// parent: the window it was opened from, where that is a window that
/// can be a parent; else (a menu's or a layer's own alert has none such,
/// and an app's alert opened on its own) the one with the keyboard, as
/// before. None at all for one that asked for none (an alert of an act
/// whose window has gone), nor for one that closes with its parent
/// opened from a window that has gone: it doesn't take another.
fn parent_window<'a>(state: &'a WaylandClientState, params: &WindowParams) -> Option<&'a WaylandWindowStatePtr> {
    if params.no_parent {
        return None;
    }
    let opened_from = params.opener.and_then(|opener| state.windows.values().find(|w| w.handle() == opener)).filter(|w| w.toplevel().is_some());
    let keyboard = || state.keyboard_focused_window.as_ref().filter(|w| w.toplevel().is_some());
    opened_from.or_else(|| if params.independent || params.closes_with_parent && params.opener.is_some() { None } else { keyboard() })
}

/// This struct is required to conform to Rust's orphan rules, so we can dispatch on the state but hand the
/// window to the kit.
#[derive(Clone)]
pub struct WaylandClientStatePtr(Weak<RefCell<WaylandClientState>>);

/// Olo: a window's place in a group raised as one act, settled as
/// `open_window` returns: once its toplevel is made (the group's `done`
/// must come after it), or once its making has failed.
struct SettleOnReturn<'a>(&'a RefCell<WaylandClientState>, Option<crate::raise::RaiseAt>);

impl Drop for SettleOnReturn<'_> {
    fn drop(&mut self) {
        if let Some(at) = self.1 {
            let mut state = self.0.borrow_mut();
            state.raise_group_settled(at);
            let _ = state.connection.flush();
        }
    }
}

/// Olo: a group of windows being raised as one act (olo-raise-group-v1),
/// until it is done.
struct RaiseGroupMade {
    group: super::raise_group::OloRaiseGroupV1,
    /// The places taken by a window or given up.
    settled: FxHashSet<u32>,
    /// How many places it has, once the app has said.
    count: Option<u32>,
}

impl WaylandClientState {
    /// Olo: the program has quit: it agrees to the act that asked last.
    fn session_end_agree(&mut self) {
        if let (Some(manager), Some(serial)) = (&self.globals.session_end, self.session_end_asked.take()) {
            super::session_end::answer(manager, serial, crate::SessionEndAnswer::Agreed);
            self.send_all();
        }
    }

    /// Olo: sends app_server what was asked of it. What a full socket
    /// doesn't take goes as soon as there's room: the loop wakes only for
    /// what comes in, and would sleep with it unsent. Whether the
    /// connection is still there.
    fn send_all(&mut self) -> bool {
        match self.connection.flush() {
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            sent => return sent.is_ok(),
        }
        if !self.sending_rest {
            // (A descriptor of its own: the loop has the connection's
            // already, and epoll takes each only once.)
            let socket = std::os::fd::AsFd::as_fd(&self.connection).try_clone_to_owned();
            let watched = socket.is_ok_and(|socket| {
                let room = Generic::new(socket, Interest::WRITE, Mode::Level);
                let send = |this: &mut WaylandClientStatePtr| if this.get_client().borrow_mut().flush_rest() { PostAction::Continue } else { PostAction::Remove };
                self.loop_handle.insert_source(room, move |_, _, this| Ok(send(this))).is_ok()
            });
            // (The socket can't be watched, as in a program with as many
            // files open as it may have: a timer needs none.)
            self.sending_rest = watched || {
                let again = Duration::from_millis(20);
                let send = move |this: &mut WaylandClientStatePtr| if this.get_client().borrow_mut().flush_rest() { TimeoutAction::ToDuration(again) } else { TimeoutAction::Drop };
                self.loop_handle.insert_source(Timer::from_duration(again), move |_, _, this| send(this)).is_ok()
            };
        }
        true
    }

    /// Olo: sends what a full socket didn't take. Whether some of it is
    /// still unsent.
    fn flush_rest(&mut self) -> bool {
        let sent = self.connection.flush();
        if matches!(&sent, Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock) {
            return true;
        }
        self.sending_rest = false;
        if sent.is_err() {
            // (No answer comes from a connection that has gone.)
            self.session_end_unread = false;
            self.stop_if_ready();
        }
        false
    }

    /// Olo: the program has nothing left to run for: the loop ends, but
    /// only once app_server has read that the program let go of the
    /// session's end. libwayland's server reads nothing more from a
    /// program that has hung up, so one gone before that would look as if
    /// it had crashed while it was being asked, and app_server would
    /// cancel the log out. A paste may also have been accepted in the
    /// same turn that ended our selection. Both waits share one deadline
    /// so a reader that stops draining its pipe cannot hold up Quit.
    fn stop_once_read(&mut self) {
        if self.stop_timeout.is_some() {
            return;
        }
        if self.session_end_unread || self.pastes != 0 {
            self.stop_timeout = self.loop_handle
                .insert_source(Timer::from_duration(crate::app::quit_limit()), |_, _, this| {
                    this.get_client().borrow().common.signal.stop();
                    TimeoutAction::Drop
                })
                .ok();
        }
        if self.stop_timeout.is_none() {
            self.common.signal.stop();
        }
    }

    fn stop_if_ready(&self) {
        if self.stop_timeout.is_some() && !self.session_end_unread && self.pastes == 0 {
            self.common.signal.stop();
        }
    }

    /// Olo: the group the app's `group` stands for, made at its first
    /// window, told its order among the app's groups (the order they were
    /// made in, whatever order they reach app_server); none without
    /// app_server's protocol.
    fn raise_group(&mut self, group: u64) -> Option<&mut RaiseGroupMade> {
        let manager = self.globals.raise_group.clone()?;
        let qh = self.globals.qh.clone();
        let order = crate::raise::RaiseAt { group, place: 0 }.order();
        Some(self.raise_groups.entry(group).or_insert_with(|| RaiseGroupMade { group: manager.get_raise_group(order, &qh, ()), settled: FxHashSet::default(), count: None }))
    }

    /// Olo: what the group of place `at` kept before any of its places
    /// reached here: its places given up, and its count.
    pub(crate) fn raise_group_told(&mut self, at: crate::raise::RaiseAt, told: crate::raise::Told) {
        for place in told.skipped {
            self.raise_group_settled(crate::raise::RaiseAt { group: at.group, place });
        }
        if let Some(count) = told.count {
            self.raise_group_count(at.group, count);
        }
    }

    /// Olo: place `at` taken by an open window, its surface added now.
    /// False without the protocol: then nothing raises it together.
    pub(super) fn raise_group_add(&mut self, at: crate::raise::RaiseAt, surface: &wl_surface::WlSurface) -> bool {
        let added = self.raise_group_add_unsettled(at, surface);
        if added {
            self.raise_group_settled(at);
        }
        added
    }

    /// Olo: [`Self::raise_group_add`] without settling the place: the
    /// caller settles it after what has to reach app_server before the
    /// group can be done (`RaiseGroup::add_chain_over`).
    pub(super) fn raise_group_add_unsettled(&mut self, at: crate::raise::RaiseAt, surface: &wl_surface::WlSurface) -> bool {
        let Some(made) = self.raise_group(at.group) else { return false };
        made.group.add(surface, at.place);
        true
    }

    /// Olo: place `at` settled: its window added (made, or open), or the
    /// place given up (its window closed, failed to open or isn't shown,
    /// or the place was dropped). Each place is settled once
    /// (`RaisePlace::take`).
    pub(crate) fn raise_group_settled(&mut self, at: crate::raise::RaiseAt) {
        if let Some(made) = self.raise_group(at.group) {
            made.settled.insert(at.place);
            self.raise_group_settle(at.group);
        }
    }

    /// Olo: the group has `count` places.
    pub(crate) fn raise_group_count(&mut self, group: u64, count: u32) {
        if let Some(made) = self.raise_group(group) {
            made.count = Some(count);
            self.raise_group_settle(group);
        }
    }

    /// Olo: a group whose every place is taken or given up is done (each
    /// new window's toplevel made by then: settled after it is) and let
    /// go.
    fn raise_group_settle(&mut self, group: u64) {
        let done = self.raise_groups.get(&group).is_some_and(|m| m.count.is_some_and(|c| m.settled.len() >= c as usize));
        if done && let Some(made) = self.raise_groups.remove(&group) {
            made.group.done();
            made.group.destroy();
        }
    }
}

impl WaylandClientStatePtr {
    /// Olo: the popups open over `parent` (a menu's submenus) taken down
    /// first, before it is: only the topmost popup may be destroyed.
    pub fn withdraw_popups_over(&self, parent: &xdg_surface::XdgSurface) {
        let Some(client) = self.0.upgrade() else {
            return;
        };
        let over: Vec<WaylandWindowStatePtr> = match client.try_borrow() {
            Ok(state) => state.windows.values().filter(|w| w.is_popup_over(parent)).cloned().collect(),
            Err(_) => return,
        };
        for w in over {
            w.withdraw_popup(self);
        }
    }

    /// Olo: before a menu opens over `parent`: our menus showing anywhere
    /// but along `parent`'s own chain (`parent`, the menu it opened over,
    /// …) go first. xdg-shell lets a grabbing popup open only on the
    /// topmost one, and the compositor ends the connection of a program
    /// that breaks that; an app that forgot a menu it had open (Olo's
    /// menu bar, switching menus, 2026-11-01) loses that menu, not its
    /// windows. Each goes now from the screen, its window as the loop
    /// next turns.
    pub fn withdraw_stray_menus(&self, parent: &xdg_surface::XdgSurface) {
        let Some(client) = self.0.upgrade() else {
            return;
        };
        let (windows, executor) = match client.try_borrow() {
            Ok(state) => (state.windows.values().cloned().collect::<Vec<_>>(), state.common.foreground_executor.clone()),
            Err(_) => return,
        };
        let mut chain = vec![parent.clone()];
        while let Some(up) = windows.iter().find(|w| w.xdg_surface().as_ref() == chain.last()).and_then(|w| w.popup_of()) {
            if chain.contains(&up) {
                break;
            }
            chain.push(up);
        }
        for w in windows {
            if !w.is_grabbing_popup() || w.xdg_surface().is_some_and(|x| chain.contains(&x)) {
                continue;
            }
            log::warn!("a menu was still showing where another opened: taking it down first");
            w.withdraw_popup(self);
            executor.spawn(async move { w.close() }).detach();
        }
    }

    pub(super) fn external_window(&self, surface: &ObjectId) -> Option<WaylandWindowStatePtr> {
        self.0.upgrade()?.borrow().windows.get(surface).cloned()
    }

    #[cfg(test)]
    pub(super) fn detached() -> Self {
        Self(Weak::new())
    }

    pub fn get_client(&self) -> Rc<RefCell<WaylandClientState>> {
        self.0.upgrade().expect("The pointer should always be valid when dispatching in wayland")
    }

    /// Olo: one window of the Close All being heard (olo-close-group-v1's
    /// `window`). A surface that is no window of ours now (destroyed as
    /// the request came) is left out.
    pub(super) fn close_group_window(&self, surface: &wl_surface::WlSurface) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        if let Some(window) = get_window(&mut state, &surface.id()) {
            let id = window.handle();
            if !state.close_group.contains(&id) {
                state.close_group.push(id);
            }
        }
    }

    /// Olo: the Close All is whole (`close`): its windows go to the app's
    /// looper together.
    pub(super) fn close_group_close(&self) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let ids = std::mem::take(&mut state.close_group);
        if ids.is_empty() {
            return;
        }
        let Some(mut callback) = state.common.callbacks.close_group.take() else { return };
        drop(state);
        callback(ids);
        client.borrow_mut().common.callbacks.close_group = Some(callback);
    }

    /// Olo: the session is about to end, or no longer is
    /// (olo-session-end-v1): to the app's looper, or agreed to here once
    /// the program has quit.
    pub(super) fn session_end_event(&self, event: crate::SessionEndEvent) {
        let client = self.get_client();
        {
            let mut state = client.borrow_mut();
            state.session_end_asked = match event {
                crate::SessionEndEvent::Ending { serial, .. } => Some(serial),
                crate::SessionEndEvent::Cancelled { .. } => None,
            };
            if state.session_end_quit {
                return state.session_end_agree();
            }
        }
        let Some(mut callback) = client.borrow_mut().common.callbacks.session_end.take() else {
            // (Come as the client connected: kept for the display.)
            client.borrow_mut().common.callbacks.session_end_early.push(event);
            return;
        };
        callback(event);
        client.borrow_mut().common.callbacks.session_end = Some(callback);
    }

    /// Olo: drags `drag` out of `origin` (see `PlatformWindow::start_drag`).
    pub fn start_drag(&self, origin: &wl_surface::WlSurface, drag: crate::OutgoingDrag, done: futures::channel::oneshot::Sender<Option<crate::DragAction>>) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let (Some(manager), Some(device)) = (state.globals.data_device_manager.clone(), state.data_device.clone()) else {
            return;
        };
        if state.drag_out.is_some() || drag.types.is_empty() {
            return;
        }
        let qh = state.globals.qh.clone();
        let source = manager.create_data_source(&qh, ());
        for (mime, _) in &drag.types {
            source.offer(mime.clone());
        }
        let mut actions = DndAction::empty();
        if drag.copy {
            actions |= DndAction::Copy;
        }
        if drag.move_ {
            actions |= DndAction::Move;
        }
        if drag.ask {
            actions |= DndAction::Ask;
        }
        if source.version() >= 3 {
            source.set_actions(if actions.is_empty() { DndAction::Copy } else { actions });
        }
        let icon = drag.icon.as_ref().and_then(|image| drag_icon(&state.globals, image));
        let serial = state.serial_tracker.get(SerialKind::MousePress);
        device.start_drag(Some(&source), origin, icon.as_ref().map(|(surface, ..)| surface), serial);
        state.drag_out = Some(DragOut { source, types: drag.types, allowed: actions, action: None, icon, done: Some(done) });
    }

    /// Olo: where window `surface` takes what's dragged over it (None:
    /// nowhere), told to the compositor (the drop's type and action).
    pub fn set_drop_accept(&self, surface: &ObjectId, accept: Option<crate::platform::DropTarget>) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let ours = state.drag.window.as_ref().is_some_and(|w| w.surface().id() == *surface);
        let Some(offer) = state.drag.data_offer.clone().filter(|_| ours) else {
            return;
        };
        use crate::platform::DropTarget;
        let (mime, action, allow_copy) = match &accept {
            Some(DropTarget::View(a)) => {
                let action = match a.action {
                    crate::DragAction::Copy => DndAction::Copy,
                    crate::DragAction::Move => DndAction::Move,
                    crate::DragAction::Ask => DndAction::Ask,
                };
                (Some(a.mime.clone()), action, a.allow_copy)
            }
            Some(DropTarget::Files(mime)) => (Some(mime.clone()), DndAction::Copy, false),
            None => (None, DndAction::empty(), false),
        };
        offer.accept(state.drag.serial, mime);
        if offer.version() >= 3 {
            let allowed = if allow_copy { action | DndAction::Copy } else { action };
            offer.set_actions(allowed, action);
        }
        state.drag.accept = accept;
    }

    pub fn get_serial(&self, kind: SerialKind) -> u32 {
        self.0.upgrade().unwrap().borrow().serial_tracker.get(kind)
    }

    pub fn latest_press(&self) -> u32 {
        self.get_client().borrow().serial_tracker.latest_press()
    }

    /// The text-input turned on afresh (`settle_ime`).
    pub fn enable_ime(&self) {
        self.settle_ime(true);
    }

    /// Olo: turns the text-input on while the compositor offers an input
    /// method and a text field has the keyboard in the focused window
    /// (`PlatformWindow::set_text_input`), and off otherwise, so keys
    /// elsewhere (a list, a game) reach the window unchanged. When on, it
    /// tells the compositor what the field is for (app_server shows no
    /// accents in a password or terminal field), where its caret is and
    /// the text around it. With `again`, it is enabled afresh even when
    /// already on: for another field, or after an input method's
    /// composition was given up.
    pub(crate) fn settle_ime(&self, again: bool) {
        let client = self.get_client();
        let state = client.borrow();
        let (Some(text_input), window, entered, on) = (state.text_input.clone(), state.keyboard_focused_window.clone(), state.ime_surface.clone(), state.ime_on) else {
            return;
        };
        drop(state);
        let (want, area, around) = match window.filter(|w| entered.as_ref() == Some(&w.surface().id())) {
            Some(w) => (w.text_purpose(), w.get_ime_area(), w.ime_surrounding()),
            None => (None, None, None),
        };
        let Some(purpose) = want else {
            if on.is_some() {
                self.disable_ime();
            }
            return;
        };
        if on == want && !again {
            return;
        }
        {
            let mut state = client.borrow_mut();
            state.pending_ime = PendingIme::default();
            state.composing = false;
            state.ime_on = want;
        }
        let (hint, purpose) = match purpose {
            crate::TextPurpose::Normal => (ContentHint::None, ContentPurpose::Normal),
            crate::TextPurpose::Password => (ContentHint::SensitiveData | ContentHint::HiddenText, ContentPurpose::Password),
            crate::TextPurpose::Terminal => (ContentHint::None, ContentPurpose::Terminal),
        };
        text_input.enable();
        text_input.set_content_type(hint, purpose);
        if let Some(area) = area {
            text_input.set_cursor_rectangle(area.origin.x.0 as i32, area.origin.y.0 as i32, area.size.width.0 as i32, area.size.height.0 as i32);
        }
        if want == Some(crate::TextPurpose::Normal)
            && let Some(c) = around
        {
            text_input.set_surrounding_text(c.text.clone(), c.cursor as i32, c.anchor as i32);
        }
        text_input.commit();
    }

    /// Olo: what takes typing in `window` changed (`set_text_input`): if
    /// it has the keyboard, the text-input settles for it, turned on
    /// afresh for a `field` (another field's state isn't this one's).
    /// Another window's field waits for that window to have the keyboard.
    pub(crate) fn text_field_changed(&self, window: &WaylandWindowStatePtr, field: bool) {
        if self.has_keyboard(window) {
            self.settle_ime(field);
        }
    }

    /// Olo: whether `window` has the keyboard: only its field's caret and
    /// text are the input method's to know.
    fn has_keyboard(&self, window: &WaylandWindowStatePtr) -> bool {
        let client = self.get_client();
        let state = client.borrow();
        state.keyboard_focused_window.as_ref().is_some_and(|w| w.ptr_eq(window)) && state.ime_surface.as_ref() == Some(&window.surface().id())
    }

    /// A shortcut can interrupt either a local dead key or the
    /// compositor's preedit. Ignore a request from a window that
    /// lost the keyboard while this was on its way to the display.
    pub(super) fn stop_ime(&self, window: &WaylandWindowStatePtr) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        if !state.keyboard_focused_window.as_ref().is_some_and(|w| w.ptr_eq(window)) {
            return;
        }
        if let Some(compose) = state.compose_state.as_mut() {
            compose.reset();
        }
        state.pre_edit_text = None;
        if state.ime_on.is_some() && state.ime_surface.as_ref() == Some(&window.surface().id()) {
            drop(state);
            // text-input-v3 resets the composition on a new enable.
            self.disable_ime();
            self.enable_ime();
        }
    }

    pub fn disable_ime(&self) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        state.composing = false;
        state.pending_ime = PendingIme::default();
        state.ime_on = None;
        if let Some(text_input) = &state.text_input {
            text_input.disable();
            text_input.commit();
        }
    }

    pub fn update_ime_position(&self, window: &WaylandWindowStatePtr, bounds: Bounds<Pixels>) {
        if !self.has_keyboard(window) {
            return;
        }
        let client = self.get_client();
        let state = client.borrow();
        if state.ime_on.is_none() || state.pre_edit_text.is_some() {
            return;
        }
        let Some(text_input) = state.text_input.as_ref() else { return };
        text_input.set_cursor_rectangle(bounds.origin.x.0 as i32, bounds.origin.y.0 as i32, bounds.size.width.0 as i32, bounds.size.height.0 as i32);
        text_input.commit();
    }

    pub(super) fn update_ime_surrounding(&self, window: &WaylandWindowStatePtr) {
        if !self.has_keyboard(window) {
            return;
        }
        let client = self.get_client();
        let state = client.borrow();
        if state.ime_on != Some(crate::TextPurpose::Normal) || state.pre_edit_text.is_some() {
            return;
        }
        let Some(text_input) = state.text_input.as_ref() else { return };
        if let Some(c) = window.ime_surrounding() {
            text_input.set_surrounding_text(c.text.clone(), c.cursor as i32, c.anchor as i32);
        } else {
            text_input.set_surrounding_text(String::new(), 0, 0);
        }
        text_input.commit();
    }

    pub fn handle_keyboard_layout_change(&self) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let changed = if let Some(keymap_state) = &state.keymap_state {
            let layout_idx = keymap_state.serialize_layout(xkbcommon::xkb::STATE_LAYOUT_EFFECTIVE);
            let keymap = keymap_state.get_keymap();
            let layout_name = keymap.layout_get_name(layout_idx);
            let letters = letters::Letters::of(layout::typed(&keymap, layout_idx));
            if layout_name != state.keyboard_layout.name() {
                state.keyboard_layout = LinuxKeyboardLayout::new(layout_name.to_string().into());
            }
            letters::set_current(letters)
        } else {
            if UNKNOWN_KEYBOARD_LAYOUT_NAME != state.keyboard_layout.name() {
                state.keyboard_layout = LinuxKeyboardLayout::new(UNKNOWN_KEYBOARD_LAYOUT_NAME);
            }
            false
        };

        if changed && let Some(mut callback) = state.common.callbacks.keyboard_layout_change.take() {
            drop(state);
            callback();
            state = client.borrow_mut();
            state.common.callbacks.keyboard_layout_change = Some(callback);
        }
    }

    pub fn drop_window(&self, surface_id: &ObjectId) {
        let mut client = self.get_client();
        let mut state = client.borrow_mut();
        let closed_window = state.windows.remove(surface_id).unwrap();
        if let Some(window) = state.mouse_focused_window.take()
            && !window.ptr_eq(&closed_window)
        {
            state.mouse_focused_window = Some(window);
        }
        if let Some(window) = state.keyboard_focused_window.take()
            && !window.ptr_eq(&closed_window)
        {
            state.keyboard_focused_window = Some(window);
        } else {
            // Olo: the window that had the keyboard is gone, and with it
            // whatever key was held in it: its release never comes (no
            // surface to tell), so it mustn't go on repeating into the
            // next window to take the keyboard. (Return on one permission
            // dialog pressed Allow on the next, opened within the repeat
            // delay, by itself.)
            state.repeat.current_id += 1;
            state.repeat.current_keycode = None;
            state.alt_keys = Default::default();
            state.controls = [false; 2];
        }
        // (Olo: an app with no windows left decides itself whether it
        // ends: olo-kit quits unless it stays resident, as an agent does.)
    }
}

#[derive(Clone)]
pub struct WaylandClient(Rc<RefCell<WaylandClientState>>);

/// The parts of startup that belong to the app across connections.
/// The Vulkan driver can be waiting for a Wayland reply of its own.
/// Keep its worker for the first window so reconnecting never waits on it.
struct Startup {
    common: LinuxCommon,
    event_loop: EventLoop<'static, WaylandClientStatePtr>,
    gpu_context_ahead: Option<std::thread::JoinHandle<anyhow::Result<BladeContext>>>,
}

impl Drop for WaylandClient {
    fn drop(&mut self) {
        let mut state = self.0.borrow_mut();
        state.windows.clear();

        if let Some(wl_pointer) = &state.wl_pointer {
            wl_pointer.release();
        }
        if let Some(cursor_shape_device) = &state.cursor_shape_device {
            cursor_shape_device.destroy();
        }
        if let Some(data_device) = &state.data_device {
            data_device.release();
        }
        if let Some(text_input) = &state.text_input {
            text_input.destroy();
        }
    }
}

const WL_DATA_DEVICE_MANAGER_VERSION: u32 = 3;

fn wl_seat_version(version: u32) -> u32 {
    // We rely on the wl_pointer.frame event
    const WL_SEAT_MIN_VERSION: u32 = 5;
    // (Version 10: a key event may say "repeated", the compositor's own
    // repeat of a key held down, sent where it told a repeat rate of 0.)
    const WL_SEAT_MAX_VERSION: u32 = 10;

    if version < WL_SEAT_MIN_VERSION {
        panic!("wl_seat below required version: {} < {}", version, WL_SEAT_MIN_VERSION);
    }
    // `OLO_WL_SEAT=9`: an older seat, as a program from before version
    // 10 binds it (it repeats by its own timer): to compare the two
    // (tools/dev/key-repeat-check).
    let most = std::env::var("OLO_WL_SEAT").ok().and_then(|v| v.parse::<u32>().ok()).map_or(WL_SEAT_MAX_VERSION, |v| v.clamp(WL_SEAT_MIN_VERSION, WL_SEAT_MAX_VERSION));

    version.clamp(WL_SEAT_MIN_VERSION, most)
}

fn wl_output_version(version: u32) -> u32 {
    const WL_OUTPUT_MIN_VERSION: u32 = 2;
    const WL_OUTPUT_MAX_VERSION: u32 = 4;

    if version < WL_OUTPUT_MIN_VERSION {
        panic!("wl_output below required version: {} < {}", version, WL_OUTPUT_MIN_VERSION);
    }

    version.clamp(WL_OUTPUT_MIN_VERSION, WL_OUTPUT_MAX_VERSION)
}

impl WaylandClient {
    /// A driver can wait on the Wayland socket while closing a window.
    /// Keep its descriptor valid even if the display ends in the meantime.
    pub(crate) fn disconnect_on_timeout(&self) -> impl FnOnce() + Send + use<> {
        let connection = self.0.borrow().connection.clone();
        move || {
            let socket = std::os::fd::AsFd::as_fd(&connection);
            // SAFETY: the connection owns the live socket. Shutdown wakes
            // any blocked readers without closing or reusing its descriptor.
            unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }

    /// If no window used the context, its startup worker still owns it.
    /// Join that worker before the display reports that it has finished.
    pub(crate) fn take_display_gpu(&self) -> Option<BladeContext> {
        let mut state = self.0.borrow_mut();
        state.gpu_context.take().or_else(|| state.gpu_context_ahead.take()?.join().ok()?.ok())
    }

    /// The callback runs on the same Wayland queue that forwards pointer input.
    pub(crate) fn after_input(&self, reply: std::sync::mpsc::Sender<()>) {
        let state = self.0.borrow();
        state.connection.display().sync(&state.globals.qh, reply);
        let _ = state.connection.flush();
    }

    pub(crate) fn new() -> Self {
        // A program can reconnect to the old app_server as it exits.
        // Wait for both the registry and the display details before the
        // app consumes its saved windows. Tracker used to lose its folders
        // when the display thread ended between those two replies.
        // The lock screen's inherited socket can only be used once.
        let handed = std::env::var_os("WAYLAND_SOCKET").is_some();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut retry = None;
        let mut warned = false;
        loop {
            match Self::start(&mut retry) {
                Ok(client) => return client,
                Err(e) if !handed && Instant::now() < deadline => {
                    if !warned {
                        log::warn!("no compositor yet ({e}), waiting for it");
                        warned = true;
                    }
                    std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
                }
                Err(e) => {
                    log::error!("no compositor to connect to ({e}): ending");
                    eprintln!("{}: no Wayland compositor to show its windows on ({e})", std::env::args().next().unwrap_or_default());
                    if retry.as_ref().and_then(|s| s.gpu_context_ahead.as_ref()).is_some_and(|thread| !thread.is_finished()) {
                        // SAFETY: As in Display::wait_until_ended, skip exit
                        // handlers that could unload the driver under its worker.
                        unsafe { libc::_exit(libc::EXIT_FAILURE) };
                    }
                    std::process::exit(1);
                }
            }
        }
    }

    fn start(retry: &mut Option<Startup>) -> anyhow::Result<Self> {
        let conn = connect()?;
        let (globals, mut event_queue) = registry_queue_init::<WaylandClientStatePtr>(&conn)?;
        let qh = event_queue.handle();

        let mut seat: Option<wl_seat::WlSeat> = None;
        #[allow(clippy::mutable_key_type)]
        let mut in_progress_outputs = FxHashMap::default();
        let mut wl_outputs = Vec::new();
        let mut output_globals = FxHashMap::default();
        globals.contents().with_list(|list| {
            for global in list {
                match &global.interface[..] {
                    "wl_seat" => {
                        seat = Some(globals.registry().bind::<wl_seat::WlSeat, _, _>(global.name, wl_seat_version(global.version), &qh, ()));
                    }
                    "wl_output" => {
                        let output = globals.registry().bind::<wl_output::WlOutput, _, _>(global.name, wl_output_version(global.version), &qh, ());
                        in_progress_outputs.insert(output.id(), InProgressOutput::arrived());
                        output_globals.insert(global.name, output.id());
                        wl_outputs.push(output);
                    }
                    _ => {}
                }
            }
        });

        let Startup { common, event_loop, gpu_context_ahead } = retry.take().unwrap_or_else(|| {
            let event_loop = EventLoop::<WaylandClientStatePtr>::try_new().unwrap();
            let (common, main_receiver) = LinuxCommon::new(event_loop.get_signal());
            let handle = event_loop.handle();
            handle
                .insert_source(main_receiver, {
                    let handle = handle.clone();
                    move |event, _, _: &mut WaylandClientStatePtr| {
                        if let calloop::channel::Event::Msg(runnable) = event {
                            handle.insert_idle(|_| {
                                runnable.run();
                            });
                        }
                    }
                })
                .unwrap();
            Startup {
                common,
                event_loop,
                #[cfg(not(gles))]
                gpu_context_ahead: Some(BladeContext::ahead()),
                // Create EGL on the display thread when the first window opens.
                #[cfg(gles)]
                gpu_context_ahead: None,
            }
        });
        let handle = event_loop.handle();

        let seat = seat.unwrap();
        tablet::bind(&globals, &seat, &qh);
        let globals = Globals::new(globals, common.foreground_executor.clone(), qh.clone(), seat.clone());
        // Olo: each display's size in points, read with the rest below.
        #[allow(clippy::mutable_key_type)]
        let mut xdg_outputs = FxHashMap::default();
        if let Some(manager) = &globals.xdg_output_manager {
            for output in &wl_outputs {
                xdg_outputs.insert(output.id(), manager.get_xdg_output(output, &qh, output.id()));
            }
        }

        let data_device = globals.data_device_manager.as_ref().map(|data_device_manager| data_device_manager.get_data_device(&seat, &qh, ()));

        let cursor = Cursor::new(&conn, &globals, 24);

        // (Olo: no desktop portal watched for the colour scheme and the
        // cursor's theme and size. olo-kit takes the look from app_server,
        // which draws the pointer; the portal's settings over D-Bus kept a
        // thread of the `blocking` pool waking in every app.)

        let state = Rc::new(RefCell::new(WaylandClientState {
            pens: FxHashMap::default(),
            serial_tracker: SerialTracker::new(),
            globals,
            gpu_context: None,
            gpu_context_ahead,
            session_lock: None,
            connection: conn.clone(),
            wl_seat: seat,
            wl_pointer: None,
            pinch: None,
            pinch_scale: 1.0,
            swipe: None,
            swiped: (0, 0.0, 0.0),
            wl_keyboard: None,
            cursor_shape_device: None,
            data_device,
            text_input: None,
            ime_on: None,
            pre_edit_text: None,
            ime_surface: None,
            pending_ime: PendingIme::default(),
            composing: false,
            outputs: FxHashMap::default(),
            wl_outputs: FxHashMap::default(),
            in_progress_outputs,
            output_globals,
            xdg_outputs,
            windows: FxHashMap::default(),
            close_group: Vec::new(),
            raise_groups: FxHashMap::default(),
            common,
            keyboard_layout: LinuxKeyboardLayout::new(UNKNOWN_KEYBOARD_LAYOUT_NAME),
            keymap_state: None,
            compose_state: None,
            drag: DragState { data_offer: None, window: None, position: Point::default(), types: Vec::new(), selected_action: None, serial: 0, from_us: false, accept: None },
            drag_out: None,
            click: ClickState { last_click: Instant::now(), last_mouse_button: None, last_location: Point::default(), current_count: 0 },
            repeat: KeyRepeat { characters_per_second: 16, delay: Duration::from_millis(500), current_id: 0, current_keycode: None, current_keystroke: None },
            modifiers: Modifiers { shift: false, control: false, alt: false, function: false, platform: false },
            capslock: Capslock { on: false },
            scroll_event_received: false,
            scroll_stopped: false,
            scrolling: false,
            axis_source: AxisSource::Wheel,
            scroll_kind: crate::ScrollKind::Wheel,
            mouse_location: None,
            stationary_entry: None,
            continuous_scroll_delta: None,
            discrete_scroll_delta: None,
            vertical_modifier: -1.0,
            horizontal_modifier: -1.0,
            button_pressed: None,
            mouse_focused_window: None,
            keyboard_focused_window: None,
            alt_keys: Default::default(),
            controls: [false; 2],
            terminal_command: None,
            loop_handle: handle.clone(),
            enter_token: None,
            cursor_style: None,
            clipboard: Clipboard::new(conn.clone(), handle.clone()),
            data_offers: Vec::new(),
            offer_actions: FxHashMap::default(),
            cursor,
            token_requests: FxHashMap::default(),
            next_token_request: 0,
            startup_token: std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|t| !t.is_empty()),
            export_requests: FxHashMap::default(),
            event_loop: Some(event_loop),
            command_source: None,
            lingering: false,
            session_end_asked: None,
            session_end_quit: false,
            session_end_unread: false,
            pastes: 0,
            stop_timeout: None,
            sending_rest: false,
            lost: false,
        }));

        CLIENT.with(|c| *c.borrow_mut() = Rc::downgrade(&state));
        // Olo: the displays read now (and the seat), before the first
        // window opens: it draws its first frame for the one it opens on.
        // The dmabufs the compositor takes come with them.
        if let Err(e) = event_queue.roundtrip(&mut WaylandClientStatePtr(Rc::downgrade(&state))) {
            if matches!(e, wayland_client::DispatchError::Backend(WaylandError::Io(_))) && !crate::session_ended() {
                // Only this thread knows the client yet. Reuse the app's
                // dispatcher and its timers, and discard everything bound
                // to the old socket before trying the next one.
                let mut failed = Rc::into_inner(state).expect("the startup queue holds only weak references").into_inner();
                failed.common.callbacks.session_end_early.clear();
                *retry = Some(Startup { common: failed.common, event_loop: failed.event_loop.take().unwrap(), gpu_context_ahead: failed.gpu_context_ahead });
                return Err(e.into());
            }
            log::warn!("reading the displays: {e}");
        }
        WaylandSource::new(conn, event_queue).insert(handle).unwrap();

        Ok(Self(state))
    }
}

impl WaylandClient {
    /// Olo: a place of a group raised as one act given up (`crate::RaiseGroup`),
    /// or its window added already and the place settled now.
    pub(crate) fn raise_group_skip(&self, at: crate::raise::RaiseAt) {
        self.0.borrow_mut().raise_group_settled(at);
    }

    /// Olo: the window a new window opened with `params` names as its
    /// parent ([`parent_window`]), if any.
    pub(crate) fn parent_for(&self, params: &WindowParams) -> Option<WindowId> {
        parent_window(&self.0.borrow(), params).map(|w| w.handle())
    }

    /// Olo: window `child` names `parent` as its parent now (none:
    /// `None`). False if either has no toplevel here (closed, or not a
    /// toplevel): then nothing is sent.
    pub(crate) fn set_parent(&self, child: WindowId, parent: Option<WindowId>) -> bool {
        let state = self.0.borrow();
        let toplevel = |id: WindowId| state.windows.values().find(|w| w.handle() == id).and_then(|w| w.toplevel());
        let Some(child) = toplevel(child) else { return false };
        let parent = match parent {
            Some(id) => match toplevel(id) {
                Some(t) => Some(t),
                None => return false,
            },
            None => None,
        };
        child.set_parent(parent.as_ref());
        let _ = state.connection.flush();
        true
    }

    /// Olo: a group raised as one act has `count` places.
    pub(crate) fn raise_group_count(&self, group: u64, count: u32) {
        self.0.borrow_mut().raise_group_count(group, count);
    }

    /// Olo: what a group kept before its first place reached the display
    /// thread.
    pub(crate) fn raise_group_told(&self, at: crate::raise::RaiseAt, told: crate::raise::Told) {
        self.0.borrow_mut().raise_group_told(at, told);
    }

    pub(crate) fn clipboard(&self) -> OnClipboard<'_> {
        OnClipboard(&self.0)
    }

    /// Whether a copy asked for has no answer yet.
    pub(crate) fn copies_asked(&self) -> bool {
        self.0.borrow().clipboard.copies_asked()
    }

    /// Runs `f` as the last of those asked for so far is answered: before
    /// anything that came after the answer is heard.
    pub(crate) fn after_copies(&self, f: Box<dyn FnOnce(OnClipboard<'_>)>) {
        self.0.borrow_mut().clipboard.after_copies(f);
    }

    /// What other threads ask of the display thread is run as it comes
    /// (`crate::display`).
    pub(crate) fn take_commands<T: 'static>(&self, commands: calloop::channel::Channel<T>, mut run: impl FnMut(T) + 'static) {
        let handle = self.0.borrow().loop_handle.clone();
        self.0.borrow_mut().command_source = handle
            .insert_source(commands, move |event, _, _: &mut WaylandClientStatePtr| {
                if let calloop::channel::Event::Msg(command) = event {
                    run(command);
                }
            })
            .ok();
    }
}

impl LinuxClient for WaylandClient {
    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        self.0
            .borrow()
            .outputs
            .iter()
            .map(|(id, output)| Rc::new(WaylandDisplay { id: id.clone(), name: output.name.clone(), bounds: output.bounds_in_points(), arrival: output.arrival }) as Rc<dyn PlatformDisplay>)
            .collect()
    }

    fn display(&self, id: DisplayId) -> Option<Rc<dyn PlatformDisplay>> {
        self.0.borrow().outputs.iter().find_map(|(object_id, output)| {
            (object_id.protocol_id() == id.0)
                .then(|| Rc::new(WaylandDisplay { id: object_id.clone(), name: output.name.clone(), bounds: output.bounds_in_points(), arrival: output.arrival }) as Rc<dyn PlatformDisplay>)
        })
    }

    #[cfg(feature = "screen-capture")]
    fn is_screen_capture_supported(&self) -> bool {
        false
    }

    #[cfg(feature = "screen-capture")]
    fn screen_capture_sources(&self) -> futures::channel::oneshot::Receiver<anyhow::Result<Vec<Rc<dyn crate::ScreenCaptureSource>>>> {
        // TODO: Get screen capture working on wayland. Be sure to try window resizing as that may
        // be tricky.
        //
        // start_scap_default_target_source()
        let (sources_tx, sources_rx) = futures::channel::oneshot::channel();
        sources_tx.send(Err(anyhow::anyhow!("Wayland screen capture not yet implemented."))).ok();
        sources_rx
    }

    fn open_window(&self, handle: WindowId, mut params: WindowParams) -> anyhow::Result<Box<dyn PlatformWindow>> {
        // Olo: its place in a group raised as one act, taken now and settled
        // once, as this returns, whether the window opened or not (`state`,
        // borrowed below, is let go first).
        let raise_at = params.raise_group.take().and_then(|place| place.take()).map(|(at, told)| {
            self.0.borrow_mut().raise_group_told(at, told);
            at
        });
        let _settle = SettleOnReturn(&self.0, raise_at);
        // Olo: a menu opens only over the menus along its own chain.
        if let crate::WindowKind::Popup { parent, .. } = params.kind {
            let over = self.0.borrow().windows.values().find(|w| w.handle() == parent).and_then(|w| w.xdg_surface());
            if let Some(over) = over {
                WaylandClientStatePtr(Rc::downgrade(&self.0)).withdraw_stray_menus(&over);
            }
        }
        let mut state = self.0.borrow_mut();
        // Olo: a window again (launched while lingering): it runs on.
        if state.lingering {
            state.lingering = false;
            if let Some(timeout) = state.stop_timeout.take() {
                state.loop_handle.remove(timeout);
            }
        }

        // Olo: the window it was opened from, where that is a window that
        // can be a parent, else the one with the keyboard (`parent_window`).
        let parent = parent_window(&state, &params).and_then(|w| w.toplevel());
        // Olo: a popup opens over its parent window's surface, grabbing
        // the press that opened it.
        let popup_parent = match params.kind {
            crate::WindowKind::Popup { parent, .. } | crate::WindowKind::Tip { parent, .. } => {
                state.windows.values().find(|w| w.handle() == parent).and_then(|w| w.popup_parent()).map(|p| (p, state.serial_tracker.latest_press()))
            }
            _ => None,
        };
        // The output may have gone while the window's looper started.
        // Another output with the same name has its own lock window.
        let session_lock = if params.kind == crate::WindowKind::SessionLock {
            let lock = state.session_lock.clone().context("lock_session first")?;
            let arrival = params.session_lock_output.context("missing lock output")?;
            let output = state.outputs.iter().find(|(_, o)| o.arrival == arrival).and_then(|(id, _)| state.wl_outputs.get(id).cloned()).context("no such output")?;
            Some((lock, output))
        } else {
            None
        };
        // Choose the wl_output here. A display can return under the same
        // name between asking for a layer and opening it on this thread.
        // Never fall back to a different display for an explicit request.
        let layer_output = if let Some(layer) = params.layer_shell.as_ref().filter(|l| l.output.is_some() || l.output_arrival.is_some()) {
            let Some(output) = state
                .outputs
                .iter()
                .find(|(_, o)| layer.output.as_ref().is_none_or(|name| o.name.as_ref() == Some(name)) && layer.output_arrival.is_none_or(|id| o.arrival == id))
                .and_then(|(id, _)| state.wl_outputs.get(id))
            else {
                if layer.output_arrival.is_none()
                    && let Some(name) = &layer.output
                {
                    anyhow::bail!("display {name} isn't known to this connection yet");
                }
                anyhow::bail!("the requested display is no longer available");
            };
            Some(output.clone())
        } else {
            None
        };

        // Olo: the displays it may open on (a layer's or a lock surface's
        // own, a popup's window's, with its scale): it draws its first
        // frame for them.
        let over = match params.kind {
            crate::WindowKind::Popup { parent, .. } | crate::WindowKind::Tip { parent, .. } => state.windows.values().find(|w| w.handle() == parent).map(|w| w.scale_and_display()),
            _ => None,
        };
        let opens_on = match (over, layer_output.as_ref().or(session_lock.as_ref().map(|(_, o)| o))) {
            (Some((scale, Some(display))), _) => (Some(scale), vec![display]),
            (Some((scale, None)), _) => (Some(scale), state.outputs.iter().map(|(id, o)| (id.clone(), o.clone())).collect()),
            (None, Some(output)) => (None, state.outputs.get(&output.id()).map(|o| (output.id(), o.clone())).into_iter().collect()),
            (None, None) => (None, state.outputs.iter().map(|(id, o)| (id.clone(), o.clone())).collect()),
        };
        if state.gpu_context.is_none() {
            let ahead = state.gpu_context_ahead.take().and_then(|t| t.join().ok()).and_then(|made| made.map_err(|e| log::warn!("the GPU context made ahead failed ({e}); again")).ok());
            state.gpu_context = Some(match ahead {
                Some(context) => context,
                #[cfg(not(gles))]
                None => BladeContext::new()?,
                #[cfg(gles)]
                None => BladeContext::wayland(&state.connection)?,
            });
        }
        // Olo: a window nothing shows, drawn into a picture (no surface:
        // the compositor never hears of it, nor raises it).
        if let crate::WindowKind::Offscreen { .. } = params.kind {
            let gpu_context = state.gpu_context.as_ref().expect("made above");
            return Ok(Box::new(crate::platform::linux::HeadlessWindow::offscreen(params, gpu_context)));
        }
        // Olo: its place in a group raised as one act, added as its
        // surface is made, before its xdg_surface (raise_group.rs).
        let raise = raise_at.and_then(|at| state.raise_group(at.group).map(|made| (made.group.clone(), at.place)));
        let gpu_context = state.gpu_context.as_ref().expect("made above");
        let made = WaylandWindow::new(
            handle,
            state.globals.clone(),
            gpu_context,
            WaylandClientStatePtr(Rc::downgrade(&self.0)),
            params,
            state.common.appearance,
            parent,
            state.loop_handle.clone(),
            state.common.signal.clone(),
            popup_parent,
            layer_output,
            session_lock,
            opens_on,
            raise,
        );
        let (window, surface_id) = made?;
        state.windows.insert(surface_id, window.0.clone());
        // Olo: started from a click (a notification's Show): the first
        // window asks to come forward with the token handed over, before
        // it's placed, so the display follows it to its app's workspace.
        if window.0.toplevel().is_some()
            && let Some(token) = state.startup_token.take()
            && let Some(activation) = &state.globals.activation
        {
            activation.activate(token, &window.0.surface());
        }
        // Olo: ScaleProbe::answer() and Mesa's Vulkan swapchain setup run
        // roundtrips on separate Wayland queues, moving any early
        // xdg_surface.configure out of libwayland's C queue and into our main
        // EventQueue's Rust VecDeque. EventQueue::prepare_read() only inspects
        // the C queue, so calloop-wayland-source can sleep on epoll forever on
        // compositors that answer the initial commit right away (Sway,
        // Hyprland, wlroots). A no-op display.sync on the main queue wakes
        // epoll so dispatch_pending() drains those queued configures at once.
        let _ = state.connection.display().sync(&state.globals.qh, ());
        let _ = state.connection.flush();

        Ok(Box::new(window))
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        let mut state = self.0.borrow_mut();

        let need_update = state.cursor_style != Some(style);

        if need_update {
            let serial = state.serial_tracker.get(SerialKind::MouseEnter);
            state.cursor_style = Some(style);

            if let CursorStyle::None = style {
                let wl_pointer = state.wl_pointer.clone().expect("window is focused by pointer");
                wl_pointer.set_cursor(serial, None, 0, 0);
            } else if let Some(cursor_shape_device) = &state.cursor_shape_device {
                cursor_shape_device.set_shape(serial, style.to_shape());
            } else if let Some(focused_window) = &state.mouse_focused_window {
                // cursor-shape-v1 isn't supported, set the cursor using a surface.
                let wl_pointer = state.wl_pointer.clone().expect("window is focused by pointer");
                let scale = focused_window.primary_output_scale();
                state.cursor.set_icon(&wl_pointer, serial, style.to_icon_names(), scale);
            }
        }
    }

    fn with_common<R>(&self, f: impl FnOnce(&mut LinuxCommon) -> R) -> R {
        f(&mut self.0.borrow_mut().common)
    }

    fn run(&self) {
        let mut event_loop = self.0.borrow_mut().event_loop.take().expect("App is already running");

        let ended = run_display_loop(&mut event_loop, &mut WaylandClientStatePtr(Rc::downgrade(&self.0)), |ptr| {
            // Olo: the compositor gone (restarted in place, or
            // the connection in error) ends nothing by itself:
            // calloop drops the failing source and the loop
            // sleeps on with nothing to wake it, windows gone
            // (Deskbar, 2026-11-01), or spins on a stored
            // protocol error (Notifications). Seen here, after
            // each turn, the program hands over to whoever asked
            // (olo-kit: re-execute with the state saved, and
            // reconnect), or stops its loop.
            let Some(state) = ptr.0.upgrade() else { return };
            compositor_lost_check(&state, false);
        });
        // (The loop may end on the error itself, before a turn's check.
        // An error from a connection that has gone is that going, said
        // once below, not an error of its own: every upgrade wrote
        // "OtherError(IoError(BrokenPipe))" for every program.)
        //
        // Olo: and a loop that ended in an error has lost its connection,
        // whatever the socket says at this instant. An error on the
        // display object itself ("wl_display#1: error 1: invalid
        // arguments for …") leaves libwayland no protocol error to
        // show, and the compositor's hanging up may come a moment
        // after: asked then, "not lost" was the answer, and with the
        // loop over nothing asked again. Tracker sat so for a quarter
        // of an hour, the desktop's icons gone, while Terminal, a
        // half millisecond luckier, reconnected (2026-11-18).
        match ended {
            Err(e) => {
                // (The connection hanging up is the compositor going, said
                // once, by whoever acts on it: with this and the two lines
                // after it, every program wrote three warnings at every
                // reload. Any other error is its own.)
                if !self.0.borrow().lost {
                    if loop_hung_up(&e) {
                        log::debug!("the event loop ended: {e:?}");
                    } else {
                        log::warn!("the event loop ended: {e:?}");
                    }
                }
                compositor_lost_check(&self.0, true);
            }
            Ok(()) => compositor_lost_check(&self.0, false),
        }
        // Publish the loss before waking windows still waiting to open.
        // Windows can hold loop handles past Log Out, so release the queue here.
        let commands = self.0.borrow_mut().command_source.take();
        if let Some(token) = commands {
            event_loop.handle().remove(token);
        }
        // Olo: what the last turn asked (the windows quitting destroyed)
        // reaches the compositor now: a program that carries on after its
        // loop (Screenshot holding the clipboard) leaves nothing behind
        // on the screens.
        let _ = self.0.borrow().connection.flush();
    }

    fn write_to_clipboard(&self, copy: crate::clipboard::Written, then: Box<dyn FnOnce(bool)>) {
        let mut state = self.0.borrow_mut();
        let (Some(data_device_manager), Some(data_device), false) = (state.globals.data_device_manager.clone(), state.data_device.clone(), state.lost) else {
            drop(state);
            return then(false);
        };
        // Olo: whether this program may set the clipboard is the
        // compositor's to say, and is asked. (Not judged by the focus known
        // here: the pointer in a window says nothing of the keyboard, and
        // a menu that has just closed took that with it, though its Copy
        // is still taken.)
        // Each form under its own types (text, an image's format, data's
        // MIME type).
        let types = copy.item.mime_types(&TEXT_MIME_TYPES);
        let serial = state.serial_tracker.get(SerialKind::KeyPress);
        let data_source = data_device_manager.create_data_source(&state.globals.qh, ());
        for mime_type in types {
            data_source.offer(mime_type);
        }
        let mime = state.clipboard.next_mime();
        data_source.offer(mime.clone());
        data_device.set_selection(Some(&data_source), serial);
        let copy = state.clipboard.ask(data_source, copy, mime, then);
        // (Answered after that and before anything asked later: by then a
        // copy refused has been cancelled.)
        state.connection.display().sync(&state.globals.qh, CopyAsked(copy));
    }

    fn withdraw_clipboard(&self, which: &crate::clipboard::Withdrawal) {
        let mut state = self.0.borrow_mut();
        let Some(data_device) = state.data_device.clone() else { return };
        if state.clipboard.withdraw(which) {
            if matches!(which, crate::clipboard::Withdrawal::Item(_)) {
                data_device.set_selection(None, state.serial_tracker.get(SerialKind::KeyPress));
            }
            if state.lingering {
                state.stop_once_read();
            }
        }
    }

    fn linger_for_clipboard(&self) -> bool {
        let mut state = self.0.borrow_mut();
        let source = state.clipboard.has_source();
        state.lingering = source || state.pastes != 0;
        if state.lingering && !source {
            state.stop_once_read();
        }
        state.lingering
    }

    fn external_layouts(&self, fourcc: u32) -> crate::ExternalLayouts {
        let state = self.0.borrow();
        let Globals { subcompositor: Some(_), viewporter: Some(_), linux_dmabuf, .. } = &state.globals else {
            return crate::ExternalLayouts::default();
        };
        let Some(dmabuf) = linux_dmabuf else {
            return crate::ExternalLayouts { bitmap_only: true, ..Default::default() };
        };
        dmabuf.known.borrow().layouts(fourcc)
    }
}

/// Olo: what is on the clipboard now, to be read on the display thread.
#[derive(Clone, Copy)]
pub(crate) struct OnClipboard<'a>(&'a RefCell<WaylandClientState>);

impl OnClipboard<'_> {
    /// It, if it is ours.
    pub(crate) fn own(self) -> Option<crate::clipboard::Written> {
        self.0.borrow().clipboard.own()
    }

    pub(crate) fn types(self) -> Vec<String> {
        self.0.borrow().clipboard.types()
    }

    /// Asks for it as `mime`.
    pub(crate) fn receive(self, mime: &str, max_bytes: usize) -> Option<crate::ClipboardReceipt> {
        self.0.borrow().clipboard.receive(mime, max_bytes)
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandClientStatePtr {
    fn event(this: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &GlobalListContents, _: &Connection, qh: &QueueHandle<Self>) {
        let mut client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            wl_registry::Event::Global { name, interface, version } => match &interface[..] {
                "wl_seat" => {
                    if let Some(wl_pointer) = state.wl_pointer.take() {
                        wl_pointer.release();
                    }
                    if let Some(wl_keyboard) = state.wl_keyboard.take() {
                        wl_keyboard.release();
                    }
                    state.wl_seat.release();
                    state.wl_seat = registry.bind::<wl_seat::WlSeat, _, _>(name, wl_seat_version(version), qh, ());
                }
                "wl_output" => {
                    let output = registry.bind::<wl_output::WlOutput, _, _>(name, wl_output_version(version), qh, ());

                    state.in_progress_outputs.insert(output.id(), InProgressOutput::arrived());
                    state.output_globals.insert(name, output.id());
                    if let Some(manager) = &state.globals.xdg_output_manager {
                        let xdg = manager.get_xdg_output(&output, qh, output.id());
                        state.xdg_outputs.insert(output.id(), xdg);
                    }
                }
                _ => {}
            },
            // Olo: a display unplugged. It is forgotten, and a lock
            // surface covering it is closed, so the lock covers it again
            // when it comes back (it comes as a new output, often under
            // the same name: kept, the lock thought it covered and drew
            // nothing there, 2026-12-13).
            wl_registry::Event::GlobalRemove { name } => {
                let Some(id) = state.output_globals.remove(&name) else { return };
                state.in_progress_outputs.remove(&id);
                state.outputs.remove(&id);
                if let Some(xdg) = state.xdg_outputs.remove(&id) {
                    xdg.destroy();
                }
                if let Some(output) = state.wl_outputs.remove(&id)
                    && output.version() >= 3
                {
                    output.release();
                }
                let covering: Vec<_> = state.windows.values().filter(|w| w.lock_output().as_ref() == Some(&id)).cloned().collect();
                let locked = state.session_lock.is_some();
                drop(state);
                for window in covering {
                    window.close();
                }
                if locked {
                    session_lock_event(crate::SessionLockEvent::Outputs);
                }
                let displays_changed = client.borrow_mut().common.callbacks.displays_changed.take();
                if let Some(mut f) = displays_changed {
                    f();
                    client.borrow_mut().common.callbacks.displays_changed = Some(f);
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandClientStatePtr: ignore xdg_activation_v1::XdgActivationV1);
delegate_noop!(WaylandClientStatePtr: ignore super::window_style::OloWindowStyleV1);
delegate_noop!(WaylandClientStatePtr: ignore super::raise_group::OloRaiseGroupManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore super::raise_group::OloRaiseGroupV1);
delegate_noop!(WaylandClientStatePtr: ignore zwp_pointer_gestures_v1::ZwpPointerGesturesV1);

/// Olo: a pinch, to the window the pointer is on ([`crate::PinchEvent`]).
impl Dispatch<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, event: zwp_pointer_gesture_pinch_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use zwp_pointer_gesture_pinch_v1::Event;
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let (Some(window), Some(position)) = (state.mouse_focused_window.clone(), state.mouse_location) else {
            return;
        };
        let modifiers = state.modifiers;
        let (scale, step, phase) = match event {
            Event::Begin { .. } => {
                state.pinch_scale = 1.0;
                (1.0, 1.0, TouchPhase::Started)
            }
            Event::Update { scale, .. } => {
                let scale = scale as f32;
                let step = if state.pinch_scale > 0.0 { scale / state.pinch_scale } else { 1.0 };
                state.pinch_scale = scale;
                (scale, step, TouchPhase::Moved)
            }
            Event::End { .. } => (state.pinch_scale, 1.0, TouchPhase::Ended),
            _ => return,
        };
        drop(state);
        window.handle_input(PlatformInput::Pinch(crate::PinchEvent { position, scale, step, phase, modifiers }));
    }
}
/// Olo: a swipe of three fingers or more across a touchpad, mostly
/// sideways and far enough (`swiped_to`), is the mouse's Back or Forward
/// button on the window the pointer is on, pressed and let go as it ends:
/// fingers to the right go back, to the left forward, as pages turn on a
/// Mac (the other way round with the desktop's natural swiping off,
/// `crate::natural_swiping`). So every window that takes those buttons (the kit's history,
/// `olo_kit::history`: Go ▸ Back and Forward) takes the swipe too.
impl Dispatch<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, event: zwp_pointer_gesture_swipe_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use zwp_pointer_gesture_swipe_v1::Event;
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let direction = match event {
            Event::Begin { fingers, .. } => {
                state.swiped = (fingers, 0.0, 0.0);
                return;
            }
            Event::Update { dx, dy, .. } => {
                state.swiped.1 += dx;
                state.swiped.2 += dy;
                return;
            }
            Event::End { cancelled, .. } => {
                let (fingers, dx, dy) = std::mem::take(&mut state.swiped);
                match swiped_to(fingers, dx, dy, cancelled != 0, crate::natural_swiping()) {
                    Some(direction) => direction,
                    None => return,
                }
            }
            _ => return,
        };
        let (Some(window), Some(position)) = (state.mouse_focused_window.clone(), state.mouse_location) else {
            return;
        };
        let modifiers = state.modifiers;
        drop(state);
        let button = MouseButton::Navigate(direction);
        window.handle_input(PlatformInput::MouseDown(MouseDownEvent { button, position, modifiers, click_count: 1, first_mouse: false }));
        window.handle_input(PlatformInput::MouseUp(MouseUpEvent { button, position, modifiers, click_count: 1 }));
    }
}

/// How far a swipe goes across, at least, to go Back or Forward (points
/// of the pointer's travel).
const SWIPE_TRAVEL: f64 = 80.0;

/// Where a swipe of `fingers` that went `dx`, `dy` (summed) goes: Back
/// for one to the right, Forward to the left (the other way round if not
/// `natural`, natural swiping off); nowhere if it was `cancelled`, of
/// fewer than three fingers (two scroll), short of [`SWIPE_TRAVEL`], or
/// not mostly sideways (twice as far across as down, at least). A
/// compositor calls a swipe off when the pointer leaves the window
/// mid-swipe (smithay ends it so before `wl_pointer.leave`); libinput's
/// own call-off as the fingers lift one by one is a lift by the time
/// app_server sends it (its `on_gesture_swipe_end`).
fn swiped_to(fingers: u32, dx: f64, dy: f64, cancelled: bool, natural: bool) -> Option<NavigationDirection> {
    if cancelled || fingers < 3 || dx.abs() < SWIPE_TRAVEL || dx.abs() < 2.0 * dy.abs() {
        return None;
    }
    Some(if (dx > 0.0) == natural { NavigationDirection::Back } else { NavigationDirection::Forward })
}

delegate_noop!(WaylandClientStatePtr: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandClientStatePtr: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(WaylandClientStatePtr: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(WaylandClientStatePtr: ignore wl_shm::WlShm);
delegate_noop!(WaylandClientStatePtr: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandClientStatePtr: ignore wl_buffer::WlBuffer);
delegate_noop!(WaylandClientStatePtr: ignore wl_region::WlRegion);
delegate_noop!(WaylandClientStatePtr: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

/// Olo: a display's place and size in points (applied at its
/// wl_output's `done`).
impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, event: zxdg_output_v1::Event, output: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(in_progress) = state.in_progress_outputs.get_mut(output) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => in_progress.logical_position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => in_progress.logical_size = Some((width, height)),
            _ => {}
        }
    }
}
delegate_noop!(WaylandClientStatePtr: ignore org_kde_kwin_blur_manager::OrgKdeKwinBlurManager);
delegate_noop!(WaylandClientStatePtr: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(WaylandClientStatePtr: ignore zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1);
delegate_noop!(WaylandClientStatePtr: ignore zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1);

/// Olo: the compositor's shortcuts are this window's keys, or its own
/// again.
impl Dispatch<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        inhibitor: &zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let on = match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => true,
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => false,
            _ => return,
        };
        let client = this.get_client();
        let window = get_window(&mut client.borrow_mut(), surface_id);
        if let Some(window) = window {
            window.keyboard_captured(inhibitor, on);
        }
    }
}
delegate_noop!(WaylandClientStatePtr: ignore org_kde_kwin_blur::OrgKdeKwinBlur);
delegate_noop!(WaylandClientStatePtr: ignore wp_viewporter::WpViewporter);
delegate_noop!(WaylandClientStatePtr: ignore wp_viewport::WpViewport);
delegate_noop!(WaylandClientStatePtr: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(WaylandClientStatePtr: ignore wl_subsurface::WlSubsurface);
delegate_noop!(WaylandClientStatePtr: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);

impl Dispatch<WlCallback, ()> for WaylandClientStatePtr {
    fn event(_: &mut WaylandClientStatePtr, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlCallback, std::sync::mpsc::Sender<()>> for WaylandClientStatePtr {
    fn event(_: &mut Self, _: &WlCallback, event: wl_callback::Event, reply: &std::sync::mpsc::Sender<()>, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            let _ = reply.send(());
        }
    }
}

/// Olo: a copy, by its number, the compositor has seen to once this is
/// answered.
struct CopyAsked(u64);

impl Dispatch<WlCallback, CopyAsked> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &WlCallback, event: wl_callback::Event, copy: &CopyAsked, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            let client = this.get_client();
            let mut state = client.borrow_mut();
            // (Olo's compositor cancels a copy it refuses. Another, or an
            // app_server from before it did, says nothing, but offers one it
            // took back to the window with the keyboard.)
            let says = state.globals.answers_copies;
            let answered = state.clipboard.answered(copy.0, says);
            if state.lingering && !state.clipboard.has_source() {
                state.stop_once_read();
            }
            let over = state.clipboard.wait_over();
            let taken = answered.as_ref().is_some_and(|(_, taken)| *taken);
            // (It is ours that is there, which its offer didn't say.)
            drop(state);
            if taken {
                clipboard_changed(&client);
            }
            if let Some((then, taken)) = answered {
                then(taken);
            }
            for f in over {
                f(OnClipboard(&client));
            }
        }
    }
}

impl Dispatch<WlCallback, ObjectId> for WaylandClientStatePtr {
    fn event(state: &mut WaylandClientStatePtr, _: &wl_callback::WlCallback, event: wl_callback::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = state.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);

        if let wl_callback::Event::Done { .. } = event {
            window.frame_done();
        }
    }
}

fn get_window(mut state: &mut RefMut<WaylandClientState>, surface_id: &ObjectId) -> Option<WaylandWindowStatePtr> {
    state.windows.get(surface_id).cloned()
}

impl Dispatch<wl_surface::WlSurface, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, surface: &wl_surface::WlSurface, event: <wl_surface::WlSurface as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let mut client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(window) = get_window(&mut state, &surface.id()) else {
            return;
        };
        #[allow(clippy::mutable_key_type)]
        let outputs = state.outputs.clone();
        drop(state);

        window.handle_surface_event(event, outputs);
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, output: &wl_output::WlOutput, event: <wl_output::WlOutput as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let mut client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(mut in_progress_output) = state.in_progress_outputs.get_mut(&output.id()) else {
            return;
        };

        match event {
            wl_output::Event::Name { name } => {
                in_progress_output.name = Some(name);
            }
            wl_output::Event::Scale { factor } => {
                in_progress_output.scale = Some(factor);
            }
            wl_output::Event::Geometry { x, y, physical_width, physical_height, subpixel, transform, .. } => {
                in_progress_output.position = Some(point(DevicePixels(x), DevicePixels(y)));
                in_progress_output.physical_mm = size(physical_width, physical_height);
                in_progress_output.subpixel = subpixel.into_result().ok();
                in_progress_output.transform = transform.into_result().ok();
            }
            // Olo: every mode it offers comes; the one it's in is marked.
            wl_output::Event::Mode { flags, width, height, refresh } => {
                if flags.into_result().is_ok_and(|f| f.contains(wl_output::Mode::Current)) {
                    in_progress_output.size = Some(size(DevicePixels(width), DevicePixels(height)));
                    in_progress_output.refresh_mhz = refresh;
                }
            }
            // (Olo: kept, so later changes are followed too.)
            wl_output::Event::Done => {
                if let Some(complete) = in_progress_output.complete() {
                    state.outputs.insert(output.id(), complete.clone());
                    state.wl_outputs.insert(output.id(), output.clone());
                    // Olo: a new output must be covered while locked.
                    if state.session_lock.is_some() {
                        state.common.foreground_executor.spawn(async move { session_lock_event(crate::SessionLockEvent::Outputs) }).detach();
                    }
                    let windows: Vec<_> = state.windows.values().cloned().collect();
                    drop(state);
                    for window in windows {
                        window.output_changed(output.id(), &complete);
                    }
                    // Olo: whoever waits for a display (a bar for it).
                    let displays_changed = client.borrow_mut().common.callbacks.displays_changed.take();
                    if let Some(mut f) = displays_changed {
                        f();
                        client.borrow_mut().common.callbacks.displays_changed = Some(f);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ObjectId> for WaylandClientStatePtr {
    fn event(state: &mut Self, _: &xdg_surface::XdgSurface, event: xdg_surface::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = state.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);
        window.handle_xdg_surface_event(event);
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &xdg_toplevel::XdgToplevel, event: <xdg_toplevel::XdgToplevel as Proxy>::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        let should_close = window.handle_toplevel_event(event);

        if should_close {
            // The close logic will be handled in drop_window()
            window.close();
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &xdg_popup::XdgPopup, event: xdg_popup::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);
        if window.handle_popup_event(event) {
            window.close();
        }
    }
}

delegate_noop!(WaylandClientStatePtr: ignore xdg_positioner::XdgPositioner);
delegate_noop!(WaylandClientStatePtr: ignore xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1);
delegate_noop!(WaylandClientStatePtr: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(WaylandClientStatePtr: ignore xdg_wm_dialog_v1::XdgWmDialogV1);
delegate_noop!(WaylandClientStatePtr: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &ext_session_lock_v1::ExtSessionLockV1, event: ext_session_lock_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let event = match event {
            ext_session_lock_v1::Event::Locked => crate::SessionLockEvent::Locked,
            ext_session_lock_v1::Event::Finished => {
                this.get_client().borrow_mut().session_lock = None;
                crate::SessionLockEvent::Finished
            }
            _ => return,
        };
        session_lock_event(event);
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, event: ext_session_lock_surface_v1::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);
        window.handle_lock_surface_event(event);
    }
}

thread_local! {
    /// Olo: the client, for the session lock's free functions.
    static CLIENT: RefCell<std::rc::Weak<RefCell<WaylandClientState>>> = RefCell::new(std::rc::Weak::new());
    /// Olo: who hears of the session lock.
    static LOCK_HANDLER: RefCell<Option<Box<dyn FnMut(crate::SessionLockEvent)>>> = RefCell::new(None);
}

/// Tells the lock's handler (outside any borrow of the client).
fn session_lock_event(event: crate::SessionLockEvent) {
    let handler = LOCK_HANDLER.with(|h| h.borrow_mut().take());
    if let Some(mut handler) = handler {
        handler(event);
        LOCK_HANDLER.with(|h| {
            let mut h = h.borrow_mut();
            if h.is_none() {
                *h = Some(handler);
            }
        });
    }
}

/// Olo: locks the session (ext-session-lock): `handler` hears when it's
/// locked (then open a `WindowKind::SessionLock` window on each output),
/// when outputs change while it is (cover the new ones), and when the
/// compositor ends or refuses it.
pub fn lock_session_on_display(handler: impl FnMut(crate::SessionLockEvent) + 'static) -> anyhow::Result<()> {
    let client = CLIENT.with(|c| c.borrow().upgrade()).context("no Wayland connection")?;
    let mut state = client.borrow_mut();
    let manager = state.globals.session_lock_manager.clone().context("the compositor can't lock the session")?;
    LOCK_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(handler)));
    if state.session_lock.is_none() {
        state.session_lock = Some(manager.lock(&state.globals.qh, ()));
    }
    Ok(())
}

/// Olo: the program's answer to the session's end
/// (olo-session-end-v1), sent to the compositor at once. Nothing on a
/// compositor without the protocol.
pub fn session_end_answer(serial: u32, answer: crate::SessionEndAnswer) {
    let Some(client) = CLIENT.with(|c| c.borrow().upgrade()) else {
        return;
    };
    let mut state = client.borrow_mut();
    if let Some(manager) = &state.globals.session_end {
        super::session_end::answer(manager, serial, answer);
        state.send_all();
    }
}

/// Olo: the program has quit: it agrees to the session's end, both to an
/// act that asked it before (its question may have been on the way to the
/// looper that ended, or up when the person quit) and to one that asks
/// from now on, while the program goes. An answer it gave already stands:
/// app_server passes over one that comes out of turn.
pub fn session_end_quit() {
    let Some(client) = CLIENT.with(|c| c.borrow().upgrade()) else {
        return;
    };
    let mut state = client.borrow_mut();
    state.session_end_quit = true;
    state.session_end_agree();
}

/// Olo: the program has quit and its windows have gone: it lets go of the
/// session's end, so app_server doesn't ask it again, however long it
/// runs on for what it copied. app_server says when it has read that, for
/// the loop's end to wait for ([`WaylandClientState::stop_once_read`]),
/// whether that comes now (`stops`) or once what the program copied has
/// gone. Whether the loop's end was seen to here (never without the
/// protocol).
pub fn session_end_let_go(stops: bool) -> bool {
    let Some(client) = CLIENT.with(|c| c.borrow().upgrade()) else {
        return false;
    };
    let mut state = client.borrow_mut();
    let Some(manager) = state.globals.session_end.take() else { return false };
    manager.destroy();
    state.connection.display().sync(&state.globals.qh, LetGoRead);
    // (No answer comes from a connection that has gone.)
    state.session_end_unread = state.send_all() && !state.lost;
    if stops {
        state.stop_once_read();
    }
    stops
}

/// Olo: app_server has read that the program let go of the session's end.
struct LetGoRead;

impl Dispatch<WlCallback, LetGoRead> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &WlCallback, event: wl_callback::Event, _: &LetGoRead, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            let client = this.get_client();
            let mut state = client.borrow_mut();
            state.session_end_unread = false;
            state.stop_if_ready();
        }
    }
}

/// Olo: ends the session lock (the lock screen was answered), sent to
/// the compositor at once.
pub fn unlock_session_on_display() {
    let Some(client) = CLIENT.with(|c| c.borrow().upgrade()) else {
        return;
    };
    let mut state = client.borrow_mut();
    if let Some(lock) = state.session_lock.take() {
        lock.unlock_and_destroy();
        let _ = state.connection.flush();
    }
}
delegate_noop!(WaylandClientStatePtr: ignore xdg_dialog_v1::XdgDialogV1);
delegate_noop!(WaylandClientStatePtr: ignore zxdg_importer_v2::ZxdgImporterV2);
delegate_noop!(WaylandClientStatePtr: ignore zxdg_exporter_v2::ZxdgExporterV2);

/// Olo: a window exported (`Window::export_handle`): its handle, to the
/// window and whoever waits for it.
impl Dispatch<zxdg_exported_v2::ZxdgExportedV2, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &zxdg_exported_v2::ZxdgExportedV2, event: zxdg_exported_v2::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let zxdg_exported_v2::Event::Handle { handle } = event else {
            return;
        };
        let client = this.get_client();
        let mut state = client.borrow_mut();
        if let Some(window) = get_window(&mut state, surface_id) {
            window.exported_as(handle.clone());
        }
        for done in state.export_requests.remove(surface_id).unwrap_or_default() {
            let handle = handle.clone();
            // (Called once the state is free: it may open windows.)
            state.common.foreground_executor.spawn(async move { done(Some(handle)) }).detach();
        }
    }
}
delegate_noop!(WaylandClientStatePtr: ignore zxdg_imported_v2::ZxdgImportedV2);

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };
        drop(state);
        if window.handle_layer_surface_event(event) {
            window.close();
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandClientStatePtr {
    fn event(_: &mut Self, wm_base: &xdg_wm_base::XdgWmBase, event: <xdg_wm_base::XdgWmBase as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

/// Olo: a token asked for to bring a window of ours forward
/// (`Window::activate`) knows that window by its surface, so each token
/// brings its own window forward, in the order they were asked for. (One
/// slot held the window for every token. StyledEdit's document asked to
/// come forward just after its alert had, so the alert's token brought
/// the document forward, the document's own token found no window, and
/// the alert never had the keyboard: 2026-12-20.) A window closed before
/// its token came brings nothing forward.
impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        token: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: <xdg_activation_token_v1::XdgActivationTokenV1 as Proxy>::Event,
        surface: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token: made } = event {
            let client = this.get_client();
            let mut state = client.borrow_mut();
            if let Some(window) = get_window(&mut state, surface)
                && let Some(activation) = state.globals.activation.as_ref()
            {
                activation.activate(made, &window.surface());
            }
        }
        token.destroy();
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandClientStatePtr {
    fn event(state: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(capabilities) } = event {
            let client = state.get_client();
            let mut state = client.borrow_mut();
            if capabilities.contains(wl_seat::Capability::Keyboard) {
                let keyboard = seat.get_keyboard(qh, ());

                state.pending_ime = PendingIme::default();
                state.composing = false;
                state.ime_surface = None;
                state.ime_on = None;
                state.text_input = state.globals.text_input_manager.as_ref().map(|text_input_manager| text_input_manager.get_text_input(seat, qh, ()));

                if let Some(wl_keyboard) = &state.wl_keyboard {
                    wl_keyboard.release();
                }

                state.wl_keyboard = Some(keyboard);
            }
            if capabilities.contains(wl_seat::Capability::Pointer) {
                let pointer = seat.get_pointer(qh, ());
                state.cursor_shape_device = state.globals.cursor_shape_manager.as_ref().map(|cursor_shape_manager| cursor_shape_manager.get_pointer(&pointer, qh, ()));

                if let Some(pinch) = state.pinch.take() {
                    pinch.destroy();
                }
                state.pinch = state.globals.pointer_gestures.as_ref().map(|g| g.get_pinch_gesture(&pointer, qh, ()));
                if let Some(swipe) = state.swipe.take() {
                    swipe.destroy();
                }
                state.swipe = state.globals.pointer_gestures.as_ref().map(|g| g.get_swipe_gesture(&pointer, qh, ()));

                if let Some(wl_pointer) = &state.wl_pointer {
                    wl_pointer.release();
                }

                state.wl_pointer = Some(pointer);
            }
        }
    }
}

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod key_cancel {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("protocols/olo-key-cancel-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/olo-key-cancel-v1.xml");
    pub(super) use olo_key_cancel_v1::{Event, OloKeyCancelV1};
}

impl Dispatch<key_cancel::OloKeyCancelV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &key_cancel::OloKeyCancelV1, event: key_cancel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let window = this.get_client().borrow().keyboard_focused_window.clone();
        match event {
            key_cancel::Event::Cancelled { surface } => {
                if let Some(window) = window.filter(|w| w.surface() == surface) {
                    window.handle_input(crate::PlatformInput::CancelPendingKey);
                }
            }
            key_cancel::Event::TerminalCommand { surface, serial, key, control, shift } => {
                this.get_client().borrow_mut().terminal_command = window.filter(|w| w.surface() == surface).map(|_| (serial, key, control != 0, shift != 0));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let mut client = this.get_client();
        let mut state = client.borrow_mut();
        match event {
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.repeat.characters_per_second = rate as u32;
                state.repeat.delay = Duration::from_millis(delay as u64);
            }
            wl_keyboard::Event::Keymap { format: WEnum::Value(format), fd, size, .. } => {
                if format != wl_keyboard::KeymapFormat::XkbV1 {
                    log::error!("Received keymap format {:?}, expected XkbV1", format);
                    return;
                }
                // (Olo: without libxkbcommon no key can be read; the window
                // goes on without a keymap, and the reason is logged.)
                if let Err(e) = xkbcommon::loaded() {
                    log::error!("{e}");
                    return;
                }
                let xkb_context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                let keymap =
                    unsafe { xkb::Keymap::new_from_fd(&xkb_context, fd, size as usize, XKB_KEYMAP_FORMAT_TEXT_V1, KEYMAP_COMPILE_NO_FLAGS).log_err().flatten().expect("Failed to create keymap") };
                state.keymap_state = Some(xkb::State::new(&keymap));
                state.compose_state = get_xkb_compose_state(&xkb_context);
                drop(state);

                this.handle_keyboard_layout_change();
            }
            wl_keyboard::Event::Enter { surface, keys, .. } => {
                state.terminal_command = None;
                state.alt_keys = crate::platform::AltKeys::from_enter(&keys);
                let held = |code: u32| keys.as_chunks::<4>().0.contains(&code.to_ne_bytes());
                state.controls = [held(29), held(97)];
                // (Olo: a key held before this window had the keyboard
                // doesn't repeat into it.)
                state.repeat.current_id += 1;
                state.repeat.current_keycode = None;
                state.keyboard_focused_window = get_window(&mut state, &surface.id());
                state.enter_token = Some(());

                if let Some(window) = state.keyboard_focused_window.clone() {
                    drop(state);
                    window.set_focused(true);
                    this.settle_ime(false);
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let keyboard_focused_window = get_window(&mut state, &surface.id());
                state.keyboard_focused_window = None;
                state.terminal_command = None;
                state.alt_keys = Default::default();
                state.controls = [false; 2];
                state.enter_token.take();
                crate::platform::RIGHT_CONTROL.store(false, std::sync::atomic::Ordering::Relaxed);
                // Prevent keyboard events from repeating after opening e.g. a file chooser and closing it quickly
                state.repeat.current_id += 1;

                if let Some(window) = keyboard_focused_window {
                    if let Some(ref mut compose) = state.compose_state {
                        compose.reset();
                    }
                    state.pre_edit_text.take();
                    drop(state);
                    window.handle_ime(ImeInput::DeleteText);
                    window.set_focused(false);
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                let focused_window = state.keyboard_focused_window.clone();

                // The compositor still sends modifiers when the client
                // could not load libxkbcommon for the keymap.
                let Some(keymap_state) = state.keymap_state.as_mut() else { return };
                let old_layout = keymap_state.serialize_layout(xkbcommon::xkb::STATE_LAYOUT_EFFECTIVE);
                keymap_state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                let modifiers = Modifiers::from_xkb(keymap_state);
                state.capslock = Capslock::from_xkb(keymap_state);
                state.modifiers = modifiers;

                let input = PlatformInput::ModifiersChanged(ModifiersChangedEvent { modifiers: state.modifiers, capslock: state.capslock });
                drop(state);

                if let Some(focused_window) = focused_window {
                    focused_window.handle_input(input);
                }

                if group != old_layout {
                    this.handle_keyboard_layout_change();
                }
            }
            wl_keyboard::Event::Key { serial, key, state: WEnum::Value(key_state), .. } => {
                state.serial_tracker.key(key_state, serial);
                let command = state.terminal_command.take().filter(|&(s, k, _, _)| s == serial && k == key);

                let focused_window = state.keyboard_focused_window.clone();
                let Some(focused_window) = focused_window else {
                    return;
                };

                if key_state != wl_keyboard::KeyState::Repeated {
                    let down = key_state == wl_keyboard::KeyState::Pressed;
                    state.alt_keys.update(key, down);
                    match key {
                        29 => state.controls[0] = down,
                        97 => state.controls[1] = down,
                        _ => {}
                    }
                }
                let Some(keymap_state) = state.keymap_state.as_ref() else { return };
                let keycode = Keycode::from(key + MIN_KEYCODE);
                let keysym = keymap_state.key_get_one_sym(keycode);
                // (KEY_RIGHTCTRL: app_server's ⌘. In a window that
                // captures the keyboard it is the person's own right Ctrl:
                // ⌘ comes there as Super.)
                if key == 97 {
                    let command = key_state == wl_keyboard::KeyState::Pressed && !focused_window.captures_keyboard();
                    crate::platform::RIGHT_CONTROL.store(command, std::sync::atomic::Ordering::Relaxed);
                }

                match key_state {
                    wl_keyboard::KeyState::Pressed if !keysym.is_modifier_key() => {
                        let mut keystroke = Keystroke::from_xkb(keymap_state, state.modifiers, keycode);
                        // (A shortcut's key is no accent: ⌘^ is Back on a
                        // French keyboard, and the next letter is its own.)
                        let mods = keystroke.modifiers;
                        let compose_alt = if mods.alt { focused_window.alt_composition() } else { Default::default() };
                        let mut physical = state.alt_keys.key(key, mods, compose_alt);
                        physical.both_controls = state.controls == [true; 2] && !focused_window.captures_keyboard();
                        physical.terminal_command = command.map(|(_, _, control, shift)| (control, shift));
                        let chord = mods.control || mods.platform || mods.alt && !physical.alt_as_text;
                        if !chord && let Some(mut compose) = state.compose_state.take() {
                            compose.feed(keysym);
                            match compose.status() {
                                xkb::Status::Composing => {
                                    keystroke.key_char = None;
                                    keystroke.composing = true;
                                    state.pre_edit_text = compose.utf8().or(Keystroke::underlying_dead_key(keysym));
                                    let pre_edit = state.pre_edit_text.clone().unwrap_or(String::default());
                                    drop(state);
                                    focused_window.handle_ime(ImeInput::SetMarkedText(pre_edit));
                                    state = client.borrow_mut();
                                }

                                xkb::Status::Composed => {
                                    state.pre_edit_text.take();
                                    keystroke.key_char = compose.utf8();
                                    if let Some(keysym) = compose.keysym() {
                                        keystroke.key = xkb::keysym_get_name(keysym);
                                    }
                                }
                                xkb::Status::Cancelled => {
                                    let pre_edit = state.pre_edit_text.take();
                                    let new_pre_edit = Keystroke::underlying_dead_key(keysym);
                                    state.pre_edit_text = new_pre_edit.clone();
                                    drop(state);
                                    if let Some(pre_edit) = pre_edit {
                                        focused_window.handle_ime(ImeInput::InsertText(pre_edit));
                                    }
                                    if let Some(current_key) = new_pre_edit {
                                        focused_window.handle_ime(ImeInput::SetMarkedText(current_key));
                                    }
                                    compose.feed(keysym);
                                    keystroke.composing = compose.status() == xkb::Status::Composing;
                                    state = client.borrow_mut();
                                }
                                _ => {}
                            }
                            state.compose_state = Some(compose);
                        }
                        let input = PlatformInput::KeyDown(KeyDownEvent { keystroke: keystroke.clone(), is_held: false });

                        state.repeat.current_id += 1;
                        state.repeat.current_keycode = Some(physical);
                        state.repeat.current_keystroke = Some(keystroke.clone());

                        let rate = state.repeat.characters_per_second;
                        let id = state.repeat.current_id;
                        // Its own timer only where the compositor doesn't
                        // make the repeats (a rate of 0: they come as key
                        // events in the "repeated" state, below, decided
                        // with every key the compositor has in hand; this
                        // timer can't know of a release not yet sent, and
                        // typed a letter twice when app_server's loop was
                        // held past the repeat delay).
                        if rate > 0 {
                            state
                                .loop_handle
                                .insert_source(Timer::from_duration(state.repeat.delay), {
                                    let input = PlatformInput::KeyDown(KeyDownEvent { keystroke, is_held: true });
                                    move |_event, _metadata, this| {
                                        let mut client = this.get_client();
                                        let mut state = client.borrow_mut();
                                        let is_repeating = id == state.repeat.current_id && state.repeat.current_keycode.is_some() && state.keyboard_focused_window.is_some();

                                        if !is_repeating || rate == 0 {
                                            return TimeoutAction::Drop;
                                        }

                                        let focused_window = state.keyboard_focused_window.as_ref().unwrap().clone();

                                        drop(state);
                                        focused_window.handle_input_with_keycode(input.clone(), Some(physical));

                                        TimeoutAction::ToDuration(Duration::from_secs(1) / rate)
                                    }
                                })
                                .unwrap();
                        }

                        drop(state);
                        focused_window.handle_input_with_keycode(input, Some(physical));
                    }
                    // The compositor's repeat of the key held down: typed
                    // again as its press typed it.
                    wl_keyboard::KeyState::Repeated if !keysym.is_modifier_key() => {
                        let Some(physical) = state.repeat.current_keycode.filter(|k| k.code == key) else { return };
                        let keystroke = state.repeat.current_keystroke.clone().unwrap_or_else(|| Keystroke::from_xkb(keymap_state, state.modifiers, keycode));
                        drop(state);
                        focused_window.handle_input_with_keycode(PlatformInput::KeyDown(KeyDownEvent { keystroke, is_held: true }), Some(physical));
                    }
                    wl_keyboard::KeyState::Released if !keysym.is_modifier_key() => {
                        let input = PlatformInput::KeyUp(KeyUpEvent { keystroke: Keystroke::from_xkb(keymap_state, state.modifiers, keycode) });

                        let physical = if let Some(press) = state.repeat.current_keycode.filter(|k| k.code == key) {
                            state.repeat.current_keycode = None;
                            state.repeat.current_keystroke = None;
                            press
                        } else {
                            crate::platform::PhysicalKey { code: key, alt_as_text: false, both_controls: false, terminal_command: None }
                        };

                        drop(state);
                        focused_window.handle_input_with_keycode(input, Some(physical));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, text_input: &zwp_text_input_v3::ZwpTextInputV3, event: <zwp_text_input_v3::ZwpTextInputV3 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        if state.text_input.as_ref() != Some(text_input) {
            return;
        }
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.ime_surface = Some(surface.id());
                drop(state);
                this.enable_ime();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                state.ime_surface = None;
                drop(state);
                this.disable_ime();
            }
            zwp_text_input_v3::Event::CommitString { text } => state.pending_ime.commit = text,
            zwp_text_input_v3::Event::PreeditString { text, .. } => state.pending_ime.marked = text.filter(|s| !s.is_empty()),
            zwp_text_input_v3::Event::DeleteSurroundingText { before_length, after_length } => {
                state.pending_ime.remove = (before_length, after_length);
            }
            zwp_text_input_v3::Event::Done { serial } => {
                state.serial_tracker.update(SerialKind::InputMethod, serial);
                let pending = std::mem::take(&mut state.pending_ime);
                let Some(window) = state.keyboard_focused_window.clone() else { return };
                if state.ime_on.is_none() || state.ime_surface.as_ref() != Some(&window.surface().id()) {
                    return;
                }
                let was_composing = std::mem::replace(&mut state.composing, pending.marked.is_some());
                drop(state);
                pending.deliver(&window, was_composing);
            }
            _ => {}
        }
    }
}

fn linux_button(button: u32) -> Option<MouseButton> {
    // These values are coming from <linux/input-event-codes.h>.
    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    const BTN_MIDDLE: u32 = 0x112;
    const BTN_SIDE: u32 = 0x113;
    const BTN_EXTRA: u32 = 0x114;
    const BTN_FORWARD: u32 = 0x115;
    const BTN_BACK: u32 = 0x116;

    Some(match button {
        BTN_LEFT => MouseButton::Left,
        BTN_RIGHT => MouseButton::Right,
        BTN_MIDDLE => MouseButton::Middle,
        BTN_BACK | BTN_SIDE => MouseButton::Navigate(NavigationDirection::Back),
        BTN_FORWARD | BTN_EXTRA => MouseButton::Navigate(NavigationDirection::Forward),
        _ => return None,
    })
}

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod pointer_entry {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("protocols/olo-pointer-entry-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/olo-pointer-entry-v1.xml");
    pub(super) use olo_pointer_entry_v1::{Event, OloPointerEntryV1};
}

impl Dispatch<pointer_entry::OloPointerEntryV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &pointer_entry::OloPointerEntryV1, event: pointer_entry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let pointer_entry::Event::Stationary { surface, serial } = event;
        this.get_client().borrow_mut().stationary_entry = Some((surface.id(), serial));
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, wl_pointer: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let mut client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            wl_pointer::Event::Enter { serial, surface, surface_x, surface_y, .. } => {
                state.serial_tracker.update(SerialKind::MouseEnter, serial);
                state.mouse_location = Some(point(px(surface_x as f32), px(surface_y as f32)));
                let stationary = state.stationary_entry.take() == Some((surface.id(), serial));
                state.button_pressed = None;

                if let Some(window) = get_window(&mut state, &surface.id()) {
                    state.mouse_focused_window = Some(window.clone());

                    if state.enter_token.is_some() {
                        state.enter_token = None;
                    }
                    if let Some(style) = state.cursor_style {
                        if let CursorStyle::None = style {
                            let wl_pointer = state.wl_pointer.clone().expect("window is focused by pointer");
                            wl_pointer.set_cursor(serial, None, 0, 0);
                        } else if let Some(cursor_shape_device) = &state.cursor_shape_device {
                            cursor_shape_device.set_shape(serial, style.to_shape());
                        } else {
                            let scale = window.primary_output_scale();
                            state.cursor.set_icon(wl_pointer, serial, style.to_icon_names(), scale);
                        }
                    }
                    // Where the pointer came in is where it is: hover and
                    // the cursor follow from now, not from its first move
                    // (a window opened or brought forward under a still
                    // pointer: Olo's app_server enters it as it shows).
                    let event = MouseMoveEvent { position: point(px(surface_x as f32), px(surface_y as f32)), pressed_button: None, modifiers: state.modifiers };
                    let moved = if stationary { PlatformInput::MouseMove(event) } else { PlatformInput::PointerArrived(event) };
                    drop(state);
                    window.set_hovered(true);
                    window.handle_input(moved);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                if let Some(focused_window) = state.mouse_focused_window.clone() {
                    let input = PlatformInput::MouseExited(MouseExitEvent { position: state.mouse_location.unwrap(), pressed_button: state.button_pressed, modifiers: state.modifiers });
                    state.mouse_focused_window = None;
                    state.mouse_location = None;
                    state.button_pressed = None;

                    drop(state);
                    focused_window.handle_input(input);
                    focused_window.set_hovered(false);
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                if state.mouse_focused_window.is_none() {
                    return;
                }
                state.mouse_location = Some(point(px(surface_x as f32), px(surface_y as f32)));
                // app_server moves the pointer with the pen. The tablet
                // frame carries the same point and its pressure together.
                if state.button_pressed.is_none() && state.pens.values().any(|pen| pen.down) {
                    return;
                }

                if let Some(window) = state.mouse_focused_window.clone() {
                    if state.keyboard_focused_window.as_ref().is_some_and(|keyboard_window| window.ptr_eq(keyboard_window)) {
                        state.enter_token = None;
                    }
                    let event = MouseMoveEvent { position: state.mouse_location.unwrap(), pressed_button: state.button_pressed, modifiers: state.modifiers };
                    let input = PlatformInput::MouseMove(event);
                    drop(state);
                    window.handle_input(input);
                }
            }
            wl_pointer::Event::Button { serial, button, state: WEnum::Value(button_state), .. } => {
                state.serial_tracker.button(button_state, serial);
                let button = linux_button(button);
                let Some(button) = button else { return };
                if state.mouse_focused_window.is_none() {
                    return;
                }
                match button_state {
                    wl_pointer::ButtonState::Pressed => {
                        if let Some(window) = state.keyboard_focused_window.clone() {
                            if state.composing && state.text_input.is_some() {
                                drop(state);
                                // text_input_v3 don't have something like a reset function
                                this.disable_ime();
                                this.enable_ime();
                                window.handle_ime(ImeInput::UnmarkText);
                                state = client.borrow_mut();
                            } else if let (Some(text), Some(compose)) = (state.pre_edit_text.take(), state.compose_state.as_mut()) {
                                compose.reset();
                                drop(state);
                                window.handle_ime(ImeInput::InsertText(text));
                                state = client.borrow_mut();
                            }
                        }
                        let click_elapsed = state.click.last_click.elapsed();

                        if click_elapsed < DOUBLE_CLICK_INTERVAL
                            && state.click.last_mouse_button.is_some_and(|prev_button| prev_button == button)
                            && is_within_click_distance(state.click.last_location, state.mouse_location.unwrap())
                        {
                            state.click.current_count += 1;
                        } else {
                            state.click.current_count = 1;
                        }

                        state.click.last_click = Instant::now();
                        state.click.last_mouse_button = Some(button);
                        state.click.last_location = state.mouse_location.unwrap();

                        state.button_pressed = Some(button);

                        if let Some(window) = state.mouse_focused_window.clone() {
                            let input = PlatformInput::MouseDown(MouseDownEvent {
                                button,
                                position: state.mouse_location.unwrap(),
                                modifiers: state.modifiers,
                                click_count: state.click.current_count,
                                first_mouse: state.enter_token.take().is_some(),
                            });
                            drop(state);
                            window.handle_input(input);
                        }
                    }
                    wl_pointer::ButtonState::Released => {
                        state.button_pressed = None;

                        if let Some(window) = state.mouse_focused_window.clone() {
                            let input = PlatformInput::MouseUp(MouseUpEvent { button, position: state.mouse_location.unwrap(), modifiers: state.modifiers, click_count: state.click.current_count });
                            drop(state);
                            window.handle_input(input);
                        }
                    }
                    _ => {}
                }
            }

            // Axis Events
            wl_pointer::Event::AxisSource { axis_source: WEnum::Value(axis_source) } => {
                state.axis_source = axis_source;
            }
            wl_pointer::Event::Axis { axis: WEnum::Value(axis), value, .. } => {
                if state.axis_source == AxisSource::Wheel {
                    return;
                }
                let axis = if state.modifiers.shift { wl_pointer::Axis::HorizontalScroll } else { axis };
                let axis_modifier = match axis {
                    wl_pointer::Axis::VerticalScroll => state.vertical_modifier,
                    wl_pointer::Axis::HorizontalScroll => state.horizontal_modifier,
                    _ => 1.0,
                };
                state.scroll_event_received = true;
                let scroll_delta = state.continuous_scroll_delta.get_or_insert(point(px(0.0), px(0.0)));
                // Olo: the fingers' own distance (surface pixels, as the
                // egui kit), not three times it.
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        scroll_delta.y += px(value as f32 * axis_modifier);
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        scroll_delta.x += px(value as f32 * axis_modifier);
                    }
                    _ => unreachable!(),
                }
            }
            // Olo: the fingers lifted (or the glide after them ended).
            wl_pointer::Event::AxisStop { .. } => {
                state.scroll_stopped = true;
                state.scroll_event_received = true;
            }
            wl_pointer::Event::AxisDiscrete { axis: WEnum::Value(axis), discrete } => {
                state.scroll_event_received = true;
                let axis = if state.modifiers.shift { wl_pointer::Axis::HorizontalScroll } else { axis };
                let axis_modifier = match axis {
                    wl_pointer::Axis::VerticalScroll => state.vertical_modifier,
                    wl_pointer::Axis::HorizontalScroll => state.horizontal_modifier,
                    _ => 1.0,
                };

                let scroll_delta = state.discrete_scroll_delta.get_or_insert(point(0.0, 0.0));
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        scroll_delta.y += discrete as f32 * axis_modifier;
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        scroll_delta.x += discrete as f32 * axis_modifier;
                    }
                    _ => unreachable!(),
                }
            }
            wl_pointer::Event::AxisValue120 { axis: WEnum::Value(axis), value120 } => {
                state.scroll_event_received = true;
                let axis = if state.modifiers.shift { wl_pointer::Axis::HorizontalScroll } else { axis };
                let axis_modifier = match axis {
                    wl_pointer::Axis::VerticalScroll => state.vertical_modifier,
                    wl_pointer::Axis::HorizontalScroll => state.horizontal_modifier,
                    _ => unreachable!(),
                };

                let scroll_delta = state.discrete_scroll_delta.get_or_insert(point(0.0, 0.0));
                let wheel_percent = value120 as f32 / 120.0;
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        scroll_delta.y += wheel_percent * axis_modifier;
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        scroll_delta.x += wheel_percent * axis_modifier;
                    }
                    _ => unreachable!(),
                }
            }
            wl_pointer::Event::Frame => {
                if state.scroll_event_received {
                    state.scroll_event_received = false;
                    let continuous = state.continuous_scroll_delta.take();
                    let discrete = state.discrete_scroll_delta.take();
                    let stopped = std::mem::take(&mut state.scroll_stopped);
                    let wheel = matches!(state.axis_source, AxisSource::Wheel | AxisSource::WheelTilt);
                    let (Some(window), Some(position)) = (state.mouse_focused_window.clone(), state.mouse_location) else {
                        return;
                    };
                    let modifiers = state.modifiers;
                    if let Some(discrete) = discrete.filter(|_| wheel) {
                        // Olo: a wheel's notches eased in over the frames
                        // to come, as the egui kit's (48 points a notch).
                        drop(state);
                        window.add_wheel(point(discrete.x * WHEEL_NOTCH, discrete.y * WHEEL_NOTCH), position, modifiers, wl_pointer.version() >= 8);
                        return;
                    }
                    // Fingers on the touchpad, then (app_server's glide,
                    // as `Continuous`) the glide after them: each from its
                    // first move to its stop.
                    let mut out = Vec::new();
                    let kind = match state.axis_source {
                        AxisSource::Finger => crate::ScrollKind::Fingers,
                        AxisSource::Continuous => crate::ScrollKind::Glide,
                        _ => crate::ScrollKind::Wheel,
                    };
                    if let Some(continuous) = continuous.filter(|d| d.x != px(0.0) || d.y != px(0.0)) {
                        // Olo: the glide taking over from the fingers with
                        // no stop between: the fingers' scroll ends (they
                        // lifted), the glide's starts.
                        if state.scrolling && state.scroll_kind != kind {
                            out.push(ScrollWheelEvent { position, delta: ScrollDelta::Pixels(point(px(0.0), px(0.0))), modifiers, touch_phase: TouchPhase::Ended, kind: state.scroll_kind });
                            state.scrolling = false;
                        }
                        state.scroll_kind = kind;
                        let phase = if state.scrolling { TouchPhase::Moved } else { TouchPhase::Started };
                        state.scrolling = true;
                        out.push(ScrollWheelEvent { position, delta: ScrollDelta::Pixels(continuous), modifiers, touch_phase: phase, kind });
                    } else if let Some(discrete) = discrete {
                        let lines = point(discrete.x * SCROLL_LINES, discrete.y * SCROLL_LINES);
                        out.push(ScrollWheelEvent { position, delta: ScrollDelta::Lines(lines), modifiers, touch_phase: TouchPhase::Moved, kind: crate::ScrollKind::Wheel });
                    }
                    if stopped && std::mem::take(&mut state.scrolling) {
                        out.push(ScrollWheelEvent { position, delta: ScrollDelta::Pixels(point(px(0.0), px(0.0))), modifiers, touch_phase: TouchPhase::Ended, kind });
                    }
                    drop(state);
                    for e in out {
                        window.handle_input(PlatformInput::ScrollWheel(e));
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: <wp_fractional_scale_v1::WpFractionalScaleV1 as Proxy>::Event,
        surface_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        window.handle_fractional_scale_event(event);
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ObjectId> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, event: zxdg_toplevel_decoration_v1::Event, surface_id: &ObjectId, _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(window) = get_window(&mut state, surface_id) else {
            return;
        };

        drop(state);
        window.handle_toplevel_decoration_event(event);
    }
}

fn clipboard_changed(client: &RefCell<WaylandClientState>) {
    let callback = client.borrow_mut().common.callbacks.clipboard_changed.take();
    if let Some(mut callback) = callback {
        callback();
        client.borrow_mut().common.callbacks.clipboard_changed = Some(callback);
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &wl_data_device::WlDataDevice, event: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        match event {
            // Clipboard
            wl_data_device::Event::DataOffer { id: data_offer } => {
                state.data_offers.push(DataOffer::new(data_offer));
                if state.data_offers.len() > 2 {
                    // At most we store a clipboard offer and a drag and drop offer.
                    state.data_offers.remove(0).inner.destroy();
                }
            }
            wl_data_device::Event::Selection { id: data_offer } => {
                if let Some(offer) = data_offer {
                    let offer = state.data_offers.iter().find(|wrapper| wrapper.inner.id() == offer.id());
                    let offer = offer.cloned();
                    state.clipboard.set_offer(offer);
                } else {
                    state.clipboard.set_offer(None);
                }
                // Olo: what Paste would take changed (menus enable it).
                drop(state);
                clipboard_changed(&client);
            }

            // Drag and drop
            wl_data_device::Event::Enter { serial, surface, x, y, id: data_offer } => {
                state.serial_tracker.update(SerialKind::DataDevice, serial);
                let Some(data_offer) = data_offer else { return };
                let Some(drag_window) = get_window(&mut state, &surface.id()) else {
                    return;
                };
                let position = Point::new(x.into(), y.into());
                // Olo: what it is, for a window that takes drops itself
                // (`Window::accept_drop`): its types and what its source
                // allows; our own drag out's straight from what we gave.
                let from_us = state.drag_out.is_some();
                let types: Vec<String> = match &state.drag_out {
                    Some(out) => out.types.iter().map(|(t, _)| t.clone()).collect(),
                    None => state.data_offers.iter().find(|o| o.inner.id() == data_offer.id()).map(|o| o.mime_types().to_vec()).unwrap_or_default(),
                };
                // The drag owns its offer until the last read finishes. A new
                // selection or drag must not destroy it from the clipboard list.
                state.data_offers.retain(|o| o.inner.id() != data_offer.id());
                let source_actions = match &state.drag_out {
                    Some(out) => out.allowed,
                    None => state.offer_actions.get(&data_offer.id()).copied().unwrap_or(DndAction::Copy),
                };
                state.drag.data_offer = Some(data_offer.clone());
                state.drag.window = Some(drag_window.clone());
                state.drag.position = position;
                state.drag.types = types.clone();
                state.drag.selected_action = None;
                state.drag.serial = serial;
                state.drag.from_us = from_us;
                state.drag.accept = None;
                let mut offer = crate::DropOffer {
                    types,
                    copy: source_actions.contains(DndAction::Copy),
                    move_: source_actions.contains(DndAction::Move),
                    ask: source_actions.contains(DndAction::Ask),
                    from_us,
                    paths: Vec::new(),
                };
                // Wait for the window to find a target before advertising
                // an action. The file list can be read during negotiation.
                data_offer.accept(serial, None);
                if data_offer.version() >= 3 {
                    data_offer.set_actions(DndAction::empty(), DndAction::empty());
                }
                if from_us || !offer.has(FILE_LIST_MIME_TYPE) {
                    if let Some(out) = &state.drag_out {
                        offer.paths = out.types.iter().find(|(t, _)| t == FILE_LIST_MIME_TYPE).and_then(|(_, data)| local_uri_paths(data).ok()).map(Iterator::collect).unwrap_or_default();
                    }
                    drop(state);
                    drag_window.handle_input(PlatformInput::FileDrop(FileDropEvent::Offered { offer, position }));
                    return;
                }

                // A browser may include a web address with the picture.
                // Offer the bytes immediately. A local file list, if one
                // arrives before release, takes precedence.
                let picture = offer.copy && crate::dropped::contents_type(&offer.types).is_some();
                let pipe = Pipe::new().unwrap();
                data_offer.receive(FILE_LIST_MIME_TYPE.to_string(), unsafe { BorrowedFd::borrow_raw(pipe.write.as_raw_fd()) });
                let fd = pipe.read;
                drop(pipe.write);

                let read_task = state.common.background_executor.spawn(async {
                    let buffer = read_fd(fd)?;
                    let paths: SmallVec<[_; 2]> = local_uri_paths(&buffer)?.collect();
                    anyhow::Ok(paths)
                });

                let this = this.clone();
                let immediate = picture.then(|| {
                    let mut preview = offer.clone();
                    preview.types.retain(|t| t != FILE_LIST_MIME_TYPE);
                    (drag_window.clone(), preview)
                });
                state
                    .common
                    .foreground_executor
                    .spawn(async move {
                        let paths = match read_task.await {
                            Ok(paths) if picture && paths.is_empty() => return,
                            Ok(paths) => paths,
                            Err(err) => {
                                log::error!("error reading drag and drop pipe: {err:?}");
                                return;
                            }
                        };

                        // (Gone meanwhile, or another drag now.)
                        let position = {
                            let client = this.get_client();
                            let state = client.borrow();
                            if state.drag.data_offer.as_ref().map(|o| o.id()) != Some(data_offer.id()) {
                                return;
                            }
                            state.drag.position
                        };
                        offer.paths = paths.iter().cloned().collect();
                        drag_window.handle_input(PlatformInput::FileDrop(FileDropEvent::Offered { offer, position }));
                        if paths.is_empty() {
                            return;
                        }
                        drag_window.handle_input(PlatformInput::FileDrop(FileDropEvent::Entered { position, paths: crate::ExternalPaths(paths) }));
                    })
                    .detach();
                if let Some((window, offer)) = immediate {
                    drop(state);
                    window.handle_input(PlatformInput::FileDrop(FileDropEvent::Offered { offer, position }));
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                let Some(drag_window) = state.drag.window.clone() else {
                    return;
                };
                let position = Point::new(x.into(), y.into());
                state.drag.position = position;

                let input = PlatformInput::FileDrop(FileDropEvent::Pending { position });
                drop(state);
                drag_window.handle_input(input);
            }
            wl_data_device::Event::Leave => {
                let Some(drag_window) = state.drag.window.clone() else {
                    return;
                };
                if let Some(data_offer) = state.drag.data_offer.take() {
                    state.offer_actions.remove(&data_offer.id());
                    data_offer.destroy();
                }
                state.drag.window = None;
                state.drag.accept = None;

                let input = PlatformInput::FileDrop(FileDropEvent::Exited {});
                drop(state);
                drag_window.handle_input(input);
            }
            wl_data_device::Event::Drop => {
                let Some(drag_window) = state.drag.window.clone() else {
                    return;
                };
                let Some(data_offer) = state.drag.data_offer.take() else {
                    return;
                };
                state.offer_actions.remove(&data_offer.id());
                state.drag.window = None;
                // Olo: a window that takes drops itself: what it took,
                // read (our own drag's from what we gave), then handed it.
                use crate::platform::DropTarget;
                let mime = match state.drag.accept.take() {
                    Some(DropTarget::View(accept)) => {
                        let (types, from_us, position) = (std::mem::take(&mut state.drag.types), state.drag.from_us, state.drag.position);
                        let mime = accept.mime.clone();
                        let chosen = state.drag.selected_action.take();
                        let action = if accept.allow_copy && chosen == Some(crate::DragAction::Copy) { crate::DragAction::Copy } else { accept.action };
                        let dropped = move |data: Vec<u8>| crate::Dropped { target: accept.target.clone(), mime: accept.mime.clone(), data, action, position, types: types.clone(), from_us };
                        if from_us {
                            let data = state.drag_out.as_ref().and_then(|out| out.types.iter().find(|(t, _)| *t == mime)).map(|(_, d)| d.to_vec()).unwrap_or_default();
                            // Destroying an unfinished offer cancels the drag,
                            // even when the target read its own data.
                            if data_offer.version() >= 3 {
                                data_offer.finish();
                            }
                            data_offer.destroy();
                            drop(state);
                            drag_window.handle_input(PlatformInput::FileDrop(FileDropEvent::Dropped(dropped(data))));
                            return;
                        }
                        let pipe = Pipe::new().unwrap();
                        data_offer.receive(mime, unsafe { BorrowedFd::borrow_raw(pipe.write.as_raw_fd()) });
                        let fd = pipe.read;
                        drop(pipe.write);
                        let read = state.common.background_executor.spawn(async move { read_fd(fd) });
                        state
                            .common
                            .foreground_executor
                            .spawn(async move {
                                let data = read.await.unwrap_or_default();
                                if data_offer.version() >= 3 {
                                    data_offer.finish();
                                }
                                data_offer.destroy();
                                drag_window.handle_input(PlatformInput::FileDrop(FileDropEvent::Dropped(dropped(data))));
                            })
                            .detach();
                        return;
                    }
                    Some(DropTarget::Files(mime)) => mime,
                    None => {
                        data_offer.destroy();
                        drop(state);
                        drag_window.handle_input(PlatformInput::FileDrop(FileDropEvent::Exited));
                        return;
                    }
                };
                if mime != FILE_LIST_MIME_TYPE {
                    let position = state.drag.position;
                    let name = crate::dropped::named_file(&mime).unwrap_or_default();
                    let (released, send) = FileDropEvent::receiving(position, name);
                    let pipe = Pipe::new().unwrap();
                    data_offer.receive(mime, unsafe { BorrowedFd::borrow_raw(pipe.write.as_raw_fd()) });
                    let fd = pipe.read;
                    drop(pipe.write);
                    let read = state.common.background_executor.spawn(async move { read_fd(fd) });
                    state
                        .common
                        .foreground_executor
                        .spawn(async move {
                            let data = read.await;
                            if data_offer.version() >= 3 {
                                data_offer.finish();
                            }
                            data_offer.destroy();
                            match data {
                                Ok(data) if !data.is_empty() => {
                                    let _ = send.send(std::sync::Arc::new(data));
                                }
                                Ok(_) => {}
                                Err(err) => log::error!("error reading a file dropped by its contents: {err:?}"),
                            }
                        })
                        .detach();
                    drop(state);
                    drag_window.handle_input(PlatformInput::FileDrop(released));
                    return;
                }
                if data_offer.version() >= 3 {
                    data_offer.finish();
                }
                data_offer.destroy();

                let input = PlatformInput::FileDrop(FileDropEvent::Submit { position: state.drag.position });
                drop(state);
                drag_window.handle_input(input);
            }
            _ => {}
        }
    }

    event_created_child!(WaylandClientStatePtr, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, data_offer: &wl_data_offer::WlDataOffer, event: wl_data_offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        // Olo: what a drag's source allows, for a window that takes it.
        if let wl_data_offer::Event::SourceActions { source_actions } = event {
            if let wayland_client::WEnum::Value(actions) = source_actions {
                state.offer_actions.insert(data_offer.id(), actions);
            }
            return;
        }
        if let wl_data_offer::Event::Action { dnd_action } = event {
            if state.drag.data_offer.as_ref() == Some(data_offer) {
                state.drag.selected_action = drag_action(dnd_action.into_result().ok());
            }
            return;
        }
        if let wl_data_offer::Event::Offer { mime_type } = event {
            if let Some(offer) = state.data_offers.iter_mut().find(|wrapper| wrapper.inner.id() == data_offer.id()) {
                offer.add_mime_type(mime_type);
            }
        }
    }
}

fn drag_action(action: Option<DndAction>) -> Option<crate::DragAction> {
    match action {
        Some(DndAction::Copy) => Some(crate::DragAction::Copy),
        Some(DndAction::Move) => Some(crate::DragAction::Move),
        Some(DndAction::Ask) => Some(crate::DragAction::Ask),
        _ => None,
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, data_source: &wl_data_source::WlDataSource, event: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let client = this.get_client();
        let mut state = client.borrow_mut();

        // Olo: our drag out.
        if state.drag_out.as_ref().is_some_and(|d| &d.source == data_source) {
            match event {
                wl_data_source::Event::Send { mime_type, fd } => {
                    let bytes = state.drag_out.as_ref().and_then(|d| d.types.iter().find(|(t, _)| *t == mime_type)).map(|(_, b)| b.to_vec());
                    if let Some(bytes) = bytes {
                        state.clipboard.send_bytes(fd, bytes);
                    }
                }
                wl_data_source::Event::Action { dnd_action } => {
                    if let Some(d) = &mut state.drag_out {
                        d.action = drag_action(dnd_action.into_result().ok());
                    }
                }
                // Dropped and taken, or not: over.
                wl_data_source::Event::DndFinished | wl_data_source::Event::Cancelled => {
                    let finished = matches!(event, wl_data_source::Event::DndFinished);
                    if let Some(mut d) = state.drag_out.take() {
                        if let Some((surface, buffer, pool)) = d.icon.take() {
                            surface.destroy();
                            buffer.destroy();
                            pool.destroy();
                        }
                        d.source.destroy();
                        if let Some(done) = d.done.take() {
                            let _ = done.send(if finished { d.action } else { None });
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let done = |this: &mut WaylandClientStatePtr| {
                    let client = this.get_client();
                    let mut state = client.borrow_mut();
                    state.pastes -= 1;
                    state.stop_if_ready();
                };
                if state.clipboard.send(data_source, mime_type, fd, done) {
                    state.pastes += 1;
                }
            }
            wl_data_source::Event::Cancelled => {
                // Olo: something else was copied, or this copy was refused.
                // Quit and waiting for that, the app ends.
                let ended = state.clipboard.cancelled(data_source);
                if ended.over && state.lingering {
                    state.stop_once_read();
                }
                drop(state);
                if ended.changed {
                    clipboard_changed(&client);
                }
                if let Some(then) = ended.refused {
                    then(false);
                }
            }
            _ => {}
        }
    }
}

impl WaylandClientStatePtr {
    /// Olo: the output of this name, for a window to fill.
    pub fn output_named(&self, name: &str) -> Option<wl_output::WlOutput> {
        let client = self.0.upgrade()?;
        let state = client.try_borrow().ok()?;
        let (id, _) = state.outputs.iter().find(|(_, o)| o.name.as_deref() == Some(name))?;
        state.wl_outputs.get(id).cloned()
    }

    /// Olo: asks for an activation token for `surface` with the last
    /// press's serial; `done` gets it (on the main thread, later).
    /// Olo: `done` gets the handle of the window on `surface` once it's
    /// exported (`Window::export_handle`); dropped if it closes first.
    pub fn wait_for_export(&self, surface: ObjectId, done: Box<dyn FnOnce(Option<String>)>) {
        self.get_client().borrow_mut().export_requests.entry(surface).or_default().push(done);
    }

    /// Olo: a window closed: nothing waits for its handle any more.
    pub fn forget_export(&self, surface: &ObjectId) {
        self.get_client().borrow_mut().export_requests.remove(surface);
    }

    pub fn request_activation_token(&self, surface: &wl_surface::WlSurface, app_id: Option<String>, done: Box<dyn FnOnce(Option<String>)>) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let Some(activation) = state.globals.activation.clone() else {
            drop(state);
            return done(None);
        };
        let id = state.next_token_request;
        state.next_token_request += 1;
        state.token_requests.insert(id, done);
        let token = activation.get_activation_token(&state.globals.qh, id);
        let serial = state.serial_tracker.latest_press();
        token.set_serial(serial, &state.wl_seat);
        token.set_surface(surface);
        if let Some(app_id) = app_id {
            token.set_app_id(app_id);
        }
        token.commit();
    }
}

/// Olo: a token asked for with `request_activation_token`.
impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, u64> for WaylandClientStatePtr {
    fn event(this: &mut Self, token: &xdg_activation_token_v1::XdgActivationTokenV1, event: xdg_activation_token_v1::Event, id: &u64, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_activation_token_v1::Event::Done { token: made } = event {
            let client = this.get_client();
            let mut state = client.borrow_mut();
            if let Some(done) = state.token_requests.remove(id) {
                // (Called once the state is free: it may open windows.)
                state.common.foreground_executor.spawn(async move { done(Some(made)) }).detach();
            }
        }
        token.destroy();
    }
}

/// (Olo) Whether the connection's socket is hung up or in error, asked
/// without waiting.
fn hung_up(connection: &Connection) -> bool {
    use std::os::fd::{AsFd as _, AsRawFd as _};
    let mut fd = libc::pollfd { fd: connection.as_fd().as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one pollfd, no wait.
    unsafe { libc::poll(&mut fd, 1, 0) == 1 && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 }
}

/// (Olo) The compositor's connection. In an Olo session `WAYLAND_DISPLAY`
/// is olo-wlproxy's socket, which keeps outside programs' connections
/// alive across app_server restarts by replaying their objects; Olo's
/// own programs connect to app_server's direct socket beside it,
/// `olo-<display>-direct`, and come back by themselves (`ON_COMPOSITOR_LOST`: re-executed with their state). Through
/// the proxy a GPUI app kept its old configures, outputs and frame state
/// over a replay and was left with dead windows (2026-11-01).
fn connect() -> Result<Connection, wayland_client::ConnectError> {
    if std::env::var_os("OLO_SESSION").is_some()
        && let (Some(dir), Ok(display)) = (std::env::var_os("XDG_RUNTIME_DIR"), std::env::var("WAYLAND_DISPLAY"))
        && !display.starts_with('/')
    {
        let direct = std::path::Path::new(&dir).join(format!("olo-{display}-direct"));
        if let Ok(stream) = std::os::unix::net::UnixStream::connect(&direct) {
            return Connection::from_socket(stream);
        }
    }
    Connection::connect_to_env()
}

fn run_display_loop(event_loop: &mut EventLoop<'static, WaylandClientStatePtr>, state: &mut WaylandClientStatePtr, after_turn: impl FnMut(&mut WaylandClientStatePtr)) -> calloop::Result<()> {
    // A GPU worker can lose the device while the display is asleep
    // in poll. Give the normal end-of-turn check a chance to run.
    let signal = event_loop.get_signal();
    let _wake = blade_graphics::wake_on_device_loss(move || signal.wakeup());
    event_loop.run(None, state, after_turn)
}

/// Whether the event loop's error is its connection hanging up (the
/// compositor gone: a broken pipe, a reset) and nothing of its own.
fn loop_hung_up(e: &calloop::Error) -> bool {
    use std::io::ErrorKind as K;
    // (The loop wraps a source's own error, which is the Wayland source's
    // `calloop::Error::IoError`: looked for all the way down.)
    fn kind(e: &(dyn std::error::Error + 'static)) -> Option<K> {
        let mut at = Some(e);
        while let Some(e) = at {
            if let Some(io) = e.downcast_ref::<std::io::Error>() {
                return Some(io.kind());
            }
            match e.downcast_ref::<calloop::Error>() {
                Some(calloop::Error::IoError(io)) => return Some(io.kind()),
                Some(calloop::Error::OtherError(inner)) => return kind(inner.as_ref()),
                _ => {}
            }
            at = e.source();
        }
        None
    }
    let found = match e {
        calloop::Error::IoError(io) => Some(io.kind()),
        calloop::Error::OtherError(inner) => kind(inner.as_ref()),
        _ => None,
    };
    found.is_some_and(|k| matches!(k, K::BrokenPipe | K::ConnectionReset | K::ConnectionAborted | K::UnexpectedEof))
}

/// (Olo) The compositor's connection gone (hung up, or in protocol
/// error), or the GPU device lost (`gpu_device_lost`): told once to whoever asked (`Platform::on_compositor_lost`:
/// olo-kit re-executes the program with its state saved, and doesn't
/// come back), with no borrow held; then the loop stops. Nothing can
/// come of the connection again, and its socket, readable for ever,
/// would wake the loop at once each turn (a program outside a session,
/// where nobody re-executes, spun printing the error, 2026-11-01).
fn compositor_lost_check(state: &Rc<RefCell<WaylandClientState>>, ended: bool) {
    let (dead, gpu) = {
        let st = state.borrow();
        let gpu = crate::gpu_device_lost();
        // (`ended`: the loop is over, in an error: lost for certain.)
        (!st.lost && (ended || gpu || st.connection.protocol_error().is_some() || hung_up(&st.connection)), gpu)
    };
    if !dead {
        return;
    }
    state.borrow_mut().lost = true;
    // (The compositor's own word on what this program did wrong: kept, so
    // a program that starts again into the same error can give up.)
    if let Some(e) = state.borrow().connection.protocol_error() {
        crate::platform::note_protocol_error(format!("{} {}: {}", e.object_interface, e.code, e.message));
    }
    if gpu {
        // (A driver reset: the windows can't be drawn again, so the
        // program starts anew as it does for the compositor gone.)
        log::error!("the GPU device is lost");
    }
    let callback = state.borrow_mut().common.callbacks.compositor_lost.take();
    // (Said here only if nobody is told: whoever is says what it does
    // about it, olo-kit's "re-executing to reconnect".)
    if !gpu {
        if callback.is_some() {
            log::debug!("the compositor's connection is gone");
        } else {
            log::warn!("the compositor's connection is gone");
        }
    }
    // (A copy it never answered is on no clipboard.)
    let copies = state.borrow_mut().clipboard.never_answered();
    for then in copies {
        then(false);
    }
    let over = state.borrow_mut().clipboard.wait_over();
    for f in over {
        f(OnClipboard(state));
    }
    if let Some(mut f) = callback {
        f();
        state.borrow_mut().common.callbacks.compositor_lost = Some(f);
    }
    state.borrow().common.signal.stop();
}

#[cfg(test)]
mod swipe_tests {
    use super::{NavigationDirection, swiped_to};

    /// Three fingers or more, far enough and mostly sideways: to the
    /// right Back, to the left Forward, the other way round with natural
    /// swiping off; two fingers (a scroll), a short or a slanting swipe,
    /// or one the compositor called off (the pointer left the window
    /// mid-swipe), nothing.
    #[test]
    fn a_sideways_swipe_goes_back_or_forward() {
        assert_eq!(swiped_to(3, 120.0, 10.0, false, true), Some(NavigationDirection::Back));
        assert_eq!(swiped_to(4, -150.0, -30.0, false, true), Some(NavigationDirection::Forward));
        assert_eq!(swiped_to(3, 120.0, 10.0, false, false), Some(NavigationDirection::Forward));
        assert_eq!(swiped_to(4, -150.0, -30.0, false, false), Some(NavigationDirection::Back));
        assert_eq!(swiped_to(2, 300.0, 0.0, false, true), None);
        assert_eq!(swiped_to(3, 60.0, 0.0, false, false), None);
        assert_eq!(swiped_to(3, 120.0, 80.0, false, true), None);
        assert_eq!(swiped_to(3, 200.0, 0.0, true, true), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../../../../tools/dev/test_child.rs"]
mod test_child;

#[cfg(test)]
mod startup_tests;

#[cfg(test)]
mod hung_up_tests {
    use super::loop_hung_up;

    #[cfg(target_os = "linux")]
    #[test]
    fn losing_the_gpu_on_a_worker_wakes_an_idle_display() {
        use super::{Duration, EventLoop, Instant, TimeoutAction, Timer, WaylandClientStatePtr, run_display_loop};
        use std::{cell::Cell, rc::Rc};

        // Device loss lasts for the life of the process.
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = super::test_invocation::Invocation { marker: "OLO_TEST_IDLE_GPU_LOSS", test, args: &["--exact", test] };
        if !invocation.is_child() {
            let mut child = invocation.prepare(std::process::Command::new(std::env::current_exe().unwrap()).env_clear()).spawn().unwrap();
            assert!(super::test_child::wait(&mut child, Instant::now() + Duration::from_secs(10)).success());
            return;
        }

        for already_lost in [false, true] {
            let mut event_loop = EventLoop::try_new().unwrap();
            let signal = event_loop.get_signal();
            let expired = Rc::new(Cell::new(false));
            let guard = expired.clone();
            event_loop
                .handle()
                .insert_source(Timer::from_duration(Duration::from_secs(2)), move |_, _, _| {
                    guard.set(true);
                    TimeoutAction::Drop
                })
                .unwrap();
            let mut worker = None;
            if !already_lost {
                signal.wakeup();
            }
            run_display_loop(&mut event_loop, &mut WaylandClientStatePtr::detached(), |_| {
                if expired.get() || crate::gpu_device_lost() {
                    signal.stop();
                } else if worker.is_none() {
                    worker = Some(std::thread::spawn(crate::lose_gpu_device));
                }
            })
            .unwrap();
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            assert!(!expired.get(), "the display waited for another event after the GPU reset");
        }
    }

    /// The loop's error for a compositor that went is its source's broken
    /// pipe, wrapped as the loop wraps it (as the log printed it:
    /// `OtherError(IoError(Os { code: 32, kind: BrokenPipe … }))`); an
    /// error of another kind is its own.
    #[test]
    fn a_broken_pipe_is_the_compositor_going() {
        let io = |kind| std::io::Error::from(kind);
        let wrapped = |kind| calloop::Error::OtherError(Box::new(calloop::Error::IoError(io(kind))));
        assert!(loop_hung_up(&wrapped(std::io::ErrorKind::BrokenPipe)));
        assert!(loop_hung_up(&wrapped(std::io::ErrorKind::ConnectionReset)));
        assert!(loop_hung_up(&calloop::Error::IoError(io(std::io::ErrorKind::BrokenPipe))));
        assert!(loop_hung_up(&calloop::Error::OtherError(Box::new(io(std::io::ErrorKind::BrokenPipe)))));
        assert!(!loop_hung_up(&wrapped(std::io::ErrorKind::InvalidData)));
        assert!(!loop_hung_up(&calloop::Error::OtherError("something else".into())));
    }
}
