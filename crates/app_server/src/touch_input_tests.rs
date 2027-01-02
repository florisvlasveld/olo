use std::{
    io::{BufRead, BufReader, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    time::Instant,
};

use olo_protocol::{Event as OloEvent, EventKind, OutputInfo, Reply, Request};
use smithay::backend::input::TouchSlot;
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop, event_created_child,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
        wl_surface, wl_touch,
    },
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1, ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1}, ext_session_lock_v1::ExtSessionLockV1,
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1::ZwpConfinedPointerV1,
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{zwp_pointer_gesture_swipe_v1 as swipe, zwp_pointer_gestures_v1::ZwpPointerGesturesV1};
use wayland_protocols::wp::tablet::zv2::client::{zwp_tablet_manager_v2::ZwpTabletManagerV2, zwp_tablet_seat_v2 as pen_seat, zwp_tablet_tool_v2 as pen_tool, zwp_tablet_v2::ZwpTabletV2};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1::XdgActivationV1};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1::XdgDialogV1, xdg_wm_dialog_v1::XdgWmDialogV1};
use wayland_protocols::xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_icon::v1::client::{xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, xdg_toplevel_icon_v1::XdgToplevelIconV1};
use wayland_protocols::xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1};
use wayland_protocols_misc::server_decoration::client::{org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration, org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use super::*;
use crate::{
    input_thread::{Abs, Dev, Ev, Threaded, TouchAt, TouchOf, test_touch_device},
    state::ClientState,
};

use crate::test_panels::{HANG_GUARD, HEIGHT, Rig, WIDTH, isolated, ready};

impl Rig {
    pub(super) fn add(&mut self, device: &Dev) {
        let (output, capacity) = device.touch_info();
        self.state.touch_screen_added(device.touch_id(), output, capacity);
    }

    fn at(device: &Dev, slot: Option<u32>, fx: f64, fy: f64) -> Ev<TouchAt> {
        Ev { device: device.clone(), time: 1000, data: TouchAt { slot: TouchSlot::from(slot), at: Abs { x: fx, y: fy, fx, fy } } }
    }

    pub(super) fn down(&mut self, device: &Dev, slot: Option<u32>, fx: f64, fy: f64) {
        self.state.on_touch_down::<Threaded>(device.touch_id(), Self::at(device, slot, fx, fy));
        self.state.touch_frame();
    }

    pub(super) fn motion(&mut self, device: &Dev, slot: Option<u32>, fx: f64, fy: f64) {
        self.state.on_touch_motion::<Threaded>(device.touch_id(), Self::at(device, slot, fx, fy));
        self.state.touch_frame();
    }

    pub(super) fn up(&mut self, device: &Dev, slot: Option<u32>) {
        let event = Ev { device: device.clone(), time: 2000, data: TouchOf { slot: TouchSlot::from(slot) } };
        self.state.on_touch_up::<Threaded>(device.touch_id(), event);
        self.state.touch_frame();
    }

    pub(super) fn request_ok(&mut self, request: Request) -> BufReader<UnixStream> {
        let (reply, listener) = self.ask(&request);
        assert!(matches!(reply, Reply::Ok), "{request:?}: {reply:?}");
        listener
    }

    /// app_server's reply to `request`, and the connection it came on.
    pub(super) fn ask(&mut self, request: &Request) -> (Reply, BufReader<UnixStream>) {
        let stream = UnixStream::connect(olo_protocol::socket_path().unwrap()).unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut listener = BufReader::new(stream);
        // (In one write: whole settings, a few bytes at a time, fill the
        // socket before anything reads it.)
        let mut line = serde_json::to_vec(request).unwrap();
        line.push(b'\n');
        listener.get_mut().write_all(&line).unwrap();
        let reply = self.read_reply(&mut listener);
        (reply, listener)
    }

    fn read_reply(&mut self, listener: &mut BufReader<UnixStream>) -> Reply {
        let deadline = Instant::now() + HANG_GUARD;
        let mut line = String::new();
        loop {
            self.step();
            match listener.read_line(&mut line) {
                Ok(0) => panic!("the IPC connection closed before its reply"),
                Ok(_) if line.ends_with('\n') => return serde_json::from_str(&line).unwrap(),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
            assert!(Instant::now() < deadline, "hit the IPC reply hang guard");
        }
    }

    fn reported_touch(&mut self, listener: &mut BufReader<UnixStream>) -> [Option<bool>; 2] {
        let Reply::Event { event: OloEvent::OutputsChanged { outputs } } = self.read_reply(listener) else {
            panic!("Preferences' display subscription did not receive the change");
        };
        fn panel(outputs: &[OutputInfo], name: &str) -> Option<bool> {
            outputs.iter().find(|output| output.name == name).expect("the panel stays attached").touch
        }
        [panel(&outputs, "DSI-1"), panel(&outputs, "DSI-2")]
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Touch {
    Down(i32),
    Motion(i32),
    Up(i32),
    Cancel,
}

struct SeenOutput {
    wl: wl_output::WlOutput,
    name: String,
    geometry: Option<(i32, i32)>,
    logical: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    // The kit reads both positions at wl_output.done.
    published: Option<((i32, i32), (i32, i32))>,
}

#[derive(Default)]
struct Client {
    locker: Option<ExtSessionLockManagerV1>,
    lock_size: Option<(u32, u32)>,
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wayland_client::protocol::wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    icons: Option<XdgToplevelIconManagerV1>,
    tags: Option<XdgToplevelTagManagerV1>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    dialogs: Option<XdgWmDialogV1>,
    layers: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    inhibits: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    virtual_keyboards: Option<ZwpVirtualKeyboardManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    tablets: Option<(wl_registry::WlRegistry, u32)>,
    pen: Vec<Pen>,
    wants_touch: bool,
    frame: bool,
    manager: Option<ZxdgDecorationManagerV1>,
    kde: Option<OrgKdeKwinServerDecorationManager>,
    decoration: Option<ZxdgToplevelDecorationV1>,
    touch: Option<wl_touch::WlTouch>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_path: Vec<(&'static str, f64, f64)>,
    constraints: Option<ZwpPointerConstraintsV1>,
    gestures: Option<ZwpPointerGesturesV1>,
    swipe: Option<swipe::ZwpPointerGestureSwipeV1>,
    /// The swipe going on (fingers, how far across) and those that ended
    /// (fingers, how far across, whether called off).
    swiping: Option<(u32, f64)>,
    swipes: Vec<(u32, f64, bool)>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    activation_global: Option<(wl_registry::WlRegistry, u32)>,
    activation_token: Option<String>,
    key_press: Option<u32>,
    command_global: Option<(wl_registry::WlRegistry, u32)>,
    pending_command: Option<(wl_surface::WlSurface, u32, u32, bool, bool)>,
    command_focus: Option<wl_surface::WlSurface>,
    commands: Vec<(u32, bool, bool)>,
    /// How many times the keyboard came to its surface.
    enters: usize,
    keys: Vec<u32>,
    /// Each key that went down or came up (true: down).
    strokes: Vec<(u32, bool)>,
    /// Binds the seat at version 10, so app_server repeats the keys it
    /// holds (`key_repeat`), as the kit's client does.
    takes_repeats: bool,
    /// Each repeat app_server sent it of a key held.
    repeats: Vec<u32>,
    /// Whether the last of its requests for the keyboard was granted.
    /// Each time it was told that it captures the keyboard, or no longer.
    captured: Vec<bool>,
    modifiers: Vec<u32>,
    received: Vec<Touch>,
    touch_frames: usize,
    buttons: Vec<wl_pointer::ButtonState>,
    closes: usize,
    layer_closes: usize,
    layer_frames: usize,
    layer_hidden: bool,
    layer_size: Option<(u32, u32)>,
    synced: usize,
    outputs: std::collections::HashMap<u32, SeenOutput>,
    xdg_outputs: Option<ZxdgOutputManagerV1>,
    /// Draws at the size each configure asks (else always WIDTH x HEIGHT).
    follows: bool,
    asked: Option<(i32, i32)>,
    /// The serial of its last touch down, for a move or resize it asks
    /// for by touch (`ask_move`, `ask_resize`).
    touch_serial: Option<u32>,
    /// The serial of its last button press (`begin_pointer_drag`).
    pointer_serial: Option<u32>,
    /// Its last configure said it is being resized (`resizing`).
    resizing: bool,
    /// The size the last configure that settled it floating gave it
    /// (`own_size`).
    own: Option<(i32, i32)>,
    /// Answers no configure: it draws nothing more (`unmap_for_good`).
    stopped: bool,
    /// Destroys its decoration object as it answers its next configure,
    /// before it draws (`unmap_then_drop_decoration_at_ack`).
    drop_decoration_at_ack: bool,
    /// Makes a decoration object for this toplevel as it answers its next
    /// configure, asking for Olo's frame, and destroys it before it draws
    /// (`drop_decoration_then_answer_making_another`).
    churn_decoration_at_ack: Option<xdg_toplevel::XdgToplevel>,
    /// Its last configure said it fills its display (`told`).
    fullscreen: bool,
    /// The frame its last decoration configure said it has
    /// (`decoration_mode`).
    decoration_mode: Option<zxdg_toplevel_decoration_v1::Mode>,
    data: Option<wl_data_device_manager::WlDataDeviceManager>,
    /// The drag-and-drop it began (`begin_touch_drag`), kept alive.
    dragged: Option<(wl_data_source::WlDataSource, wl_data_device::WlDataDevice)>,
    /// How many times its drag-and-drop's source was told it was
    /// cancelled, and dropped (`drag_ends`).
    drag_cancels: usize,
    drops: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            c.outputs.remove(&name);
        } else if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "xdg_activation_v1" => c.activation_global = Some((registry.clone(), name)),
                "olo_key_cancel_v1" => c.command_global = Some((registry.clone(), name)),
                "ext_session_lock_manager_v1" => c.locker = Some(registry.bind(name, 1, qh, ())),
                "wl_output" => {
                    let wl = registry.bind(name, version.min(4), qh, name);
                    c.outputs.insert(name, SeenOutput { wl, name: String::new(), geometry: None, logical: None, size: None, published: None });
                }
                "zxdg_output_manager_v1" => c.xdg_outputs = Some(registry.bind(name, 3, qh, ())),
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "xdg_toplevel_icon_manager_v1" => c.icons = Some(registry.bind(name, 1, qh, ())),
                "wl_subcompositor" => c.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "xdg_toplevel_tag_manager_v1" => c.tags = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.shell = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_dialog_v1" => c.dialogs = Some(registry.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => c.layers = Some(registry.bind(name, version.min(4), qh, ())),
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => c.inhibits = Some(registry.bind(name, 1, qh, ())),
                "zwp_virtual_keyboard_manager_v1" => c.virtual_keyboards = Some(registry.bind(name, 1, qh, ())),
                "zxdg_decoration_manager_v1" if c.frame => c.manager = Some(registry.bind(name, 1, qh, ())),
                "org_kde_kwin_server_decoration_manager" => c.kde = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, version.min(if c.takes_repeats { 10 } else { 5 }), qh, ())),
                "zwp_pointer_constraints_v1" => c.constraints = Some(registry.bind(name, 1, qh, ())),
                "zwp_tablet_manager_v2" => c.tablets = Some((registry.clone(), name)),
                "zwp_pointer_gestures_v1" => c.gestures = Some(registry.bind(name, 1, qh, ())),
                "wl_data_device_manager" => c.data = Some(registry.bind(name, version.min(3), qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Client {
    fn event(c: &mut Self, _: &wl_output::WlOutput, event: wl_output::Event, global: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(seen) = c.outputs.get_mut(global) else { return };
        match event {
            wl_output::Event::Geometry { x, y, .. } => seen.geometry = Some((x, y)),
            wl_output::Event::Name { name } => seen.name = name,
            wl_output::Event::Done => seen.published = seen.geometry.zip(seen.logical),
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore ZxdgOutputManagerV1);
delegate_noop!(Client: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Client: ignore ZwpVirtualKeyboardV1);

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for Client {
    fn event(c: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, event: zxdg_output_v1::Event, global: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(seen) = c.outputs.get_mut(global) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => seen.logical = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => seen.size = Some((width, height)),
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Client {
    fn event(c: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: wayland_client::WEnum::Value(caps) } = event {
            if c.frame && c.keyboard.is_none() && caps.contains(wl_seat::Capability::Keyboard) {
                c.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if c.wants_touch && c.touch.is_none() && caps.contains(wl_seat::Capability::Touch) {
                c.touch = Some(seat.get_touch(qh, ()));
            }
            if !c.wants_touch && c.pointer.is_none() && caps.contains(wl_seat::Capability::Pointer) {
                let pointer = seat.get_pointer(qh, ());
                c.swipe = c.gestures.as_ref().map(|g| g.get_swipe_gesture(&pointer, qh, ()));
                c.pointer = Some(pointer);
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Client {
    fn event(c: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Enter { surface, keys, .. } => {
                c.command_focus = Some(surface);
                c.enters += 1;
                c.keys.extend(keys.as_chunks::<4>().0.iter().copied().map(u32::from_ne_bytes));
            }
            wl_keyboard::Event::Leave { .. } => {
                assert!(c.pending_command.is_none());
                c.command_focus = None;
            }
            wl_keyboard::Event::Key { key, state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Repeated), .. } => c.repeats.push(key),
            wl_keyboard::Event::Key { serial, key, state, .. } => {
                if state == wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed) {
                    c.key_press = Some(serial);
                }
                if let Some((surface, expected, code, control, shift)) = c.pending_command.take() {
                    assert_eq!(c.command_focus.as_ref(), Some(&surface));
                    assert_eq!((serial, key), (expected, code));
                    assert_eq!(state, wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed));
                    c.commands.push((key, control, shift));
                }
                c.keys.push(key);
                c.strokes.push((key, state == wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed)));
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => c.modifiers.push(mods_depressed),
            _ => {}
        }
    }
}

#[derive(Debug, PartialEq)]
enum Pen {
    Enter,
    Leave,
    Pressure(u32),
    Down,
    Up,
    Frame,
}

delegate_noop!(Client: ignore ZwpTabletManagerV2);
delegate_noop!(Client: ignore ZwpTabletV2);

impl Dispatch<pen_seat::ZwpTabletSeatV2, ()> for Client {
    fn event(_: &mut Self, _: &pen_seat::ZwpTabletSeatV2, _: pen_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}

    event_created_child!(Client, pen_seat::ZwpTabletSeatV2, [
        pen_seat::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        pen_seat::EVT_TOOL_ADDED_OPCODE => (pen_tool::ZwpTabletToolV2, ()),
    ]);
}

impl Dispatch<pen_tool::ZwpTabletToolV2, ()> for Client {
    fn event(c: &mut Self, _: &pen_tool::ZwpTabletToolV2, event: pen_tool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.pen.push(match event {
            pen_tool::Event::ProximityIn { .. } => Pen::Enter,
            pen_tool::Event::ProximityOut => Pen::Leave,
            pen_tool::Event::Pressure { pressure } => Pen::Pressure(pressure),
            pen_tool::Event::Down { .. } => Pen::Down,
            pen_tool::Event::Up => Pen::Up,
            pen_tool::Event::Frame { .. } => Pen::Frame,
            _ => return,
        });
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for Client {
    fn event(c: &mut Self, _: &wl_touch::WlTouch, event: wl_touch::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_touch::Event::Down { serial, id, .. } => {
                c.touch_serial = Some(serial);
                c.received.push(Touch::Down(id));
            }
            wl_touch::Event::Motion { id, .. } => c.received.push(Touch::Motion(id)),
            wl_touch::Event::Up { id, .. } => c.received.push(Touch::Up(id)),
            wl_touch::Event::Cancel => c.received.push(Touch::Cancel),
            wl_touch::Event::Frame => c.touch_frames += 1,
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(c: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter { surface_x, surface_y, .. } => c.pointer_path.push(("enter", surface_x, surface_y)),
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => c.pointer_path.push(("move", surface_x, surface_y)),
            wl_pointer::Event::Button { serial, state: wayland_client::WEnum::Value(state), .. } => {
                if state == wl_pointer::ButtonState::Pressed {
                    c.pointer_serial = Some(serial);
                }
                c.buttons.push(state);
            }
            _ => {}
        }
    }
}

impl Dispatch<swipe::ZwpPointerGestureSwipeV1, ()> for Client {
    fn event(c: &mut Self, _: &swipe::ZwpPointerGestureSwipeV1, event: swipe::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            swipe::Event::Begin { fingers, .. } => c.swiping = Some((fingers, 0.0)),
            swipe::Event::Update { dx, .. } => {
                if let Some((_, across)) = &mut c.swiping {
                    *across += dx;
                }
            }
            swipe::Event::End { cancelled, .. } => {
                let (fingers, across) = c.swiping.take().expect("a swipe ended that never began");
                c.swipes.push((fingers, across, cancelled != 0));
            }
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore ZwpPointerGesturesV1);
delegate_noop!(Client: ignore ZwpPointerConstraintsV1);
delegate_noop!(Client: ignore ZwpConfinedPointerV1);

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.synced += 1;
    }
}

struct LayerFrame;

impl Dispatch<wl_callback::WlCallback, LayerFrame> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &LayerFrame, _: &Connection, _: &QueueHandle<Self>) {
        c.layer_frames += 1;
    }
}

delegate_noop!(Client: ignore XdgActivationV1);

impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ()> for Client {
    fn event(c: &mut Self, request: &xdg_activation_token_v1::XdgActivationTokenV1, event: xdg_activation_token_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            c.activation_token = Some(token);
            request.destroy();
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, shell: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, wl_surface::WlSurface> for Client {
    fn event(c: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, surface: &wl_surface::WlSurface, _: &Connection, qh: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            if c.stopped {
                return;
            }
            xdg.ack_configure(serial);
            if std::mem::take(&mut c.drop_decoration_at_ack)
                && let Some(decoration) = c.decoration.take()
            {
                decoration.destroy();
            }
            if let Some(toplevel) = c.churn_decoration_at_ack.take() {
                let decoration = c.manager.as_ref().unwrap().get_toplevel_decoration(&toplevel, qh, ());
                decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
                decoration.destroy();
            }
            let (w, h) = c.asked.filter(|&(w, h)| c.follows && w > 0 && h > 0).unwrap_or((WIDTH, HEIGHT));
            let file = tempfile::tempfile().unwrap();
            let size = w * h * 4;
            file.set_len(size as u64).unwrap();
            let pool = c.shm.as_ref().unwrap().create_pool(file.as_fd(), size, qh, ());
            let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ());
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, wl_surface::WlSurface> for Client {
    fn event(c: &mut Self, layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event, surface: &wl_surface::WlSurface, _: &Connection, qh: &QueueHandle<Self>) {
        if let zwlr_layer_surface_v1::Event::Closed = event {
            c.layer_closes += 1;
        } else if let zwlr_layer_surface_v1::Event::Configure { serial, width, height } = event {
            layer.ack_configure(serial);
            if c.layer_hidden {
                return;
            }
            let (w, h) = if width > 0 && height > 0 { (width as i32, height as i32) } else { (WIDTH, HEIGHT) };
            let file = tempfile::tempfile().unwrap();
            let size = w * h * 4;
            file.set_len(size as u64).unwrap();
            let pool = c.shm.as_ref().unwrap().create_pool(file.as_fd(), size, qh, ());
            let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ());
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
            c.layer_size = Some((width, height));
        }
    }
}

delegate_noop!(Client: ignore XdgWmDialogV1);
delegate_noop!(Client: ignore XdgDialogV1);
delegate_noop!(Client: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Client: ignore ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(Client: ignore OrgKdeKwinServerDecorationManager);
delegate_noop!(Client: ignore OrgKdeKwinServerDecoration);

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for Client {
    fn event(c: &mut Self, _: &ZwpKeyboardShortcutsInhibitorV1, event: zwp_keyboard_shortcuts_inhibitor_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        c.captured.push(matches!(event, zwp_keyboard_shortcuts_inhibitor_v1::Event::Active));
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wayland_client::protocol::wl_region::WlRegion);
delegate_noop!(Client: ignore wayland_client::protocol::wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: ignore wayland_client::protocol::wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore ExtSessionLockManagerV1);
delegate_noop!(Client: ignore ExtSessionLockV1);
impl Dispatch<ExtSessionLockSurfaceV1, ()> for Client {
    fn event(c: &mut Self, surface: &ExtSessionLockSurfaceV1, event: ext_session_lock_surface_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let ext_session_lock_surface_v1::Event::Configure { serial, width, height } = event {
            surface.ack_configure(serial);
            c.lock_size = Some((width, height));
        }
    }
}
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore XdgToplevelIconManagerV1);
delegate_noop!(Client: ignore XdgToplevelIconV1);
delegate_noop!(Client: ignore XdgToplevelTagManagerV1);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore ZxdgDecorationManagerV1);
delegate_noop!(Client: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Client: ignore wl_data_offer::WlDataOffer);

impl Dispatch<ZxdgToplevelDecorationV1, ()> for Client {
    fn event(c: &mut Self, _: &ZxdgToplevelDecorationV1, event: zxdg_toplevel_decoration_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            c.decoration_mode = mode.into_result().ok();
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for Client {
    fn event(c: &mut Self, _: &wl_data_source::WlDataSource, event: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_data_source::Event::Cancelled => c.drag_cancels += 1,
            wl_data_source::Event::DndDropPerformed => c.drops += 1,
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Client {
    fn event(_: &mut Self, _: &wl_data_device::WlDataDevice, _: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}

    event_created_child!(Client, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_positioner::XdgPositioner);
delegate_noop!(Client: ignore xdg_popup::XdgPopup);

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
    fn event(c: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            xdg_toplevel::Event::Close => c.closes += 1,
            xdg_toplevel::Event::Configure { width, height, states } => {
                c.asked = Some((width, height));
                let said = |state: xdg_toplevel::State| states.as_chunks::<4>().0.iter().any(|b| u32::from_ne_bytes(*b) == state as u32);
                c.resizing = said(xdg_toplevel::State::Resizing);
                c.fullscreen = said(xdg_toplevel::State::Fullscreen);
                if width > 0 && height > 0 && !c.resizing && !said(xdg_toplevel::State::Maximized) && !said(xdg_toplevel::State::Fullscreen) {
                    c.own = Some((width, height));
                }
            }
            _ => {}
        }
    }
}

pub(crate) struct Window {
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
    _surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
}

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod shortcut_wire {
    use wayland_client::{self, protocol::*};
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-key-cancel-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../interface/protocols/olo-key-cancel-v1.xml");
}

use shortcut_wire::olo_key_cancel_v1::{self as shortcuts, OloKeyCancelV1};

impl Dispatch<OloKeyCancelV1, ()> for Client {
    fn event(c: &mut Self, _: &OloKeyCancelV1, event: shortcuts::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let shortcuts::Event::TerminalCommand { surface, serial, key, control, shift } = event {
            assert!(c.pending_command.replace((surface, serial, key, control != 0, shift != 0)).is_none());
        }
    }
}

#[test]
fn only_the_focused_terminal_with_version_two_receives_a_command_notice() {
    isolated("input_handler::touch_input_tests::only_the_focused_terminal_with_version_two_receives_a_command_notice", || {
        let mut rig = Rig::start();
        let bind = |rig: &mut Rig, window: &mut Window, version| {
            let (registry, name) = window.client.command_global.as_ref().unwrap();
            let binding: OloKeyCancelV1 = registry.bind(*name, version, &window.queue.handle(), ());
            window.sync(rig);
            binding
        };
        let mut old = Window::framed(&mut rig, 0);
        old.app_id(&mut rig, "olo.terminal");
        let first = rig.state.all_windows().pop().unwrap();
        let _old = bind(&mut rig, &mut old, 1);
        let mut new = Window::framed(&mut rig, 1);
        new.app_id(&mut rig, "olo.rex");
        let second = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.rex").unwrap();
        let _new = bind(&mut rig, &mut new, 2);
        rig.state.focus_window(&first);
        rig.state.press_physical(&[125, 46]);
        let copy = [(97, true), (42, true), (46, true), (46, false), (42, false), (97, false)];
        assert_eq!(old.take_strokes(&mut rig), copy, "the old terminal still needs Ctrl+Shift+C");
        assert!(old.client.commands.is_empty());
        rig.state.focus_window(&second);
        rig.state.press_physical(&[125, 46]);
        assert_eq!(new.take_strokes(&mut rig), copy);
        rig.state.press_physical(&[125, 42, 34]);
        rig.state.press_physical(&[54, 125, 34]);
        rig.state.press_physical(&[29, 125, 42, 47]);
        rig.state.focus_window(&first);
        rig.state.press_physical(&[125, 34]);
        old.sync(&mut rig);
        new.sync(&mut rig);
        assert!(old.client.commands.is_empty() && old.client.pending_command.is_none());
        assert_eq!(std::mem::take(&mut new.client.commands), [(46, false, false), (34, false, true), (34, false, true), (47, true, true)]);
        new.app_id(&mut rig, "olo.test.editor");
        rig.state.focus_window(&second);
        rig.state.press_physical(&[125, 46]);
        new.sync(&mut rig);
        assert!(new.client.commands.is_empty() && new.client.pending_command.is_none());
    });
}

/// A client that predates Olo's pointer entry event recognises a real
/// move by the motion after enter. Ending a grab at rest sends only enter.
#[test]
fn restoring_pointer_focus_after_a_drag_does_not_signal_another_move() {
    use olo_protocol::SyntheticEvent::{Button, Move};
    isolated("input_handler::touch_input_tests::restoring_pointer_focus_after_a_drag_does_not_signal_another_move", || {
        let mut rig = Rig::start();
        let mut first = Window::on_panel(&mut rig, 0, false);
        let mut second = Window::on_panel(&mut rig, 1, false);
        let left = || Move { x: 100., y: 120. };
        assert!(rig.state.synthetic_input(left()));
        first.sync(&mut rig);
        second.sync(&mut rig);
        first.client.pointer_path.clear();
        second.client.pointer_path.clear();
        let button = |pressed| Button { button: 0x110, pressed };
        for event in [button(true), Move { x: f64::from(WIDTH + 100), y: 120. }] {
            assert!(rig.state.synthetic_input(event));
        }
        // Cancel the grab as app_server does when it puts a menu away.
        // A normal click release leaves focus unchanged until repoint.
        let pointer = rig.state.pointer.clone();
        assert!(pointer.is_grabbed());
        pointer.unset_grab(&mut rig.state, smithay::utils::SERIAL_COUNTER.next_serial(), smithay::backend::input::InputTime::now());
        pointer.frame(&mut rig.state);
        assert!(rig.state.synthetic_input(button(false)));
        first.sync(&mut rig);
        first.client.pointer_path.clear();
        assert!(rig.state.synthetic_input(left()));
        first.sync(&mut rig);
        second.sync(&mut rig);
        assert_eq!(first.client.pointer_path, [("enter", 100., 120.), ("move", 100., 120.)]);
        assert_eq!(second.client.pointer_path, [("enter", 100., 120.)]);
    });
}

#[test]
fn releasing_a_kde_frame_keeps_only_the_frame_xdg_still_asks_for() {
    isolated("input_handler::touch_input_tests::releasing_a_kde_frame_keeps_only_the_frame_xdg_still_asks_for", || {
        let mut rig = Rig::start();
        let mut frames = Vec::new();
        for xdg in [false, true] {
            let mut app = if xdg { Window::framed(&mut rig, 1) } else { Window::on_panel(&mut rig, 0, false) };
            let window = rig.state.space.elements().find(|w| w.app_id() == format!("olo.test.touch-{}", u8::from(xdg))).unwrap().clone();
            let kde = app.client.kde.as_ref().unwrap().create(&app._surface, &app.queue.handle(), ());
            app.sync(&mut rig);
            assert!(window.decorated());
            if !xdg {
                rig.request_ok(Request::Minimize { id: window.id() });
            }
            kde.release();
            app.sync(&mut rig);
            frames.push(window.decorated());
        }
        assert_eq!(frames, [false, true], "a minimized window dropped its frame and the other kept its XDG frame");
    });
}

#[test]
fn a_menu_press_can_raise_its_panel_once_as_the_popup_closes() {
    isolated("input_handler::touch_input_tests::a_menu_press_can_raise_its_panel_once_as_the_popup_closes", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let owner = rig.state.all_windows().pop().unwrap();
        let qh = app.queue.handle();
        let (registry, name) = app.client.activation_global.as_ref().unwrap();
        let activation: XdgActivationV1 = registry.bind(*name, 1, &qh, ());

        // An existing panel on the same Wayland connection as the workspace.
        let panel = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = app.client.shell.as_ref().unwrap().get_xdg_surface(&panel, &qh, panel.clone());
        let top = xdg.get_toplevel(&qh, ());
        top.set_app_id(owner.app_id());
        panel.commit();
        app.sync(&mut rig);
        app.sync(&mut rig);
        rig.state.focus_window(&owner);
        let menu = app.open_menu(&mut rig);
        assert_eq!(app.client.command_focus.as_ref(), Some(&menu.surface));
        rig.state.press_physical(&[57]); // Space
        app.sync(&mut rig);

        let serial = app.client.key_press.expect("Space reached the popup");
        let workspace = app._surface.clone();
        let mut token = |target: &wl_surface::WlSurface| {
            let request = activation.get_activation_token(&qh, ());
            request.set_serial(serial, app.client.seat.as_ref().unwrap());
            request.set_surface(target);
            request.commit();
            app.sync(&mut rig);
            app.client.activation_token.take().unwrap()
        };
        let first = token(&panel);
        let second = token(&workspace);

        // One flush puts the activation between popup destruction and
        // the idle callback that returns the keyboard to the workspace.
        menu.destroy();
        activation.activate(first, &panel);
        app.sync(&mut rig);
        assert_eq!(app.client.command_focus.as_ref(), Some(&panel), "the panel should get the keyboard");
        activation.activate(second, &workspace);
        app.sync(&mut rig);
        assert_eq!(app.client.command_focus.as_ref(), Some(&panel), "a second token spent the same Space press");
    });
}

#[test]
fn minimizing_windows_leaves_only_a_visible_windows_menu_grab() {
    isolated("input_handler::touch_input_tests::minimizing_windows_leaves_only_a_visible_windows_menu_grab", || {
        let mut rig = Rig::start();
        let mut owner = Window::framed(&mut rig, 0);
        let _keeper = Window::framed(&mut rig, 1);
        let _background = Window::framed(&mut rig, 3);
        let id = |app: &str| rig.state.space.elements().find(|w| w.app_id() == app).unwrap().id();
        let (owner_id, above, background) = (id("olo.test.touch-0"), id("olo.test.touch-1"), id("olo.test.touch-3"));
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        rig.request_ok(Request::SetOnTop { id: above, on: Some(true) });
        rig.request_ok(Request::Activate { id: owner_id });

        let menu = owner.open_menu(&mut rig);
        let popup = keyboard.current_focus();
        let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
        let focused: Vec<_> = windows.iter().filter(|w| w.focused).map(|w| w.id).collect();
        assert_eq!(focused, [owner_id], "a window keeps focus in the list while its menu has the keyboard");
        rig.request_ok(Request::Minimize { id: background });
        let kept_menu = keyboard.current_focus() == popup && keyboard.is_grabbed() && rig.state.pointer.is_grabbed();
        rig.request_ok(Request::Minimize { id: owner_id });
        let handed_off = rig.state.focused_window().map(|w| w.id()) == Some(above) && !keyboard.is_grabbed() && !rig.state.pointer.is_grabbed();
        owner.close_menu(&mut rig, menu);

        rig.request_ok(Request::Activate { id: owner_id });
        rig.request_ok(Request::Minimize { id: above });
        let menu = owner.open_menu(&mut rig);
        rig.request_ok(Request::Minimize { id: owner_id });
        let cleared = keyboard.current_focus().is_none() && !keyboard.is_grabbed() && !rig.state.pointer.is_grabbed();
        owner.close_menu(&mut rig, menu);

        assert_eq!((kept_menu, handed_off, cleared), (true, true, true), "minimize keeps another window's menu, passes focus after hiding its owner, and clears focus when nothing remains");
    });
}

#[test]
fn a_clipboard_helper_returns_the_keyboard_unless_someone_else_has_it() {
    isolated("input_handler::touch_input_tests::a_clipboard_helper_returns_the_keyboard_unless_someone_else_has_it", || {
        let mut rig = Rig::start();
        let mut previous = Window::framed(&mut rig, 0);
        let _typing = Window::framed(&mut rig, 1);
        let id = |app: &str| rig.state.space.elements().find(|w| w.app_id() == app).unwrap().id();
        let (before, editor) = (id("olo.test.touch-0"), id("olo.test.touch-1"));
        for moved in [false, true] {
            let mut helper = Window::framed(&mut rig, 2);
            rig.request_ok(Request::Activate { id: before });
            helper.app_id(&mut rig, "io.github.bugaevc.wl-clipboard");
            assert!(rig.state.focused_window().is_none(), "the helper takes the keyboard off screen");
            if moved {
                rig.request_ok(Request::Activate { id: editor });
            }
            previous.take_enters(&mut rig);
            helper.accept_close(&mut rig);
            rig.step();
            let expected = if moved { editor } else { before };
            assert_eq!(rig.state.focused_window().map(|w| w.id()), Some(expected));
            assert_eq!(previous.take_enters(&mut rig), usize::from(!moved));
        }
    });
}

#[test]
fn closing_a_layer_menu_skips_the_window_minimized_while_it_was_open() {
    isolated("input_handler::touch_input_tests::closing_a_layer_menu_skips_the_window_minimized_while_it_was_open", || {
        use zwlr_layer_surface_v1::KeyboardInteractivity;

        let mut rig = Rig::start();
        let mut previous = Window::framed(&mut rig, 0);
        let _fallback = Window::framed(&mut rig, 1);
        let id = |app: &str| rig.state.space.elements().find(|w| w.app_id() == app).unwrap().id();
        let (previous_id, fallback_id) = (id("olo.test.touch-0"), id("olo.test.touch-1"));
        let mut layer = KeyboardLayer::open_with_keyboard(&mut rig, "test-menu", KeyboardInteractivity::None);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let mut results = Vec::new();

        for (expected, unmap) in [(Some(fallback_id), false), (None, false), (None, true)] {
            if expected.is_none() && !unmap {
                rig.request_ok(Request::Minimize { id: fallback_id });
            }
            rig.request_ok(Request::Activate { id: previous_id });
            previous.take_enters(&mut rig);
            let menu = Menu::new(&layer.client, &layer.queue.handle(), None);
            layer.layer.get_popup(&menu.popup);
            menu.grab(&layer.client);
            layer.sync(&mut rig);
            layer.sync(&mut rig);
            let popup = keyboard.current_focus();
            assert!(matches!(popup, Some(crate::focus::KeyboardFocusTarget::Popup(_))));

            if unmap {
                previous.unmap_for_good(&mut rig);
            } else {
                rig.request_ok(Request::Minimize { id: previous_id });
            }
            assert_eq!(keyboard.current_focus(), popup);
            assert!(keyboard.is_grabbed() && rig.state.pointer.is_grabbed(), "the layer menu keeps both grabs while it is open");
            menu.destroy();
            layer.sync(&mut rig);
            rig.step();

            let returned = rig.state.focused_window().map(|w| w.id());
            let enters = previous.take_enters(&mut rig);
            results.push((returned, keyboard.current_focus().is_none(), enters));
        }
        assert_eq!(results, [(Some(fallback_id), false, 0), (None, true, 0), (None, true, 0)], "the closing menu gives focus only to a remaining window");
    });
}

impl Window {
    pub(super) fn on_panel(rig: &mut Rig, n: i32, wants_touch: bool) -> Self {
        Self::open(rig, n, wants_touch, false)
    }

    pub(crate) fn framed(rig: &mut Rig, n: i32) -> Self {
        Self::open(rig, n, false, true)
    }

    /// A framed window of process `pid`, not the test's own.
    pub(crate) fn framed_by(rig: &mut Rig, n: i32, pid: u32) -> Self {
        Self::open_as(rig, n, false, true, ClientState { pid: Some(pid as i32), ..ClientState::default() })
    }

    /// Framed, and taking touch as touch.
    pub(super) fn framed_touch(rig: &mut Rig, n: i32) -> Self {
        Self::open(rig, n, true, true)
    }

    /// Framed, with a keyboard of version 10: app_server repeats the keys
    /// it holds (`key_repeat`), as it does the kit's. Left where
    /// app_server placed it.
    pub(super) fn framed_taking_repeats(rig: &mut Rig, n: i32) -> Self {
        Self::map_client(rig, n, ClientState::default(), Client { frame: true, takes_repeats: true, ..Client::default() }, None).0
    }

    /// Asks to be moved by its last touch down, as an app's own title bar
    /// does.
    pub(super) fn ask_move(&mut self, rig: &mut Rig) {
        self.sync(rig);
        self._toplevel._move(self.client.seat.as_ref().unwrap(), self.client.touch_serial.expect("a touch down"));
        self.sync(rig);
    }

    /// Asks to be resized from `edge` by its last touch down.
    pub(super) fn ask_resize(&mut self, rig: &mut Rig, edge: xdg_toplevel::ResizeEdge) {
        self.sync(rig);
        self._toplevel.resize(self.client.seat.as_ref().unwrap(), self.client.touch_serial.expect("a touch down"), edge);
        self.sync(rig);
    }

    fn open(rig: &mut Rig, n: i32, wants_touch: bool, frame: bool) -> Self {
        Self::open_as(rig, n, wants_touch, frame, ClientState::default())
    }

    fn open_as(rig: &mut Rig, n: i32, wants_touch: bool, frame: bool, state: ClientState) -> Self {
        let (window, mapped) = Self::mapped(rig, n, wants_touch, frame, state);
        // The fixture has two outputs. Further windows share those panels.
        let n = n % 2;
        rig.state.space.map_element(mapped, (n * WIDTH, 0), false);
        let center = (f64::from(n * WIDTH + WIDTH / 2), f64::from(HEIGHT / 2)).into();
        let target = rig.state.surface_under(center);
        assert!(matches!(&target, Some((PointerFocusTarget::WlSurface(_), _))), "the drawn client takes input on panel {n}: {target:?}");
        assert_eq!(rig.state.takes_touch(&target), wants_touch);
        window
    }

    /// Leave the window where app_server placed it, including on reload.
    fn mapped(rig: &mut Rig, n: i32, wants_touch: bool, frame: bool, state: ClientState) -> (Self, crate::shell::WindowElement) {
        Self::map_client(rig, n, state, Client { wants_touch, frame, ..Client::default() }, None)
    }

    /// Draw at each requested size from the first configure and keep the restored position.
    pub(super) fn returning(rig: &mut Rig, n: i32, fullscreen: Option<&str>) -> (Self, crate::shell::WindowElement) {
        let client = Client { frame: fullscreen.is_none(), follows: true, ..Client::default() };
        Self::map_client(rig, n, ClientState::default(), client, fullscreen)
    }

    fn map_client(rig: &mut Rig, n: i32, state: ClientState, mut client: Client, fullscreen: Option<&str>) -> (Self, crate::shell::WindowElement) {
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(state)).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let (wants_touch, frame) = (client.wants_touch, client.frame);
        let _registry = connection.display().get_registry(&qh, ());
        Self::roundtrip(rig, &connection, &mut queue, &mut client);
        Self::roundtrip(rig, &connection, &mut queue, &mut client);
        assert!(client.touch.is_some() == wants_touch && client.pointer.is_some() != wants_touch, "the client bound its Wayland input");
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = client.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
        let toplevel = xdg.get_toplevel(&qh, ());
        if frame {
            toplevel.set_title(if n == 0 { "Amber" } else { "Blue" }.into());
            client.decoration = Some(client.manager.as_ref().unwrap().get_toplevel_decoration(&toplevel, &qh, ()));
        }
        let app_id = format!("olo.test.touch-{n}");
        toplevel.set_app_id(app_id.clone());
        if let Some(name) = fullscreen {
            let output = client.outputs.values().find(|o| o.name == name).unwrap();
            toplevel.set_fullscreen(Some(&output.wl));
        }
        surface.commit();
        let mut window = Self { connection, queue, client, _surface: surface, _xdg: xdg, _toplevel: toplevel };
        let deadline = Instant::now() + HANG_GUARD;
        let mapped = loop {
            window.sync(rig);
            if let Some(window) = rig.state.space.elements().find(|w| w.app_id() == app_id && w.content_size().w > 0 && w.content_size().h > 0).cloned() {
                break window;
            }
            assert!(Instant::now() < deadline, "hit the hang guard waiting for the Wayland surface to map");
        };
        (window, mapped)
    }

    fn roundtrip(rig: &mut Rig, connection: &Connection, queue: &mut EventQueue<Client>, client: &mut Client) {
        let before = client.synced;
        let _callback = connection.display().sync(&queue.handle(), ());
        let deadline = Instant::now() + HANG_GUARD;
        while client.synced == before {
            queue.flush().unwrap();
            rig.step();
            if let Some(guard) = queue.prepare_read()
                && ready(guard.connection_fd().as_raw_fd(), 0)
            {
                guard.read().unwrap();
            }
            queue.dispatch_pending(client).unwrap();
            assert!(Instant::now() < deadline, "hit the Wayland round-trip hang guard");
        }
    }

    /// An opaque black page over the window's black background, like Browser's
    /// page surface. Odd edges exercise rounding at fractional scales.
    pub(super) fn add_page(&mut self, rig: &mut Rig) -> wl_surface::WlSurface {
        self.add_page_at(rig, (61, 53))
    }

    pub(super) fn add_page_at(&mut self, rig: &mut Rig, (x, y): (i32, i32)) -> wl_surface::WlSurface {
        let qh = self.queue.handle();
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let sub = self.client.subcompositor.as_ref().unwrap().get_subsurface(&surface, &self._surface, &qh, ());
        sub.set_position(x, y);
        let (w, h) = (121, 107);
        let file = tempfile::tempfile().unwrap();
        file.set_len((w * h * 4) as u64).unwrap();
        let pool = self.client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        self._surface.commit();
        self.sync(rig);
        surface
    }

    /// An ARGB page can change one corner pixel and its opaque region
    /// together, or update the region alone while keeping the same buffer.
    pub(super) fn update_page(&mut self, rig: &mut Rig, page: &wl_surface::WlSurface, opaque: bool, attach: bool) {
        self.argb_page(rig, page, if opaque { &[(0, 0, 121, 107)] } else { &[] }, attach, (!opaque).then_some((0, 0)));
    }

    pub(super) fn argb_page(&mut self, rig: &mut Rig, page: &wl_surface::WlSurface, regions: &[(i32, i32, i32, i32)], attach: bool, transparent: Option<(i32, i32)>) {
        let qh = self.queue.handle();
        let (w, h) = (121, 107);
        if attach {
            let mut file = tempfile::tempfile().unwrap();
            let mut pixels = 0xff000000u32.to_ne_bytes().repeat((w * h) as usize);
            if let Some((x, y)) = transparent {
                let i = ((y * w + x) * 4) as usize;
                pixels[i..i + 4].fill(0);
            }
            file.write_all(&pixels).unwrap();
            let pool = self.client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
            let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
            page.attach(Some(&buffer), 0, 0);
            let (x, y) = transparent.unwrap_or_default();
            page.damage(x, y, 1, 1);
        }
        if !regions.is_empty() {
            let region = self.client.compositor.as_ref().unwrap().create_region(&qh, ());
            for &(x, y, w, h) in regions {
                region.add(x, y, w, h);
            }
            page.set_opaque_region(Some(&region));
            region.destroy();
        } else {
            page.set_opaque_region(None);
        }
        page.commit();
        self._surface.commit();
        self.sync(rig);
    }

    pub(super) fn sync(&mut self, rig: &mut Rig) {
        Self::roundtrip(rig, &self.connection, &mut self.queue, &mut self.client);
    }

    pub(super) fn take_touch(&mut self, rig: &mut Rig) -> Vec<Touch> {
        self.sync(rig);
        std::mem::take(&mut self.client.received)
    }

    pub(crate) fn go_fullscreen(&mut self, rig: &mut Rig) {
        self._toplevel.set_fullscreen(None);
        self.sync(rig);
    }

    /// Its app asks to leave full screen and commits what it drew there
    /// before it reads the answer.
    pub(super) fn leave_fullscreen_drawing_first(&mut self, rig: &mut Rig) {
        self._toplevel.unset_fullscreen();
        self._surface.commit();
        self.sync(rig);
    }

    pub(super) fn leave_fullscreen(&mut self, rig: &mut Rig) {
        self._toplevel.unset_fullscreen();
        self.sync(rig);
    }

    /// The size its app was last asked for, and whether it was told it
    /// fills its display.
    pub(super) fn told(&mut self, rig: &mut Rig) -> (Option<(i32, i32)>, bool) {
        self.sync(rig);
        (self.client.asked, self.client.fullscreen)
    }

    /// The frame its last decoration configure said it has.
    pub(super) fn decoration_mode(&mut self, rig: &mut Rig) -> Option<zxdg_toplevel_decoration_v1::Mode> {
        self.sync(rig);
        self.client.decoration_mode
    }

    /// Begins a drag-and-drop of some text by its last touch down.
    pub(super) fn begin_touch_drag(&mut self, rig: &mut Rig) {
        self.sync(rig);
        let serial = self.client.touch_serial.expect("a touch down");
        self.begin_drag(rig, serial);
    }

    /// Begins a drag-and-drop of some text by its last button press.
    pub(super) fn begin_pointer_drag(&mut self, rig: &mut Rig) {
        self.sync(rig);
        let serial = self.client.pointer_serial.expect("a button press");
        self.begin_drag(rig, serial);
    }

    fn begin_drag(&mut self, rig: &mut Rig, serial: u32) {
        let qh = self.queue.handle();
        let manager = self.client.data.as_ref().expect("the server's data device manager");
        let source = manager.create_data_source(&qh, ());
        source.offer("text/plain".into());
        source.set_actions(wl_data_device_manager::DndAction::Copy);
        let device = manager.get_data_device(self.client.seat.as_ref().unwrap(), &qh, ());
        device.start_drag(Some(&source), &self._surface, None, serial);
        self.client.dragged = Some((source, device));
        self.sync(rig);
    }

    /// How many times its drag-and-drop's source was told it was
    /// cancelled, and that it was dropped.
    pub(super) fn drag_ends(&mut self, rig: &mut Rig) -> (usize, usize) {
        self.sync(rig);
        (self.client.drag_cancels, self.client.drops)
    }

    /// Shows a Deskbar column of its own at the top right of display
    /// `name`; it stays while what this returns is kept.
    pub(super) fn open_deskbar(&mut self, rig: &mut Rig, name: &str) -> (wl_surface::WlSurface, zwlr_layer_surface_v1::ZwlrLayerSurfaceV1) {
        use zwlr_layer_surface_v1::Anchor;
        let qh = self.queue.handle();
        let output = &self.client.outputs.values().find(|o| o.name == name).expect("the display").wl;
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let layer = self.client.layers.as_ref().unwrap().get_layer_surface(&surface, Some(output), zwlr_layer_shell_v1::Layer::Top, "deskbar".into(), &qh, surface.clone());
        layer.set_anchor(Anchor::Top | Anchor::Right);
        layer.set_size(172, 200);
        surface.commit();
        // (Its configure answered with a drawing, then that taken in.)
        self.sync(rig);
        self.sync(rig);
        assert!(layer_shows(rig, "deskbar"), "Deskbar shows");
        (surface, layer)
    }

    pub(crate) fn confine(&mut self, rig: &mut Rig) -> ZwpConfinedPointerV1 {
        self.confine_in(rig, None)
    }

    pub(crate) fn confine_in(&mut self, rig: &mut Rig, rect: Option<(i32, i32, i32, i32)>) -> ZwpConfinedPointerV1 {
        let qh = self.queue.handle();
        let region = rect.map(|(x, y, width, height)| {
            let region = self.client.compositor.as_ref().unwrap().create_region(&qh, ());
            region.add(x, y, width, height);
            region
        });
        let pointer = self.client.pointer.as_ref().unwrap();
        let fence = self.client.constraints.as_ref().unwrap().confine_pointer(&self._surface, pointer, region.as_ref(), Lifetime::Persistent, &qh, ());
        if let Some(region) = region {
            region.destroy();
        }
        self.sync(rig);
        fence
    }

    pub(crate) fn title(&mut self, rig: &mut Rig, title: &str) {
        self._toplevel.set_title(title.into());
        self._surface.commit();
        self.sync(rig);
    }

    /// From now on it draws at the size Olo asks, as a real app does.
    pub(super) fn follow_sizes(&mut self, rig: &mut Rig) {
        self.client.follows = true;
        // (Its configure answered, then the buffer it drew taken in.)
        self.sync(rig);
        self.sync(rig);
    }

    /// Whether its app was last told it's being resized.
    pub(super) fn resizing(&mut self, rig: &mut Rig) -> bool {
        self.sync(rig);
        self.client.resizing
    }

    /// The size its app was last given floating and settled (not zoomed,
    /// full screen or being resized): what the kit keeps as its own size,
    /// to go back to when a zoom or full screen ends with no size given.
    pub(super) fn own_size(&mut self, rig: &mut Rig) -> Option<(i32, i32)> {
        self.sync(rig);
        self.client.own
    }

    /// Its app takes it from the screen, keeping its toplevel (a null
    /// buffer). It draws again at its next configure.
    pub(super) fn unmap(&mut self, rig: &mut Rig) {
        self._surface.attach(None, 0, 0);
        self._surface.commit();
        self.sync(rig);
    }

    /// Its app takes it from the screen (a null buffer) and draws nothing
    /// more, answering no configure.
    pub(super) fn unmap_for_good(&mut self, rig: &mut Rig) {
        self.client.stopped = true;
        self.unmap(rig);
    }

    /// Its app gives it one size, as an alert's does: `width` by `height`
    /// at the least and at the most.
    pub(super) fn fix_size(&mut self, rig: &mut Rig, width: i32, height: i32) {
        self._toplevel.set_min_size(width, height);
        self._toplevel.set_max_size(width, height);
        self._surface.commit();
        self.sync(rig);
    }

    pub(super) fn resize(&mut self, rig: &mut Rig, width: i32, height: i32) {
        self._xdg.set_window_geometry(0, 0, width, height);
        self._surface.commit();
        self.sync(rig);
    }

    pub(super) fn closes(&mut self, rig: &mut Rig) -> usize {
        self.sync(rig);
        self.client.closes
    }

    /// The window says it is now `app_id`'s.
    pub(crate) fn app_id(&mut self, rig: &mut Rig, app_id: &str) {
        self._toplevel.set_app_id(app_id.into());
        self._surface.commit();
        self.sync(rig);
    }

    /// Its app destroys its decoration object, keeping its toplevel.
    pub(super) fn drop_decoration(&mut self, rig: &mut Rig) {
        self.client.decoration.take().unwrap().destroy();
        self._surface.commit();
        self.sync(rig);
    }

    /// Its app destroys its decoration object, then reads a configure
    /// already sent to it, answering it and drawing with no commit
    /// between.
    pub(super) fn drop_decoration_then_answer(&mut self, rig: &mut Rig) {
        self.client.decoration.take().unwrap().destroy();
        self.sync(rig);
        self.sync(rig);
    }

    /// As `drop_decoration_then_answer`, the app making a decoration
    /// object again as it answers, and destroying that too before it
    /// draws.
    pub(super) fn drop_decoration_then_answer_making_another(&mut self, rig: &mut Rig) {
        self.client.churn_decoration_at_ack = Some(self._toplevel.clone());
        self.drop_decoration_then_answer(rig);
    }

    /// Its app makes a decoration object again, after destroying its
    /// last, and asks for Olo's frame. (What the last one was told is
    /// forgotten: `decoration_mode` is the new one's.)
    pub(super) fn add_decoration(&mut self, rig: &mut Rig) {
        self.client.decoration_mode = None;
        let qh = self.queue.handle();
        let decoration = self.client.manager.as_ref().unwrap().get_toplevel_decoration(&self._toplevel, &qh, ());
        decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        self.client.decoration = Some(decoration);
        // (The configure answered, then what it drew taken in.)
        self.sync(rig);
        self.sync(rig);
    }

    /// Its app takes it from the screen (a null buffer), then destroys its
    /// decoration object before it draws again.
    pub(super) fn unmap_then_drop_decoration(&mut self, rig: &mut Rig) {
        self._surface.attach(None, 0, 0);
        self._surface.commit();
        self.client.decoration.take().unwrap().destroy();
        self.sync(rig);
    }

    /// Its app takes it from the screen (a null buffer), and destroys its
    /// decoration object after it answers the configure that shows it
    /// again, before it draws.
    pub(super) fn unmap_then_drop_decoration_at_ack(&mut self, rig: &mut Rig) {
        self.client.drop_decoration_at_ack = true;
        self.unmap(rig);
    }

    pub(crate) fn accept_close(&mut self, rig: &mut Rig) {
        if let Some(decoration) = self.client.decoration.take() {
            decoration.destroy();
        }
        self._toplevel.destroy();
        self._xdg.destroy();
        self.sync(rig);
    }

    /// It asks for every key, shortcuts too, as a remote desktop's viewer
    /// does.
    pub(crate) fn inhibit_shortcuts(&mut self, rig: &mut Rig) -> ZwpKeyboardShortcutsInhibitorV1 {
        let qh = self.queue.handle();
        let inhibitor = self.client.inhibits.as_ref().expect("the server's shortcuts inhibitor").inhibit_shortcuts(&self._surface, self.client.seat.as_ref().unwrap(), &qh, ());
        self.sync(rig);
        inhibitor
    }

    /// A keyboard of its own, as one drawn on the screen has, whose keys
    /// mean what `keymap` says.
    pub(super) fn virtual_keyboard(&mut self, rig: &mut Rig, keymap: &str) -> ZwpVirtualKeyboardV1 {
        let (manager, seat) = (self.client.virtual_keyboards.as_ref().unwrap(), self.client.seat.as_ref().unwrap());
        let keyboard = manager.create_virtual_keyboard(seat, &self.queue.handle(), ());
        self.bring_keymap(rig, &keyboard, Some(keymap));
        keyboard
    }

    /// `keyboard`'s keys mean something else from now on, or what the
    /// person's do.
    pub(super) fn bring_keymap(&mut self, rig: &mut Rig, keyboard: &ZwpVirtualKeyboardV1, keymap: Option<&str>) {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(keymap.unwrap_or_default().as_bytes()).unwrap();
        file.write_all(&[0]).unwrap();
        let format = if keymap.is_some() { wl_keyboard::KeymapFormat::XkbV1 } else { wl_keyboard::KeymapFormat::NoKeymap };
        keyboard.keymap(format.into(), file.as_fd(), keymap.map_or(0, str::len) as u32 + 1);
        self.sync(rig);
    }

    /// What it asked is on its way, and nothing has been done of it yet.
    pub(super) fn flush(&self) {
        self.queue.flush().unwrap();
    }

    pub(super) fn take_keys(&mut self, rig: &mut Rig) -> Vec<u32> {
        self.sync(rig);
        assert!(self.client.keyboard.is_some());
        std::mem::take(&mut self.client.keys)
    }

    /// Each key it saw go down or come up since this was last asked.
    pub(super) fn take_strokes(&mut self, rig: &mut Rig) -> Vec<(u32, bool)> {
        self.sync(rig);
        std::mem::take(&mut self.client.strokes)
    }

    /// Each repeat of a key held it was sent since this was last asked
    /// (a keyboard of version 10's: `framed_taking_repeats`).
    pub(super) fn take_repeats(&mut self, rig: &mut Rig) -> Vec<u32> {
        self.sync(rig);
        std::mem::take(&mut self.client.repeats)
    }

    /// What it was told of capturing the keyboard since this was last
    /// asked: that it does, or no longer.
    pub(super) fn take_captured(&mut self, rig: &mut Rig) -> Vec<bool> {
        self.sync(rig);
        std::mem::take(&mut self.client.captured)
    }

    /// How many times it was given the keyboard since this was last asked.
    pub(super) fn take_enters(&mut self, rig: &mut Rig) -> usize {
        self.sync(rig);
        std::mem::take(&mut self.client.enters)
    }

    /// A menu of its own, up once this returns with the keyboard and the
    /// pointer its own, as a kit menu has them: an xdg_popup that asks
    /// for its grab as it is made.
    pub(crate) fn open_menu(&mut self, rig: &mut Rig) -> Menu {
        let menu = Menu::new(&self.client, &self.queue.handle(), Some(&self._xdg));
        menu.grab(&self.client);
        // (Its configure answered and drawn, then that buffer taken in.)
        self.sync(rig);
        self.sync(rig);
        let keyboard = rig.state.seat.get_keyboard().unwrap().current_focus();
        assert!(matches!(keyboard, Some(crate::focus::KeyboardFocusTarget::Popup(_))) && rig.state.pointer.is_grabbed(), "the menu took the keyboard and the pointer: {keyboard:?}");
        menu
    }

    /// Its program puts `menu` away, as it does once a choice is made.
    pub(crate) fn close_menu(&mut self, rig: &mut Rig, menu: Menu) {
        menu.destroy();
        self.sync(rig);
    }

    pub(super) fn take_modifiers(&mut self, rig: &mut Rig) -> Vec<u32> {
        self.sync(rig);
        std::mem::take(&mut self.client.modifiers)
    }

    /// The swipes that reached it and ended: fingers, how far across,
    /// and whether called off.
    pub(super) fn take_swipes(&mut self, rig: &mut Rig) -> Vec<(u32, f64, bool)> {
        self.sync(rig);
        std::mem::take(&mut self.client.swipes)
    }

    pub(super) fn take_buttons(&mut self, rig: &mut Rig) -> Vec<wl_pointer::ButtonState> {
        self.sync(rig);
        std::mem::take(&mut self.client.buttons)
    }
}

/// A menu a window opened (`Window::open_menu`).
pub(crate) struct Menu {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    popup: xdg_popup::XdgPopup,
}

impl Menu {
    fn new(client: &Client, qh: &QueueHandle<Client>, parent: Option<&xdg_surface::XdgSurface>) -> Self {
        let shell = client.shell.as_ref().unwrap();
        let positioner = shell.create_positioner(qh, ());
        positioner.set_size(50, 50);
        positioner.set_anchor_rect(0, 0, 1, 1);
        let surface = client.compositor.as_ref().unwrap().create_surface(qh, ());
        let xdg = shell.get_xdg_surface(&surface, qh, surface.clone());
        let popup = xdg.get_popup(parent, &positioner, qh, ());
        positioner.destroy();
        Self { surface, xdg, popup }
    }

    fn grab(&self, client: &Client) {
        self.popup.grab(client.seat.as_ref().unwrap(), 0);
        self.surface.commit();
    }

    fn destroy(self) {
        self.popup.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}

/// Whether a layer surface named `namespace` shows on a display.
pub(crate) fn layer_shows(rig: &Rig, namespace: &str) -> bool {
    rig.state.space.outputs().any(|o| layer_map_for_output(o).layers().any(|l| l.namespace() == namespace))
}

/// A layer surface over every window that takes every key, as the login
/// screen's, the palette's and the emoji picker's do (an Overlay layer,
/// the keyboard its own).
pub(crate) struct KeyboardLayer {
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
    _surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
}

impl KeyboardLayer {
    /// Shown once it returns.
    pub(crate) fn open(rig: &mut Rig, namespace: &str) -> Self {
        Self::open_with_keyboard(rig, namespace, zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive)
    }

    fn open_with_keyboard(rig: &mut Rig, namespace: &str, keyboard: zwlr_layer_surface_v1::KeyboardInteractivity) -> Self {
        let mut bar = Self::before_first_buffer(rig, namespace, keyboard);
        let deadline = Instant::now() + HANG_GUARD;
        while bar.client.layer_size.is_none() {
            bar.sync(rig);
            assert!(Instant::now() < deadline, "waiting for the first buffer of {namespace}");
        }
        // Configure queued the buffer after the preceding sync request.
        // Wait for app_server to process that commit before sending keys.
        bar.sync(rig);
        assert!(layer_shows(rig, namespace), "{namespace} left the display before its first frame");
        bar
    }

    fn before_first_buffer(rig: &mut Rig, namespace: &str, keyboard: zwlr_layer_surface_v1::KeyboardInteractivity) -> Self {
        let bar = Self::uncommitted(rig, namespace, keyboard);
        bar._surface.commit();
        bar
    }

    fn uncommitted(rig: &mut Rig, namespace: &str, keyboard: zwlr_layer_surface_v1::KeyboardInteractivity) -> Self {
        Self::uncommitted_as(rig, namespace, keyboard, zwlr_layer_shell_v1::Layer::Overlay, ClientState::default())
    }

    fn uncommitted_as(rig: &mut Rig, namespace: &str, keyboard: zwlr_layer_surface_v1::KeyboardInteractivity, level: zwlr_layer_shell_v1::Layer, state: ClientState) -> Self {
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(state)).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(rig, &connection, &mut queue, &mut client);
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let layer = client.layers.as_ref().expect("the server's layer shell").get_layer_surface(&surface, None, level, namespace.into(), &qh, surface.clone());
        use zwlr_layer_surface_v1::Anchor;
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_keyboard_interactivity(keyboard);
        Self { connection, queue, client, _surface: surface, layer }
    }

    fn set_keyboard(&mut self, rig: &mut Rig, mode: zwlr_layer_surface_v1::KeyboardInteractivity) {
        self.layer.set_keyboard_interactivity(mode);
        self._surface.commit();
        self.sync(rig);
    }

    fn sync(&mut self, rig: &mut Rig) {
        Window::roundtrip(rig, &self.connection, &mut self.queue, &mut self.client);
    }
}

/// A pen can stay over a drawing while Screenshot opens and closes.
/// Its next stroke belongs to the surface showing when the tip lands.
#[test]
fn a_stationary_pen_does_not_draw_through_the_region_picker() {
    fn listen(client: &mut Client, qh: &QueueHandle<Client>) -> pen_seat::ZwpTabletSeatV2 {
        assert!(client.pointer.is_some(), "also listen for stray pointer clicks");
        let (registry, name) = client.tablets.take().unwrap();
        let manager: ZwpTabletManagerV2 = registry.bind(name, 1, qh, ());
        manager.get_tablet_seat(client.seat.as_ref().unwrap(), qh, ())
    }

    fn check(client_first: bool) {
        use super::places_ask_tests::pen;
        use crate::input_thread::test_device;
        use smithay::backend::input::TabletToolCapabilities;

        let mut rig = Rig::start();
        rig.detach("DSI-2");
        let mut page = Window::on_panel(&mut rig, 0, false);
        let bind = |rig: &mut Rig, page: &mut Window| {
            let seat = listen(&mut page.client, &page.queue.handle());
            page.sync(rig);
            seat
        };
        let early = client_first.then(|| bind(&mut rig, &mut page));

        let device = test_device(3, "tablet", DeviceCapability::TabletTool);
        let sample = |down, pressure| {
            let mut event = pen(&device, down);
            event.data.tool.capabilities = TabletToolCapabilities::PRESSURE;
            event.data.axes[1] = (pressure, true);
            event
        };
        let seat = rig.state.seat.tablet_seat();
        let dh = rig.state.display_handle.clone();
        let tablet = seat.add_wp_tablet(&dh, &TabletDescriptor::from(&device));
        let tool = seat.add_wp_tool(&mut rig.state, &dh, &sample(false, 0.).data.tool);
        let location = (f64::from(WIDTH / 2), f64::from(HEIGHT / 2)).into();
        let under = rig.state.surface_under(location);
        let time = InputTime::now();
        tool.proximity_in(&mut rig.state, under, tablet, &tablet::tool::ProximityInEvent { location, axis: None, serial: SCOUNTER.next_serial(), time });
        tool.frame(&mut rig.state, time);
        let _seat = early.unwrap_or_else(|| bind(&mut rig, &mut page));
        page.sync(&mut rig);
        assert_eq!(std::mem::take(&mut page.client.pen), [Pen::Enter, Pen::Frame]);

        let mut tip = |rig: &mut Rig, down, pressure| {
            rig.state.on_tablet_tool_tip::<Threaded>(sample(down, pressure));
            page.sync(rig);
            assert!(page.client.buttons.is_empty(), "the pen also clicked the drawing through wl_pointer");
            std::mem::take(&mut page.client.pen)
        };
        let mut picker = KeyboardLayer::open(&mut rig, "screenshot-region");
        // Observe the other end of the handoff too. The first pressure
        // belongs to the picker, in the frame that starts its stroke.
        let _picker_seat = listen(&mut picker.client, &picker.queue.handle());
        picker.sync(&mut rig);
        let full = u32::from(u16::MAX);
        assert_eq!(tip(&mut rig, true, 1.), [Pen::Leave, Pen::Frame]);
        picker.sync(&mut rig);
        assert_eq!(std::mem::take(&mut picker.client.pen), [Pen::Enter, Pen::Pressure(full), Pen::Down, Pen::Frame]);
        assert!(tip(&mut rig, false, 0.).is_empty());
        picker.sync(&mut rig);
        assert_eq!(picker.client.pen, [Pen::Pressure(0), Pen::Up, Pen::Frame]);
        assert!(picker.client.buttons.is_empty(), "the pen also clicked the picker through wl_pointer");
        picker.layer.destroy();
        picker._surface.destroy();
        picker.sync(&mut rig);

        // Opening the picker during the next stroke must leave its lift
        // with the drawing window.
        assert_eq!(tip(&mut rig, true, 0.5), [Pen::Enter, Pen::Pressure(full / 2), Pen::Down, Pen::Frame]);
        let _picker = KeyboardLayer::open(&mut rig, "screenshot-region");
        assert_eq!(tip(&mut rig, false, 0.), [Pen::Pressure(0), Pen::Up, Pen::Frame]);
    }

    isolated("input_handler::touch_input_tests::a_stationary_pen_does_not_draw_through_the_region_picker", || {
        check(true); // The app asks for pen input before the pen arrives.
        check(false); // The pen is already over the app when it asks.
    });
}

#[test]
fn closing_a_desktop_alert_returns_typing_to_the_desktop_it_interrupted() {
    isolated("input_handler::touch_input_tests::closing_a_desktop_alert_returns_typing_to_the_desktop_it_interrupted", || {
        use olo_protocol::SyntheticEvent::{Button, Move};
        use zwlr_layer_shell_v1::Layer;
        use zwlr_layer_surface_v1::KeyboardInteractivity as Keyboard;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Case {
            Close,
            Unmap,
            OtherIcon,
            ChangedId,
            Folder,
            SameName,
            OtherClient,
            Released,
            Removed,
            SwitchedBack,
        }
        use Case::*;
        for case in [Close, Unmap, OtherIcon, ChangedId, Folder, SameName, OtherClient, Released, Removed, SwitchedBack] {
            let mut rig = Rig::start();
            let state = ClientState { ours: (case != SameName).into(), ..ClientState::default() };
            let mut desktop = KeyboardLayer::uncommitted_as(&mut rig, "desktop", Keyboard::OnDemand, Layer::Background, state);
            let qh = desktop.queue.handle();
            desktop.client.keyboard = Some(desktop.client.seat.as_ref().unwrap().get_keyboard(&qh, ()));
            desktop._surface.commit();
            desktop.sync(&mut rig);
            desktop.sync(&mut rig);
            let mut editor = Window::framed(&mut rig, 1);
            let typing = rig.state.focused_window().unwrap().id();
            let click = |rig: &mut Rig, x, y| {
                for event in [Move { x, y }, Button { button: 0x110, pressed: true }, Button { button: 0x110, pressed: false }] {
                    assert!(rig.state.synthetic_input(event));
                }
            };
            click(&mut rig, 24.0, 80.0);
            desktop.sync(&mut rig);
            assert_eq!(desktop.client.command_focus.as_ref(), Some(&desktop._surface));

            // A different connection of the same program can use the same app ID.
            let mut other = (case == OtherClient).then(|| {
                let state = ClientState { ours: true.into(), ..ClientState::default() };
                let mut peer = KeyboardLayer::uncommitted_as(&mut rig, "desktop", Keyboard::OnDemand, Layer::Background, state);
                peer.client.keyboard = Some(peer.client.seat.as_ref().unwrap().get_keyboard(&peer.queue.handle(), ()));
                peer
            });
            let owner = other.as_mut().unwrap_or(&mut desktop);
            let qh = owner.queue.handle();
            let surface = owner.client.compositor.as_ref().unwrap().create_surface(&qh, ());
            surface.set_buffer_scale(2); // Leave the desktop visible around the alert.
            let xdg = owner.client.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
            let top = xdg.get_toplevel(&qh, ());
            top.set_app_id("olo.tracker".into());
            let dialog = owner.client.dialogs.as_ref().unwrap().get_xdg_dialog(&top, &qh, ());
            if case != Folder {
                dialog.set_modal();
            }
            surface.commit();
            owner.sync(&mut rig);
            owner.sync(&mut rig);
            assert_eq!(owner.client.command_focus.as_ref(), Some(&surface));
            match case {
                OtherIcon => {
                    click(&mut rig, 24.0, 160.0);
                    owner.sync(&mut rig);
                    assert_eq!(owner.client.command_focus.as_ref(), Some(&owner._surface));
                    click(&mut rig, f64::from(WIDTH / 2), f64::from(HEIGHT / 2));
                    owner.sync(&mut rig);
                    assert_eq!(owner.client.command_focus.as_ref(), Some(&surface));
                }
                SwitchedBack => {
                    let alert = rig.state.focused_window().unwrap().id();
                    rig.request_ok(Request::Activate { id: typing });
                    assert_eq!(rig.state.focused_window().unwrap().id(), typing);
                    rig.request_ok(Request::Activate { id: alert });
                    assert_eq!(rig.state.focused_window().unwrap().id(), alert);
                }
                Released => owner.set_keyboard(&mut rig, Keyboard::None),
                Removed => {
                    owner.layer.destroy();
                    owner._surface.destroy();
                    owner.sync(&mut rig);
                }
                Unmap | ChangedId => {
                    if case == ChangedId {
                        top.set_app_id("olo.test.other".into());
                    }
                    owner.client.stopped = true;
                    surface.attach(None, 0, 0);
                    surface.commit();
                    owner.sync(&mut rig);
                    if case == Unmap {
                        assert_eq!(owner.client.command_focus.as_ref(), Some(&owner._surface));
                    } else {
                        assert_eq!(owner.client.command_focus, None);
                    }
                }
                _ => {}
            }
            dialog.destroy();
            top.destroy();
            xdg.destroy();
            surface.destroy();
            owner.sync(&mut rig);
            // F2 on the new selection, or X in the retry field, without another click.
            let key = if case == OtherIcon { 60 } else { 45 };
            rig.state.press_physical(&[key]);
            desktop.sync(&mut rig);
            let keys = vec![(key, true), (key, false)];
            let expected = if matches!(case, Close | Unmap | OtherIcon) { (keys, vec![]) } else { (vec![], keys) };
            assert_eq!((desktop.client.strokes, editor.take_strokes(&mut rig)), expected, "{case:?}");
        }
    });
}

#[test]
fn a_drag_stays_with_the_overlay_but_new_clicks_follow_the_visible_input_regions() {
    use olo_protocol::SyntheticEvent::{Button, Move};
    use wl_pointer::ButtonState::{Pressed, Released};

    isolated("input_handler::touch_input_tests::a_drag_stays_with_the_overlay_but_new_clicks_follow_the_visible_input_regions", || {
        let mut rig = Rig::start();
        let display = rig.panels[0].name();
        // Give each surface its own pointer connection. Deskbar's client
        // has its window on the other display.
        let mut desk = Window::on_panel(&mut rig, 1, false);
        let _bar = desk.open_deskbar(&mut rig, &display);
        let mut app = Window::on_panel(&mut rig, 0, false);
        let button = |pressed| Button { button: BTN_LEFT, pressed };
        let at = |x| Move { x, y: 100. };
        let click = |rig: &mut Rig, x| {
            for event in [at(x), button(true), button(false)] {
                assert!(rig.state.synthetic_input(event));
            }
        };
        let right = f64::from(WIDTH - 50);
        click(&mut rig, right);
        assert_eq!(desk.take_buttons(&mut rig), [Pressed, Released]);

        app.go_fullscreen(&mut rig);
        app.follow_sizes(&mut rig);
        rig.state.space.refresh();
        assert!(crate::shell::shown_fullscreen(&rig.state.space, &rig.panels[0]).is_some());
        let mut camera = KeyboardLayer::open_with_keyboard(&mut rig, "screenshot-camera", zwlr_layer_surface_v1::KeyboardInteractivity::None);
        // Only the left half takes camera drags. The full-screen app
        // accepts input everywhere except the last 100 points.
        for (client, queue, surface, width) in [(&camera.client, &camera.queue, &camera._surface, WIDTH / 2), (&app.client, &app.queue, &app._surface, WIDTH - 100)] {
            let region = client.compositor.as_ref().unwrap().create_region(&queue.handle(), ());
            region.add(0, 0, width, HEIGHT);
            surface.set_input_region(Some(&region));
            region.destroy();
            surface.commit();
        }
        camera.sync(&mut rig);
        app.sync(&mut rig);

        for event in [at(120.), button(true), at(380.), button(false)] {
            assert!(rig.state.synthetic_input(event));
        }
        camera.sync(&mut rig);
        assert_eq!(std::mem::take(&mut camera.client.buttons), [Pressed, Released]);
        assert!(camera.client.pointer_path.contains(&("move", 380., 100.)));
        assert!(app.take_buttons(&mut rig).is_empty());

        click(&mut rig, 380.);
        assert_eq!(app.take_buttons(&mut rig), [Pressed, Released]);
        // Neither visible surface accepts this point. Deskbar is hidden.
        click(&mut rig, right);
        camera.sync(&mut rig);
        assert!(camera.client.buttons.is_empty());
        assert!(app.take_buttons(&mut rig).is_empty());
        assert!(desk.take_buttons(&mut rig).is_empty());
    });
}

#[test]
fn an_exclusive_layer_waits_for_its_first_buffer_before_taking_a_key() {
    isolated("input_handler::touch_input_tests::an_exclusive_layer_waits_for_its_first_buffer_before_taking_a_key", || {
        let mut rig = Rig::start();
        let mut editor = Window::framed(&mut rig, 0);
        let mut layer = KeyboardLayer::before_first_buffer(&mut rig, "deskbar", zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        layer.client.keyboard = Some(layer.client.seat.as_ref().unwrap().get_keyboard(&layer.queue.handle(), ()));
        layer.queue.flush().unwrap();
        let deadline = Instant::now() + HANG_GUARD;
        while !layer_shows(&rig, "deskbar") {
            rig.step();
            assert!(Instant::now() < deadline, "waiting for the first layer commit");
        }
        let commands = rig.state.commands_live();
        rig.state.press_physical(&[30]);
        layer.sync(&mut rig);
        layer.sync(&mut rig);
        rig.state.press_physical(&[48]);
        layer.sync(&mut rig);
        assert_eq!((editor.take_keys(&mut rig), layer.client.keys, commands), (vec![30, 30], vec![48, 48], true));
    });
}

#[test]
fn a_layer_returns_the_keyboard_to_the_exclusive_layer_under_it() {
    isolated("input_handler::touch_input_tests::a_layer_returns_the_keyboard_to_the_exclusive_layer_under_it", || {
        let mut rig = Rig::start();
        let mut editor = Window::framed(&mut rig, 0);
        let mut bar = KeyboardLayer::open(&mut rig, "deskbar");
        bar.sync(&mut rig);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let owner = keyboard.current_focus();
        assert!(matches!(owner, Some(crate::focus::KeyboardFocusTarget::LayerSurface(_))));
        editor.take_enters(&mut rig);
        let mut top = KeyboardLayer::open(&mut rig, "test-overlay");
        top.sync(&mut rig);
        assert_ne!(keyboard.current_focus(), owner);
        top.set_keyboard(&mut rig, zwlr_layer_surface_v1::KeyboardInteractivity::None);
        let released = keyboard.current_focus();
        top.set_keyboard(&mut rig, zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        assert_ne!(keyboard.current_focus(), owner);
        top.layer.destroy();
        top._surface.destroy();
        top.sync(&mut rig);
        assert_eq!([released, keyboard.current_focus()], [owner.clone(), owner]);
        assert_eq!(editor.take_enters(&mut rig), 0, "the window behind both layers got the keyboard");
    });
}

#[test]
fn a_menu_returns_to_the_window_if_its_layer_gave_up_the_keyboard() {
    isolated("input_handler::touch_input_tests::a_menu_returns_to_the_window_if_its_layer_gave_up_the_keyboard", || {
        use zwlr_layer_surface_v1::KeyboardInteractivity as Keyboard;
        let mut rig = Rig::start();
        let _editor = Window::framed(&mut rig, 0);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        for (hide, overlay) in [(false, false), (true, false), (false, true)] {
            let mut bar = overlay.then(|| KeyboardLayer::open(&mut rig, "deskbar"));
            if let Some(bar) = bar.as_mut() {
                bar.sync(&mut rig);
            }
            let owner = keyboard.current_focus();
            assert!(owner.is_some());
            let mut layer = KeyboardLayer::open(&mut rig, "test-menu");
            layer.sync(&mut rig);
            layer.set_keyboard(&mut rig, Keyboard::OnDemand);
            assert!(matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::LayerSurface(_))));
            let menu = Menu::new(&layer.client, &layer.queue.handle(), None);
            layer.layer.get_popup(&menu.popup);
            menu.grab(&layer.client);
            layer.sync(&mut rig);
            layer.sync(&mut rig);
            assert!(matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::Popup(_))));
            let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
            assert!(windows.iter().all(|w| !w.focused), "a layer menu belongs to no listed window");
            if hide {
                layer.client.layer_hidden = true;
                layer._surface.attach(None, 0, 0);
                layer._surface.commit();
                layer.sync(&mut rig);
            } else {
                layer.set_keyboard(&mut rig, Keyboard::None);
            }
            menu.destroy();
            layer.sync(&mut rig);
            rig.step();
            assert_eq!(keyboard.current_focus(), owner, "hide = {hide}, overlay = {overlay}");
            layer.layer.destroy();
            layer._surface.destroy();
            layer.sync(&mut rig);
        }
    });
}

#[test]
fn rescue_keeps_personal_windows_off_its_workspace_when_activated() {
    isolated("input_handler::touch_input_tests::rescue_keeps_personal_windows_off_its_workspace_when_activated", || {
        let mut rig = Rig::start();
        let mut editor = Window::framed(&mut rig, 0);
        let window = rig.state.focused_window().unwrap();
        let id = window.id();
        rig.request_ok(Request::Rescue { on: true });
        assert!(rig.state.space.element_location(&window).is_none());
        editor.take_enters(&mut rig);
        let (one, _) = rig.ask(&Request::Activate { id });
        let (all, _) = rig.ask(&Request::ActivateAll { ids: vec![id] });
        rig.state.restore_visible_tab(&window);
        assert_eq!(editor.take_enters(&mut rig), 0);
        assert!(rig.state.space.element_location(&window).is_none());
        assert!(matches!((one, all), (Reply::Error { .. }, Reply::Error { .. })));
        rig.request_ok(Request::Rescue { on: false });
        rig.request_ok(Request::Activate { id });
        assert_eq!(rig.state.focused_window().map(|w| w.id()), Some(id));
    });
}

#[test]
fn rescue_puts_away_pinned_windows_and_picture_in_picture_then_restores_both() {
    isolated("input_handler::touch_input_tests::rescue_puts_away_pinned_windows_and_picture_in_picture_then_restores_both", || {
        let mut rig = Rig::start();
        let _player = Window::framed(&mut rig, 0);
        let video = rig.state.focused_window().unwrap();
        video.meta().pip.set(true);
        let _editor = Window::framed(&mut rig, 1);
        let pinned = rig.state.focused_window().unwrap();
        assert_ne!(video.id(), pinned.id());
        rig.state.set_all_workspaces(&pinned, true);
        let visible = |r: &Rig| [&video, &pinned].map(|w| r.state.space.element_location(w).is_some());
        assert_eq!(visible(&rig), [true, true]);
        rig.request_ok(Request::Rescue { on: true });
        let during = visible(&rig);
        rig.request_ok(Request::Rescue { on: false });
        assert_eq!((during, visible(&rig), pinned.meta().all_workspaces.get(), video.meta().pip.get()), ([false, false], [true, true], true, true));
    });
}

#[test]
fn switching_workspaces_preserves_an_exclusive_layer_and_its_menu() {
    isolated("input_handler::touch_input_tests::switching_workspaces_preserves_an_exclusive_layer_and_its_menu", || {
        let mut rig = Rig::start();
        let _editor = Window::framed(&mut rig, 0);
        let mut layer = KeyboardLayer::open(&mut rig, "deskbar");
        // Send the first buffer drawn for the layer's configure.
        layer.sync(&mut rig);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let owner = keyboard.current_focus();
        assert!(matches!(owner, Some(crate::focus::KeyboardFocusTarget::LayerSurface(_))));
        rig.request_ok(Request::SwitchWorkspace { index: 1, output: None });
        assert_eq!(keyboard.current_focus(), owner);

        let menu = Menu::new(&layer.client, &layer.queue.handle(), None);
        layer.layer.get_popup(&menu.popup);
        menu.grab(&layer.client);
        layer.sync(&mut rig);
        layer.sync(&mut rig);
        let popup = keyboard.current_focus();
        assert!(matches!(popup, Some(crate::focus::KeyboardFocusTarget::Popup(_))));
        rig.request_ok(Request::SwitchWorkspace { index: 0, output: None });
        assert_eq!(keyboard.current_focus(), popup);
        menu.destroy();
        layer.sync(&mut rig);
        rig.step();
        assert_eq!(keyboard.current_focus(), owner);
    });
}

#[test]
fn a_covered_layer_waits_for_its_next_frame_until_a_strip_shows() {
    use smithay::backend::renderer::{Color32F, damage::OutputDamageTracker, pixman::PixmanRenderer};
    use std::time::Duration;

    isolated("input_handler::touch_input_tests::a_covered_layer_waits_for_its_next_frame_until_a_strip_shows", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        let cover = rig.state.all_windows().pop().unwrap();
        rig.state.space.relocate_element(&cover, (WIDTH, 0));
        let qh = app.queue.handle();
        let surface = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let layer = app.client.layers.as_ref().unwrap().get_layer_surface(&surface, None, zwlr_layer_shell_v1::Layer::Bottom, "clock".into(), &qh, surface.clone());
        layer.set_size(200, 150);
        surface.commit();
        app.sync(&mut rig);
        let ask = |rig: &mut Rig, app: &mut Window| {
            surface.frame(&qh, LayerFrame);
            surface.commit();
            app.sync(rig);
        };
        let output = &rig.panels[0].clone();
        let start = rig.state.clock.now();
        let mut renderer = PixmanRenderer::new().unwrap();
        let mut tracker = OutputDamageTracker::from_output(output);
        let mut frame = |rig: &mut Rig, ms| {
            let state = &mut rig.state;
            state.pre_repaint(output, start + Duration::from_millis(ms));
            let (elements, _) = crate::render::output_elements(output, &state.space, [], &mut renderer, None, Color32F::BLACK, false);
            let (_, states) = tracker.damage_output(1, &elements).unwrap();
            crate::state::update_primary_scanout_output(&state.space, output, &state.dnd_icon, &state.cursor_status, &states);
            state.post_repaint(output, None, &states);
        };

        ask(&mut rig, &mut app);
        frame(&mut rig, 0);
        frame(&mut rig, 16);
        app.sync(&mut rig);
        assert_eq!(app.client.layer_frames, 1);
        rig.state.space.relocate_element(&cover, (0, 0));
        frame(&mut rig, 32);
        ask(&mut rig, &mut app);
        frame(&mut rig, 2048);
        app.sync(&mut rig);
        assert_eq!(app.client.layer_frames, 1, "the hidden clock was asked to draw again");

        // Reveal one column. The callback requested while covered is due
        // at the next frame, without a new commit from the clock.
        rig.state.space.relocate_element(&cover, ((WIDTH - 200) / 2 + 1, 0));
        frame(&mut rig, 2064);
        frame(&mut rig, 2080);
        app.sync(&mut rig);
        assert_eq!(app.client.layer_frames, 2);
        ask(&mut rig, &mut app);
        frame(&mut rig, 2096);
        app.sync(&mut rig);
        assert_eq!(app.client.layer_frames, 3);
    });
}

#[test]
fn a_window_shrunk_by_the_scale_gets_its_own_frame_back() {
    isolated("input_handler::touch_input_tests::a_window_shrunk_by_the_scale_gets_its_own_frame_back", || {
        let mut rig = Rig::start();
        rig.state.plug_display("DSI-2", false).unwrap();
        let mut app = Window::on_panel(&mut rig, 0, false);
        let window = rig.state.all_windows().pop().unwrap();
        let id = window.id();
        let place = |x, y, width, height| Request::Place { id, frame: olo_protocol::Frame { x, y, width, height } };
        let scale = |value| Request::ConfigureOutput { mode_preview: None, name: "DSI-1".into(), config: olo_protocol::OutputConfig { scale: Some(value), ..Default::default() } };
        let drawn = |rig: &mut Rig, app: &mut Window| {
            rig.state.glide_finish(&window);
            app.follow_sizes(rig);
            rig.state.space.element_geometry(&window).unwrap()
        };
        rig.request_ok(place(76, 62, 540, 384));
        let own = drawn(&mut rig, &mut app);
        assert_eq!((own.size.w, own.size.h), (540, 384));
        rig.request_ok(scale(2.0));
        assert_eq!(drawn(&mut rig, &mut app), rig.state.space.output_geometry(&rig.panels[0]).unwrap());
        rig.request_ok(scale(1.0));
        assert_eq!(drawn(&mut rig, &mut app), own, "the window kept its temporary size");

        // tsession changes the default between steps, clearing any
        // connector override. Give back as much room as each step allows.
        for next in [1.5, 2.0, 1.5, 1.0] {
            let mut settings = rig.state.settings.clone();
            settings.display.scale = next;
            for config in settings.display.outputs.values_mut() {
                config.scale = None;
            }
            rig.state.set_settings(settings);
            let visible = drawn(&mut rig, &mut app);
            let screen = rig.state.space.output_geometry(&rig.panels[0]).unwrap();
            assert_eq!(visible, if next == 1.0 { own } else { screen }, "scale {next}");
        }

        // A second change can reach app_server before the first configure
        // reaches the client.
        rig.request_ok(scale(2.0));
        rig.request_ok(scale(1.0));
        assert_eq!(drawn(&mut rig, &mut app), own);

        rig.request_ok(scale(2.0));
        drawn(&mut rig, &mut app);
        rig.request_ok(place(12, 20, 260, 190));
        let chosen = drawn(&mut rig, &mut app);
        rig.request_ok(scale(1.0));
        assert_eq!(drawn(&mut rig, &mut app), chosen, "Place supersedes the old frame");

        rig.request_ok(place(76, 62, 540, 384));
        drawn(&mut rig, &mut app);
        rig.request_ok(scale(2.0));
        drawn(&mut rig, &mut app);
        rig.request_ok(Request::RunShortcut { id: "tile-left".into(), window: Some(id), output: None });
        drawn(&mut rig, &mut app);
        rig.request_ok(scale(1.0));
        let tile = drawn(&mut rig, &mut app);
        let area = rig.state.tile_area(&rig.panels[0]).unwrap();
        assert_eq!(tile.loc, area.loc);
        assert_eq!(tile.size.h, area.size.h);
        assert!(tile.size.w <= area.size.w / 2, "the old frame overrode the tile");

        // A program choosing a smaller content size needs no Place.
        rig.request_ok(place(76, 62, 540, 384));
        drawn(&mut rig, &mut app);
        rig.request_ok(scale(2.0));
        drawn(&mut rig, &mut app);
        app.resize(&mut rig, 245, 170);
        rig.request_ok(scale(1.0));
        let own = drawn(&mut rig, &mut app);
        assert_eq!((own.size.w, own.size.h), (245, 170));
        assert_ne!(app.told(&mut rig).0, Some((540, 384)));
    });
}

#[test]
fn a_window_sent_to_another_display_stays_there_when_the_scale_returns() {
    isolated("input_handler::touch_input_tests::a_window_sent_to_another_display_stays_there_when_the_scale_returns", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        let window = rig.state.all_windows().pop().unwrap();
        let id = window.id();
        let scale = |value| Request::ConfigureOutput { mode_preview: None, name: "DSI-1".into(), config: olo_protocol::OutputConfig { scale: Some(value), ..Default::default() } };
        rig.request_ok(Request::Place { id, frame: olo_protocol::Frame { x: 30, y: 30, width: 500, height: 350 } });
        app.follow_sizes(&mut rig);
        rig.request_ok(scale(2.0));
        app.follow_sizes(&mut rig);
        rig.request_ok(Request::MoveToWorkspace { id, index: 0, output: Some("DSI-2".into()) });
        app.follow_sizes(&mut rig);
        let kept = rig.state.space.element_geometry(&window).unwrap();
        assert!(rig.state.space.output_geometry(&rig.panels[1]).unwrap().contains_rect(kept));
        rig.request_ok(scale(1.0));
        app.follow_sizes(&mut rig);
        assert_eq!(rig.state.window_output(&window).as_ref(), Some(&rig.panels[1]));
        assert_eq!(rig.state.space.element_geometry(&window).unwrap().size, kept.size);
    });
}

#[test]
fn shrinking_an_enabled_display_keeps_its_neighbour_window_and_pointer_in_reach() {
    isolated("input_handler::touch_input_tests::shrinking_an_enabled_display_keeps_its_neighbour_window_and_pointer_in_reach", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        app.follow_sizes(&mut rig);
        let window = rig.state.all_windows().pop().unwrap();
        let frame = olo_protocol::Frame { x: 520, y: 360, width: 80, height: 70 };
        rig.request_ok(Request::Place { id: window.id(), frame });
        app.follow_sizes(&mut rig);
        let shrink =
            |name: &str| Request::ConfigureOutput { mode_preview: None, name: name.into(), config: olo_protocol::OutputConfig { enabled: Some(true), scale: Some(2.0), ..Default::default() } };
        rig.request_ok(shrink("DSI-2"));
        rig.state.warp_pointer((570.0, 420.0).into());
        rig.request_ok(shrink("DSI-1"));
        app.follow_sizes(&mut rig);
        let space = &rig.state.space;
        let first = space.output_geometry(&rig.panels[0]).unwrap();
        assert_eq!(space.output_geometry(&rig.panels[1]).unwrap().loc.x, first.size.w);
        assert!(first.contains_rect(space.element_geometry(&window).unwrap()));
        assert!(first.to_f64().contains(rig.state.pointer.current_location()));
    });
}

#[test]
fn the_locker_gets_the_display_size_after_a_resize_and_after_rescue() {
    isolated("input_handler::touch_input_tests::the_locker_gets_the_display_size_after_a_resize_and_after_rescue", || {
        let mut rig = Rig::start();
        rig.state.backend_data.allow_resolution_change = true;
        rig.panels[0].add_mode(smithay::output::Mode { size: (512, 320).into(), refresh: 60_000 });
        let connection = Connection::from_socket(rig.locker()).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        let lock = client.locker.as_ref().unwrap().lock(&qh, ());
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let output = &client.outputs.values().find(|o| o.name == "DSI-1").unwrap().wl;
        let _role = lock.get_lock_surface(&surface, output, &qh, ());
        let mut size = |rig: &mut Rig| {
            Window::roundtrip(rig, &connection, &mut queue, &mut client);
            client.lock_size.unwrap()
        };
        assert_eq!(size(&mut rig), (640, 480));
        let mode = Some(olo_protocol::Mode { width: 512, height: 320, refresh: 60_000 });
        rig.request_ok(Request::ConfigureOutput { mode_preview: None, name: "DSI-1".into(), config: olo_protocol::OutputConfig { enabled: Some(true), mode, scale: Some(1.0), ..Default::default() } });
        let resized = size(&mut rig);
        rig.request_ok(Request::Rescue { on: true });
        assert_eq!(size(&mut rig), (640, 480));
        rig.request_ok(Request::Rescue { on: false });
        assert_eq!([resized, size(&mut rig)], [(512, 320); 2]);
    });
}

#[test]
fn leaving_saver_after_a_failed_rescue_restore_keeps_the_live_mode() {
    use olo_protocol::power_mode::{Mode, Modes, State};

    isolated("input_handler::touch_input_tests::leaving_saver_after_a_failed_rescue_restore_keeps_the_live_mode", || {
        let mut rig = Rig::start();
        rig.state.backend_data.allow_resolution_change = true;
        let panel = &rig.panels[0];
        let preferred = panel.preferred_mode().unwrap();
        let fast = smithay::output::Mode { size: (1744, 972).into(), refresh: 120_000 };
        let capped = smithay::output::Mode { refresh: 60_000, ..fast };
        panel.add_mode(fast);
        panel.add_mode(capped);
        let mode = olo_protocol::Mode { width: 1744, height: 972, refresh: fast.refresh };
        rig.state.configure_output("DSI-1", olo_protocol::OutputConfig { mode: Some(mode), scale: Some(1.0), ..Default::default() }).unwrap();
        assert_eq!(panel.current_mode(), Some(fast));
        let modes = Modes { active: Mode::PowerSaver, available: Mode::ALL.to_vec(), degraded: None, drivers: vec![] };
        rig.state.apply_power_policy(State { modes: Some(modes), ..Default::default() });

        let connection = Connection::from_socket(rig.locker()).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        let lock = client.locker.as_ref().unwrap().lock(&qh, ());
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let output = &client.outputs.values().find(|o| o.name == "DSI-1").unwrap().wl;
        let _role = lock.get_lock_surface(&surface, output, &qh, ());
        let mut layout = |rig: &mut Rig| {
            Window::roundtrip(rig, &connection, &mut queue, &mut client);
            let next = rig.state.space.output_geometry(&rig.panels[1]).unwrap().loc;
            (rig.panels[0].current_mode().unwrap(), (next.x, next.y), client.lock_size.unwrap())
        };
        assert_eq!(layout(&mut rig), (capped, (1744, 0), (1744, 972)));
        rig.state.enter_rescue();
        let safe = (preferred, (640, 0), (640, 480));
        assert_eq!(layout(&mut rig), safe);
        rig.state.backend_data.refused_refresh = Some(fast.refresh);
        rig.state.leave_rescue();
        assert_eq!(layout(&mut rig), safe);
        rig.state.backend_data.refused_refresh = None;
        rig.state.apply_power_policy(State::default());
        assert_eq!(layout(&mut rig), safe);
    });
}
// Bind the private lock protocol on a socket pair. Exercise the keyboard
// before the locker draws its first buffer, then unlock through the protocol.
pub(super) fn lock_cycle(rig: &mut Rig, start: impl FnOnce(&mut Rig), locked: impl FnOnce(&mut Rig)) {
    lock_cycle_last(rig, start, locked, |_| {});
}

/// `lock_cycle`, with `last` the last input before the unlock.
pub(super) fn lock_cycle_last(rig: &mut Rig, start: impl FnOnce(&mut Rig), locked: impl FnOnce(&mut Rig), last: impl FnOnce(&mut Rig)) {
    let (server, peer) = UnixStream::pair().unwrap();
    let locker = rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState::default())).unwrap();
    rig.state.lock.use_test_locker(locker.id());
    let connection = Connection::from_socket(peer).unwrap();
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    let mut client = Client { frame: true, ..Client::default() };
    let _registry = connection.display().get_registry(&qh, ());
    Window::roundtrip(rig, &connection, &mut queue, &mut client);
    Window::roundtrip(rig, &connection, &mut queue, &mut client);
    start(rig);
    let lock = client.locker.as_ref().unwrap().lock(&qh, ());
    let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
    let output = &client.outputs.values().next().unwrap().wl;
    let _role = lock.get_lock_surface(&surface, output, &qh, ());
    Window::roundtrip(rig, &connection, &mut queue, &mut client);
    assert!(rig.state.lock.locked());
    client.keys.clear();
    locked(rig);
    for key in [31, 106, 28] {
        // S, Right, Return
        rig.state.press_physical(&[key]);
    }
    Window::roundtrip(rig, &connection, &mut queue, &mut client);
    assert_eq!(client.keys, [31, 31, 106, 106, 28, 28], "the locker missed a press or release");
    last(rig);
    lock.unlock_and_destroy();
    Window::roundtrip(rig, &connection, &mut queue, &mut client);
    assert!(!rig.state.lock.locked());
    assert!(rig.state.overview.is_none() && !rig.state.hints.active(), "an overlay survived unlock");
}

#[test]
fn a_layer_that_gave_up_the_keyboard_while_locked_leaves_the_first_key_to_the_app() {
    isolated("input_handler::touch_input_tests::a_layer_that_gave_up_the_keyboard_while_locked_leaves_the_first_key_to_the_app", || {
        use zwlr_layer_surface_v1::KeyboardInteractivity as Keyboard;
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let mut bar = KeyboardLayer::open_with_keyboard(&mut rig, "deskbar", Keyboard::None);
        bar.client.keyboard = Some(bar.client.seat.as_ref().unwrap().get_keyboard(&bar.queue.handle(), ()));
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let bar_focused = || matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::LayerSurface(_)));
        for mode in [Keyboard::Exclusive, Keyboard::None, Keyboard::OnDemand] {
            // The next drag must take the keyboard on its first commit, before Escape.
            bar.set_keyboard(&mut rig, Keyboard::Exclusive);
            assert!(bar_focused(), "Deskbar did not get the keyboard at the start of the drag");
            lock_cycle(
                &mut rig,
                |r| r.state.lock_screen(),
                |r| {
                    bar.set_keyboard(r, mode);
                    assert!(matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::Surface(_))));
                },
            );
            let focused = bar_focused();
            rig.state.press_physical(&[30]);
            bar.sync(&mut rig);
            let first = (focused, app.take_keys(&mut rig), std::mem::take(&mut bar.client.keys));
            if mode == Keyboard::None {
                assert_eq!(first, (false, vec![30, 30], vec![]), "the app should get both the press and release of A");
            } else {
                assert_eq!(first, (true, vec![], vec![30, 30]), "the layer still wants the keyboard in {mode:?}");
            }
        }
    });
}

#[test]
fn unlock_skips_a_layer_whose_display_left() {
    isolated("input_handler::touch_input_tests::unlock_skips_a_layer_whose_display_left", || {
        let mut rig = Rig::start();
        // Use separate clients so we can tell which one got the key.
        let mut bar = Window::framed(&mut rig, 1);
        let id = rig.state.focused_window().unwrap().id();
        rig.request_ok(Request::Minimize { id });
        let mut app = Window::framed(&mut rig, 0);
        let front = rig.state.focused_window().unwrap();
        let (surface, layer) = bar.open_deskbar(&mut rig, "DSI-2");
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        surface.commit();
        bar.sync(&mut rig);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        assert!(matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::LayerSurface(_))));
        let gone = rig.panels[1].clone();
        lock_cycle_last(
            &mut rig,
            |r| r.state.lock_screen(),
            |_| {},
            |r| {
                r.state.test_display_gone(&gone);
                bar.sync(r);
                // The client heard Closed but hasn't destroyed its layer yet.
                assert_eq!(bar.client.layer_closes, 1);
                assert!(!layer_shows(r, "deskbar"));
            },
        );
        let focused = rig.state.has_keyboard(&front);
        rig.state.press_physical(&[30]);
        assert_eq!((focused, app.take_keys(&mut rig), bar.take_keys(&mut rig)), (true, vec![30, 30], vec![]));
    });
}

#[test]
fn unlock_skips_windows_that_withdrew_their_buffers() {
    isolated("input_handler::touch_input_tests::unlock_skips_windows_that_withdrew_their_buffers", || {
        use zwlr_layer_surface_v1::KeyboardInteractivity as Keyboard;
        let mut rig = Rig::start();
        let mut back = Window::framed(&mut rig, 0);
        let back_id = rig.state.focused_window().unwrap().id();
        let mut front = Window::framed(&mut rig, 2);
        let id = rig.state.focused_window().unwrap().id();
        rig.request_ok(Request::Activate { id });
        assert_eq!(rig.state.space.elements().next_back().unwrap().id(), id);
        let mut bar = KeyboardLayer::open_with_keyboard(&mut rig, "deskbar", Keyboard::None);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let mut results = Vec::new();
        for last in [false, true] {
            bar.set_keyboard(&mut rig, Keyboard::Exclusive);
            assert!(matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::LayerSurface(_))));
            lock_cycle(
                &mut rig,
                |r| r.state.lock_screen(),
                |r| {
                    let leaving = if last { &mut back } else { &mut front };
                    leaving.unmap_for_good(r);
                    bar.set_keyboard(r, Keyboard::None);
                },
            );
            let focused = rig.state.focused_window().map(|w| w.id());
            let cleared = keyboard.current_focus().is_none();
            rig.state.press_physical(&[30]);
            results.push((focused, cleared, back.take_keys(&mut rig), front.take_keys(&mut rig)));
        }
        assert_eq!(results, [(Some(back_id), false, vec![30, 30], vec![]), (None, true, vec![], vec![])]);
    });
}

#[test]
fn unlock_leaves_a_new_exclusive_request_for_the_next_commit() {
    isolated("input_handler::touch_input_tests::unlock_leaves_a_new_exclusive_request_for_the_next_commit", || {
        use zwlr_layer_surface_v1::KeyboardInteractivity as Keyboard;
        let mut rig = Rig::start();
        let _app = Window::framed(&mut rig, 0);
        let front = rig.state.focused_window().unwrap();
        let mut bar = KeyboardLayer::open_with_keyboard(&mut rig, "deskbar", Keyboard::None);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let bar_focused = || matches!(keyboard.current_focus(), Some(crate::focus::KeyboardFocusTarget::LayerSurface(_)));
        lock_cycle(&mut rig, |r| r.state.lock_screen(), |r| bar.set_keyboard(r, Keyboard::Exclusive));
        assert!(rig.state.has_keyboard(&front));
        bar._surface.commit();
        bar.sync(&mut rig);
        assert!(bar_focused(), "the first commit after unlock should take the keyboard before the first key");

        // A layer that got focus back at unlock has no request left to serve.
        for release in [false, true] {
            lock_cycle(
                &mut rig,
                |r| r.state.lock_screen(),
                |r| {
                    if release {
                        bar.set_keyboard(r, Keyboard::None);
                    }
                    bar.set_keyboard(r, Keyboard::Exclusive);
                },
            );
            assert!(bar_focused());
            rig.state.focus_window(&front);
            bar._surface.commit();
            bar.sync(&mut rig);
            assert!(rig.state.has_keyboard(&front), "an ordinary commit took focus twice");
            rig.state.press_physical(&[30]);
            assert!(bar_focused());
        }
    });
}

/// A locker can replace a window as soon as either its lock role or
/// its wl_surface goes away. Destroying the other half later must leave
/// the replacement alone.
#[test]
fn a_lock_window_can_be_replaced_in_either_destruction_order() {
    isolated("input_handler::touch_input_tests::a_lock_window_can_be_replaced_in_either_destruction_order", || {
        let mut rig = Rig::start();
        let connection = Connection::from_socket(rig.locker()).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        let mut sync = |rig: &mut Rig, client: &mut Client| Window::roundtrip(rig, &connection, &mut queue, client);
        sync(&mut rig, &mut client);
        sync(&mut rig, &mut client);
        let lock = client.locker.as_ref().unwrap().lock(&qh, ());
        let compositor = client.compositor.clone().unwrap();
        let output = client.outputs.values().find(|o| o.name == rig.panels[0].name()).unwrap().wl.clone();
        let cover = || {
            let surface = compositor.create_surface(&qh, ());
            let role = lock.get_lock_surface(&surface, &output, &qh, ());
            (surface, role)
        };
        let (first, first_role) = cover();
        sync(&mut rig, &mut client);
        assert!(rig.state.lock.surface_for(&rig.panels[0]).is_some());
        first_role.destroy();
        sync(&mut rig, &mut client);
        assert!(rig.state.lock.surface_for(&rig.panels[0]).is_none(), "the destroyed role still takes input");
        let (second, second_role) = cover();
        first.destroy();
        sync(&mut rig, &mut client);
        assert!(rig.state.lock.surface_for(&rig.panels[0]).is_some());
        second.destroy();
        let (third, third_role) = cover();
        second_role.destroy();
        sync(&mut rig, &mut client);
        assert!(rig.state.lock.surface_for(&rig.panels[0]).is_some());

        // Opening the lid republishes the same panel. The old window
        // can still be closing when the locker covers the new global.
        let panel = rig.panels[0].name();
        rig.state.plug_display(&panel, false).unwrap();
        rig.state.plug_display(&panel, true).unwrap();
        sync(&mut rig, &mut client);
        sync(&mut rig, &mut client);
        let returned = &client.outputs.values().find(|o| o.name == panel).unwrap().wl;
        assert_ne!(returned, &output);
        let surface = compositor.create_surface(&qh, ());
        let _role = lock.get_lock_surface(&surface, returned, &qh, ());
        third_role.destroy();
        third.destroy();
        sync(&mut rig, &mut client);
        assert!(rig.state.lock.surface_for(&rig.panels[0]).is_some());
        assert!(rig.state.lock.locked());
        lock.unlock_and_destroy();
        sync(&mut rig, &mut client);
        assert!(!rig.state.lock.locked());
    });
}

#[test]
fn two_bindings_of_one_output_cannot_take_two_live_lock_windows() {
    use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_v1::Error;

    isolated("input_handler::touch_input_tests::two_bindings_of_one_output_cannot_take_two_live_lock_windows", || {
        let mut rig = Rig::start();
        let connection = Connection::from_socket(rig.locker()).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        let (&global, output) = client.outputs.iter().next().unwrap();
        let other = registry.bind(global, 4, &qh, global);
        let lock = client.locker.as_ref().unwrap().lock(&qh, ());
        for wl in [&output.wl, &other] {
            let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
            lock.get_lock_surface(&surface, wl, &qh, ());
        }
        let before = client.synced;
        connection.display().sync(&qh, ());
        queue.flush().unwrap();
        rig.until("no answer to the second lock request", |_| {
            if let Some(guard) = queue.prepare_read()
                && ready(guard.connection_fd().as_raw_fd(), 0)
                && guard.read().is_err()
            {
                return true;
            }
            queue.dispatch_pending(&mut client).unwrap();
            assert_eq!(client.synced, before, "the compositor accepted a second lock window");
            false
        });
        let error = connection.protocol_error().unwrap();
        assert_eq!(error.object_interface, "ext_session_lock_v1");
        assert_eq!(error.code, Error::DuplicateOutput as u32);
        assert!(rig.state.lock.locked(), "disconnecting the locker unlocked the session");
        rig.until("the disconnected locker still owns a window", |rig| rig.state.lock.surfaces().next().is_none());
        lock_cycle(&mut rig, |rig| assert!(rig.state.lock.locked()), |rig| assert_eq!(rig.state.lock.surfaces().count(), 1));
    });
}

/// Locked, with a lock window on every display, as olo-lock covers them:
/// the keyboard goes to the window with the password box. olo-lock puts
/// the box on the first display `olo_protocol::password_displays` lists,
/// which is the main display, or the first that can be seen while the
/// main one is dark. The built-in panel turned down to dark passes the
/// keyboard to the next, and brightened takes it back (typing went to
/// the dark panel while the box was on the monitor: found on a laptop
/// with a monitor, 2026-12-14). A monitor made the main display takes
/// the box and the keyboard (both stayed on the first display, whichever
/// was main).
#[test]
fn the_keyboard_goes_to_the_lock_on_a_display_that_can_be_seen() {
    isolated("input_handler::touch_input_tests::the_keyboard_goes_to_the_lock_on_a_display_that_can_be_seen", || {
        let mut rig = Rig::start();
        rig.state.displays_changed();
        let monitor = rig.attach("DP-1");
        let (server, peer) = UnixStream::pair().unwrap();
        let locker = rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState::default())).unwrap();
        rig.state.lock.use_test_locker(locker.id());
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client { frame: true, ..Client::default() };
        let _registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        let lock = client.locker.as_ref().unwrap().lock(&qh, ());
        let outputs: Vec<_> = client.outputs.values().map(|o| o.wl.clone()).collect();
        let covers: Vec<_> = outputs
            .iter()
            .map(|wl| {
                let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
                let role = lock.get_lock_surface(&surface, wl, &qh, ());
                (surface, role)
            })
            .collect();
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        assert!(rig.state.lock.locked());
        // Which display's lock window has the keyboard.
        let typed_on = |rig: &Rig| {
            let focus = rig.state.seat.get_keyboard().unwrap().current_focus();
            let Some(crate::focus::KeyboardFocusTarget::Surface(s)) = focus else { return None };
            rig.state.space.outputs().find(|o| rig.state.lock.surface_for(o) == Some(&s)).map(|o| o.name())
        };
        // Where olo-lock puts the password box, from what it is told.
        let box_on = |rig: &Rig| olo_protocol::password_displays(&rig.state.output_infos()).into_iter().next();
        assert_eq!(typed_on(&rig).as_deref(), Some("DSI-1"));
        assert_eq!(box_on(&rig).as_deref(), Some("DSI-1"));
        rig.state.set_brightness(0.0);
        let now = typed_on(&rig);
        assert!(now.is_some() && now.as_deref() != Some("DSI-1"), "the dark panel kept the keyboard: {now:?}");
        assert_eq!(now, box_on(&rig), "the keyboard isn't where the box is");
        rig.state.set_brightness(0.6);
        assert_eq!(typed_on(&rig).as_deref(), Some("DSI-1"));
        let mut settings = rig.state.settings.clone();
        settings.display.main = Some(crate::desktop::display_key(&monitor));
        rig.state.apply_settings(settings);
        assert_eq!(box_on(&rig).as_deref(), Some("DP-1"), "the box isn't on the main display");
        assert_eq!(typed_on(&rig).as_deref(), Some("DP-1"), "the keyboard must follow the box before the first key");
        drop(covers);
        lock.unlock_and_destroy();
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        assert!(!rig.state.lock.locked());
    });
}

/// The login screen has a window on every display, as olo-greeter opens
/// them. The window with the password box asks for the keyboard and the
/// others don't. When the box moves to another display (one made main),
/// that display's window, already shown, asks for the keyboard and has
/// it from then on, before any key is pressed. It used to stay with the
/// window the box had left until a key came (found in review of the
/// greeter's change, 2026-12-15).
#[test]
fn the_keyboard_follows_the_login_screens_password_box_to_another_display() {
    isolated("input_handler::touch_input_tests::the_keyboard_follows_the_login_screens_password_box_to_another_display", || {
        use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity as Keyboard};
        // (The rig's two panels, DSI-1 and DSI-2.)
        let mut rig = Rig::start();
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState::default())).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let _registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        let screens: std::collections::HashMap<String, _> = client
            .outputs
            .values()
            .map(|output| {
                let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
                let layer = client.layers.as_ref().unwrap().get_layer_surface(&surface, Some(&output.wl), zwlr_layer_shell_v1::Layer::Overlay, crate::power::LOGIN_LAYER.into(), &qh, surface.clone());
                layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
                layer.set_keyboard_interactivity(if output.name == "DSI-1" { Keyboard::Exclusive } else { Keyboard::None });
                surface.commit();
                (output.name.clone(), (surface, layer))
            })
            .collect();
        assert_eq!(screens.len(), 2);
        // Each window shows once it has drawn the size it was asked to be.
        let drawn = |rig: &Rig| {
            rig.state.space.outputs().all(|o| {
                layer_map_for_output(o).layers().any(|l| {
                    l.namespace() == crate::power::LOGIN_LAYER
                        && smithay::wayland::compositor::with_states(l.wl_surface(), |s| s.data_map.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>().is_some_and(|d| d.lock().unwrap().buffer().is_some()))
                })
            })
        };
        let deadline = Instant::now() + HANG_GUARD;
        while !drawn(&rig) {
            Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
            assert!(Instant::now() < deadline, "hit the hang guard waiting for the login screen's windows to show");
        }
        // Which display's login window has the keyboard.
        let typed_on = |rig: &Rig| {
            let focus = rig.state.seat.get_keyboard().unwrap().current_focus();
            let Some(crate::focus::KeyboardFocusTarget::LayerSurface(s)) = focus else { return None };
            rig.state.space.outputs().find(|o| layer_map_for_output(o).layers().any(|l| l.wl_surface() == s.wl_surface())).map(|o| o.name())
        };
        assert_eq!(typed_on(&rig).as_deref(), Some("DSI-1"));

        // The box moves to DSI-2: DSI-1's window lets the keyboard go and
        // DSI-2's asks for it, each with a commit and nothing drawn anew.
        for (name, keyboard) in [("DSI-1", Keyboard::None), ("DSI-2", Keyboard::Exclusive)] {
            let (surface, layer) = &screens[name];
            layer.set_keyboard_interactivity(keyboard);
            surface.commit();
        }
        Window::roundtrip(&mut rig, &connection, &mut queue, &mut client);
        assert_eq!(typed_on(&rig).as_deref(), Some("DSI-2"), "the keyboard stayed behind when the password box moved");
    });
}

fn lock_by_shortcut(rig: &mut Rig, key: u32) {
    rig.state.press_physical(&[29, 125, key]);
    assert!(rig.state.lock.locked(), "the overlay took the Lock shortcut");
}

#[test]
fn a_shortcut_letter_never_selects_a_keyboard_hint() {
    isolated("input_handler::touch_input_tests::a_shortcut_letter_never_selects_a_keyboard_hint", || shortcut_over_letters(false));
}

#[test]
fn a_shortcut_letter_never_selects_an_overview_window() {
    isolated("input_handler::touch_input_tests::a_shortcut_letter_never_selects_an_overview_window", || shortcut_over_letters(true));
}

fn shortcut_over_letters(overview: bool) {
    let mut rig = Rig::start();
    let mut amber = Window::framed(&mut rig, 0);
    let _blue = Window::framed(&mut rig, 1);
    let front = rig.state.space.elements().find(|w| w.title() == "Amber").unwrap().clone();
    let other = rig.state.space.elements().find(|w| w.title() == "Blue").unwrap().clone();
    rig.state.settings.keyboard.hints = true;
    rig.state.focus_window(&front);
    const H: u32 = 35;
    assert!(rig.state.synthetic_input(olo_protocol::SyntheticEvent::Key { key: H, pressed: true }));
    let letter = if overview {
        rig.state.open_overview();
        rig.state.overview_info().windows.into_iter().find(|w| w.id == other.id()).unwrap().letter.unwrap()
    } else {
        rig.state.toggle_hints();
        let deadline = Instant::now() + HANG_GUARD;
        while rig.state.hints.showing().is_empty() {
            rig.step();
            assert!(Instant::now() < deadline, "waiting for the other window's hint");
        }
        rig.state.hints.infos().into_iter().find(|h| h.role == "Window" && h.name.as_deref() == Some("Blue")).unwrap().label
    };
    assert!(rig.state.synthetic_input(olo_protocol::SyntheticEvent::Key { key: H, pressed: false }));
    assert_eq!(amber.take_strokes(&mut rig), [(H, true), (H, false)]);
    let key = olo_protocol::letters::us_key(letter.to_ascii_lowercase().chars().next().unwrap()).unwrap();
    for chord in [vec![29, 56, 125, key], vec![125, key], vec![56, key], vec![42, key]] {
        rig.state.press_physical(&chord);
        assert_eq!(rig.state.focused_window().as_ref(), Some(&front), "the shortcut {chord:?} chose {letter}");
        assert!(!amber.take_keys(&mut rig).contains(&key), "the shortcut typed into the window");
    }
    // Control alone picks a letter and asks to make that window main.
    rig.state.press_physical(&[29, key]);
    assert_eq!(rig.state.focused_window(), Some(other));
}

#[test]
fn screen_lock_keeps_overview_letters_on_the_lock_surface() {
    isolated("input_handler::touch_input_tests::screen_lock_keeps_overview_letters_on_the_lock_surface", || {
        let mut rig = Rig::start();
        let mut amber = Window::framed(&mut rig, 0);
        let mut blue = Window::framed(&mut rig, 1);
        let front = rig.state.space.elements().find(|w| w.title() == "Amber").unwrap().clone();
        let parked = rig.state.space.elements().find(|w| w.title() == "Blue").unwrap().clone();
        rig.state.move_to_workspace(&parked, 1);
        rig.state.focus_window(&front);
        rig.state.open_overview();
        let info = rig.state.overview_info();
        assert!(info.windows.iter().any(|w| w.id == parked.id() && w.letter.as_deref() == Some("S")));
        lock_cycle(
            &mut rig,
            |r| {
                r.request_ok(Request::Lock);
                assert!(r.state.lock.locked());
            },
            |_| {},
        );
        assert!(amber.take_keys(&mut rig).is_empty() && blue.take_keys(&mut rig).is_empty());
        assert_eq!(rig.state.showing(&rig.panels[1]), 0);
        assert_eq!(rig.state.focused_window(), Some(front));
        rig.state.open_overview();
        rig.state.press_physical(&[31]);
        assert_eq!(rig.state.focused_window(), Some(parked));
        // The lock client can also request the cover itself, without IPC.
        lock_cycle(&mut rig, |r| r.state.open_overview(), |r| assert!(r.state.overview.is_none()));
    });
}

#[test]
fn screen_lock_cancels_an_overview_drag_before_release() {
    isolated("input_handler::touch_input_tests::screen_lock_cancels_an_overview_drag_before_release", || {
        let mut rig = Rig::start();
        let _client = Window::framed(&mut rig, 0);
        let window = rig.state.space.elements().next().unwrap().clone();
        lock_cycle(
            &mut rig,
            |r| {
                let state = &mut r.state;
                state.open_overview();
                let info = state.overview_info();
                let from = info.windows[0].frame;
                let to = info.panes.iter().find(|p| p.new && p.output == r.panels[1].name()).unwrap().frame;
                for (frame, press) in [(from, true), (to, false)] {
                    state.warp_pointer(((frame.x + frame.width / 2) as f64, (frame.y + frame.height / 2) as f64).into());
                    state.overview_pointer();
                    if press {
                        assert!(state.overview_button(super::SYNTHETIC_DEVICE, BTN_LEFT, true));
                    }
                }
                state.lock_screen();
            },
            |r| {
                r.state.pointer_button(super::SYNTHETIC_DEVICE, BTN_LEFT, super::wl_pointer::ButtonState::Released, InputTime::now());
                assert_eq!(r.state.workspace_of(&window), 0);
                assert_eq!(r.state.display_of(&window).as_ref(), Some(&r.panels[0]));
            },
        );
    });
}

#[test]
fn screen_lock_cancels_pending_hints_and_honours_the_lock_binding() {
    isolated("input_handler::touch_input_tests::screen_lock_cancels_pending_hints_and_honours_the_lock_binding", || {
        let mut rig = Rig::start();
        let _windows = [Window::framed(&mut rig, 0), Window::framed(&mut rig, 1)];
        rig.state.settings.keyboard.hints = true;
        lock_cycle(
            &mut rig,
            |r| {
                r.state.toggle_hints();
                assert!(r.state.hints.active());
                r.state.lock_screen();
                assert!(!r.state.hints.active(), "still fetching hints under the lock");
            },
            |r| assert!(!r.state.hints.active()),
        );
        lock_cycle(
            &mut rig,
            |r| {
                r.state.toggle_hints();
                let deadline = Instant::now() + HANG_GUARD;
                while r.state.hints.showing().is_empty() {
                    r.step();
                    assert!(Instant::now() < deadline, "waiting for the other window's hint");
                }
                lock_by_shortcut(r, 16);
            },
            |r| assert!(!r.state.hints.active()),
        );
    });
}

#[test]
fn screen_lock_shortcut_works_in_overview() {
    isolated("input_handler::touch_input_tests::screen_lock_shortcut_works_in_overview", || {
        let mut rig = Rig::start();
        for key in [16, 38] {
            if key == 38 {
                rig.state.keymap.set_bindings(vec![("Ctrl+Cmd+L".parse().unwrap(), olo_protocol::Shortcut::Lock)]);
            }
            lock_cycle(
                &mut rig,
                |r| {
                    r.state.open_overview();
                    assert!(r.state.overview_info().shown);
                    lock_by_shortcut(r, key);
                },
                |r| assert!(r.state.overview.is_none()),
            );
        }
    });
}

/// Deskbar can send bind before it reads global_remove. The returned
/// panel uses the same Output, with a new registry name.
#[test]
fn a_late_output_bind_survives_without_claiming_the_returned_panel() {
    isolated("input_handler::touch_input_tests::a_late_output_bind_survives_without_claiming_the_returned_panel", || {
        let mut rig = Rig::start();
        let panel = rig.panels[1].clone();
        let publication = || panel.user_data().get::<crate::desktop::OutputGlobal>().unwrap().0.borrow().clone().unwrap();
        let first = publication();
        let backend = rig.state.display_handle.backend_handle();
        let (server, peer) = UnixStream::pair().unwrap();
        rig.state.display_handle.insert_client(server, std::sync::Arc::new(ClientState::default())).unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client::default();
        let registry = connection.display().get_registry(&qh, ());
        let mut sync = |rig: &mut Rig, client: &mut Client| Window::roundtrip(rig, &connection, &mut queue, client);
        sync(&mut rig, &mut client);
        sync(&mut rig, &mut client);
        let (&name, seen) = client.outputs.iter().find(|(_, o)| o.name == panel.name()).unwrap();
        let old = seen.wl.clone();
        let late = registry.bind(name, 4, &qh, name);
        // Neither the bind nor the client's follow-up requests have
        // reached the server. Disconnect and republish this same panel.
        rig.state.plug_display(&panel.name(), false).unwrap();
        rig.state.plug_display(&panel.name(), true).unwrap();
        let current = publication();
        for output in [old, late] {
            let xdg = client.xdg_outputs.as_ref().unwrap().get_xdg_output(&output, &qh, name);
            let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
            let layer = client.layers.as_ref().unwrap().get_layer_surface(&surface, Some(&output), zwlr_layer_shell_v1::Layer::Top, "deskbar".into(), &qh, surface.clone());
            layer.set_size(172, 200);
            surface.commit();
            sync(&mut rig, &mut client);
            assert!(!layer_shows(&rig, "deskbar"));
            layer.destroy();
            surface.destroy();
            xdg.destroy();
            output.release();
        }
        sync(&mut rig, &mut client);
        assert_eq!(client.layer_closes, 2);
        assert!(!client.outputs.contains_key(&name));
        assert_eq!(client.outputs.values().filter(|o| o.name == panel.name()).count(), 1);
        assert!(backend.global_info(first.clone()).unwrap().disabled);
        rig.until("the withdrawn output stayed registered", |_| backend.global_info(first.clone()).is_err());
        assert!(!backend.global_info(current).unwrap().disabled);
        let returned = client.outputs.values().find(|o| o.name == panel.name()).unwrap();
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let layer = client.layers.as_ref().unwrap().get_layer_surface(&surface, Some(&returned.wl), zwlr_layer_shell_v1::Layer::Top, "deskbar".into(), &qh, surface.clone());
        layer.set_size(172, 200);
        surface.commit();
        sync(&mut rig, &mut client);
        assert!(layer_map_for_output(&panel).layers().any(|l| l.namespace() == "deskbar"));
    });
}

/// A dock can reconnect between Deskbar binding the output and asking
/// for its bar. The connector name is the same on both sides of the gap.
#[test]
fn a_late_bar_for_a_disconnected_output_closes_and_can_reopen() {
    isolated("input_handler::touch_input_tests::a_late_bar_for_a_disconnected_output_closes_and_can_reopen", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let open = |w: &Window| {
            let qh = w.queue.handle();
            let output = w.client.outputs.values().find(|o| o.name == "DP-1").unwrap();
            let surface = w.client.compositor.as_ref().unwrap().create_surface(&qh, ());
            let layer = w.client.layers.as_ref().unwrap().get_layer_surface(&surface, Some(&output.wl), zwlr_layer_shell_v1::Layer::Top, "deskbar".into(), &qh, surface.clone());
            layer.set_size(172, 200);
            surface.commit();
            (surface, layer)
        };
        let mut results = Vec::new();
        for held in [false, true] {
            let old = rig.attach("DP-1");
            window.sync(&mut rig);
            window.sync(&mut rig);
            rig.detach("DP-1");
            let _keep_alive = held.then_some(old);
            let new = rig.attach("DP-1");

            // The request is already on its way when global_remove arrives.
            let before = window.client.layer_closes;
            let (surface, layer) = open(&window);
            window.sync(&mut rig);
            results.push((window.client.layer_closes - before, layer_shows(&rig, "deskbar")));
            layer.destroy();
            surface.destroy();
            window.sync(&mut rig);

            let (surface, layer) = open(&window);
            window.sync(&mut rig);
            assert!(layer_map_for_output(&new).layers().any(|l| l.namespace() == "deskbar"));
            layer.destroy();
            surface.destroy();
            window.sync(&mut rig);
            rig.detach("DP-1");
        }
        assert_eq!(results, [(1, false), (1, false)], "close once without placing a second bar on the main display");
    });
}

#[test]
fn clients_see_the_last_point_of_a_scaled_display() {
    isolated("input_handler::touch_input_tests::clients_see_the_last_point_of_a_scaled_display", || {
        let mut rig = Rig::start();
        let panel = rig.attach_sized("DP-1", 1372, 900);
        let set = |rig: &mut Rig, scale, rotation| {
            rig.state.configure_output("DP-1", olo_protocol::OutputConfig { scale: Some(scale), rotation: Some(rotation), ..Default::default() }).unwrap();
        };
        set(&mut rig, 3., 0);
        let mut window = Window::framed(&mut rig, 0);
        let (&global, seen) = window.client.outputs.iter().find(|(_, o)| o.name == "DP-1").unwrap();
        window.client.xdg_outputs.as_ref().unwrap().get_xdg_output(&seen.wl, &window.queue.handle(), global);
        let mut sizes = Vec::new();
        // An initial bind, an exact division, more than half a point
        // left over, then a single pixel left over after rotation.
        for (scale, rotation, expected) in [(3., 0, (458, 300)), (2., 0, (686, 450)), (1.5, 0, (915, 600)), (3., 90, (300, 458))] {
            if !sizes.is_empty() {
                set(&mut rig, scale, rotation);
            }
            window.sync(&mut rig);
            let bounds = rig.state.space.output_geometry(&panel).unwrap();
            assert_eq!((bounds.size.w, bounds.size.h), expected);
            let x = f64::from(bounds.loc.x + bounds.size.w - 1) + 0.1;
            let y = f64::from(bounds.loc.y + bounds.size.h - 1) + 0.1;
            rig.request_ok(Request::Synthetic { events: vec![olo_protocol::SyntheticEvent::Move { x, y }] });
            assert_eq!(rig.ask(&Request::PointerDisplay).0, Reply::Display { name: Some("DP-1".into()) });
            sizes.push((expected, window.client.outputs[&global].size));
        }
        assert!(sizes.iter().all(|(layout, reported)| Some(*layout) == *reported), "layout and xdg-output sizes: {sizes:?}");
    });
}

fn open_picker(rig: &mut Rig) -> (Window, wl_surface::WlSurface) {
    use zwlr_layer_surface_v1::Anchor;
    let mut app = Window::framed(rig, 0);
    let qh = app.queue.handle();
    let output = &app.client.outputs.values().find(|o| o.name == "DP-1").unwrap().wl;
    let surface = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
    let layer = app.client.layers.as_ref().unwrap().get_layer_surface(&surface, Some(output), zwlr_layer_shell_v1::Layer::Overlay, "screenshot-region".into(), &qh, surface.clone());
    layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
    surface.commit();
    rig.until("the picker was never configured", |rig| {
        app.sync(rig);
        app.client.layer_size.is_some()
    });
    app.sync(rig);
    (app, surface)
}

#[test]
fn a_full_layer_covers_the_last_pixel_after_scaling_and_rotation() {
    use olo_protocol::SyntheticEvent::{Button, Move};
    use wl_pointer::ButtonState::{Pressed, Released};

    isolated("input_handler::touch_input_tests::a_full_layer_covers_the_last_pixel_after_scaling_and_rotation", || {
        let mut rig = Rig::start();
        let panel = rig.attach_sized("DP-1", 3436, 1406);
        let peer = rig.attach("DP-2");
        let (mut app, _surface) = open_picker(&mut rig);
        let click = |rig: &mut Rig, app: &mut Window| {
            for pressed in [true, false] {
                assert!(rig.state.synthetic_input(Button { button: 0x110, pressed }));
            }
            app.take_buttons(rig)
        };
        // At 175% the nearest whole point would leave both edges bare.
        // At 125% the pointer can reach a fraction beyond the last pixel.
        for (scale, rotation, pixels, points) in
            [(1.75, 0, (3436, 1406), (1964, 804)), (1.25, 0, (3436, 1406), (2749, 1125)), (1.75, 90, (1406, 3436), (804, 1964)), (2., 0, (3436, 1406), (1718, 703))]
        {
            app.client.layer_size = None;
            rig.state.configure_output("DP-1", olo_protocol::OutputConfig { scale: Some(scale), rotation: Some(rotation), ..Default::default() }).unwrap();
            rig.until("the picker did not resize", |rig| {
                app.sync(rig);
                app.client.layer_size.is_some()
            });
            app.sync(&mut rig);
            assert_eq!(app.client.layer_size, Some(points));
            let screen = rig.state.space.output_geometry(&panel).unwrap();
            let seam = screen.loc.x + screen.size.w;
            rig.state.space.map_output(&peer, (seam, screen.loc.y));
            let x = f64::from(seam) - 1. / 256.;
            let y = f64::from(screen.loc.y + screen.size.h) - 1. / 256.;
            app.client.pointer_path.clear();
            assert!(rig.state.synthetic_input(Move { x, y }));
            app.sync(&mut rig);
            let &(_, u, v) = app.client.pointer_path.last().expect("the picker missed the corner");
            assert_eq!(((u * scale).floor() as i32, (v * scale).floor() as i32), (pixels.0 - 1, pixels.1 - 1));
            assert_eq!(click(&mut rig, &mut app), [Pressed, Released]);

            let adjacent = rig.state.space.output_geometry(&peer).unwrap();
            let y = f64::from(screen.loc.y) + f64::from(screen.size.h.min(adjacent.size.h)) / 2.;
            assert!(rig.state.synthetic_input(Move { x: f64::from(seam), y }));
            assert_eq!(rig.ask(&Request::PointerDisplay).0, Reply::Display { name: Some("DP-2".into()) });
            assert!(click(&mut rig, &mut app).is_empty(), "the picker got a click on the next display");
        }
    });
}

#[test]
fn a_full_layer_receives_a_drag_from_the_last_fraction_of_its_display() {
    use olo_protocol::SyntheticEvent::{Button, Move};
    use wl_pointer::ButtonState::{Pressed, Released};

    isolated("input_handler::touch_input_tests::a_full_layer_receives_a_drag_from_the_last_fraction_of_its_display", || {
        let mut rig = Rig::start();
        // Like a 3440 × 1440 display, with two more rows to test both axes.
        let panel = rig.attach_sized("DP-1", 3440, 1442);
        rig.state.configure_output("DP-1", olo_protocol::OutputConfig { scale: Some(1.5), ..Default::default() }).unwrap();
        let peer = rig.attach("DP-2");
        let screen = rig.state.space.output_geometry(&panel).unwrap();
        assert_eq!((screen.size.w, screen.size.h), (2294, 962));
        rig.state.space.map_output(&peer, (screen.loc.x + screen.size.w, screen.loc.y));
        let at = |x: f64, y: f64| (x + f64::from(screen.loc.x), y + f64::from(screen.loc.y));

        let (mut app, surface) = open_picker(&mut rig);
        let qh = app.queue.handle();
        for (x, y) in [(2293.25, 400.), (200., 961.25), (2293.75, 961.75)] {
            app.client.pointer_path.clear();
            let (global_x, global_y) = at(x, y);
            assert!(rig.state.synthetic_input(Move { x: global_x, y: global_y }));
            app.sync(&mut rig);
            let &(_, u, v) = app.client.pointer_path.last().expect("the picker missed its edge");
            assert_eq!((u.floor(), v.floor()), (x.min(2292.), y.min(960.)));
            let (x, y) = at(240., 360.);
            for e in [Button { button: 0x110, pressed: true }, Move { x, y }, Button { button: 0x110, pressed: false }] {
                assert!(rig.state.synthetic_input(e));
            }
            assert_eq!(app.take_buttons(&mut rig), [Pressed, Released]);
        }

        let input = app.client.compositor.as_ref().unwrap().create_region(&qh, ());
        input.add(0, 0, 2293, 961);
        input.subtract(2292, 400, 1, 20);
        surface.set_input_region(Some(&input));
        input.destroy();
        surface.commit();
        app.sync(&mut rig);
        assert!(rig.state.surface_under(at(2293.25, 410.).into()).is_none(), "input hole");
        assert!(rig.state.surface_under(at(2293.25, 440.).into()).is_some(), "visible edge");
        // The neighboring panel can have fewer logical rows at its own scale.
        let adjacent = rig.state.space.output_geometry(&peer).unwrap();
        let shared_y = f64::from(screen.size.h.min(adjacent.size.h)) / 2.;
        assert!(rig.state.surface_under(at(2293.75, shared_y).into()).is_some(), "picker up to the seam");
        let (x, y) = at(2294., shared_y);
        assert!(adjacent.to_f64().contains((x, y)), "the seam must meet DP-2");
        assert!(rig.state.surface_under((x, y).into()).is_none(), "neighboring display");
        assert!(rig.state.synthetic_input(Move { x, y }));
        assert_eq!(rig.ask(&Request::PointerDisplay).0, Reply::Display { name: Some("DP-2".into()) });
    });
}

#[test]
fn clients_learn_where_a_display_moves_to() {
    isolated("input_handler::touch_input_tests::clients_learn_where_a_display_moves_to", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let manager = window.client.xdg_outputs.as_ref().unwrap();
        for (&global, seen) in &window.client.outputs {
            manager.get_xdg_output(&seen.wl, &window.queue.handle(), global);
        }
        let check = |window: &mut Window, rig: &mut Rig| {
            window.sync(rig);
            for panel in &rig.panels {
                let name = panel.name();
                let at: (i32, i32) = rig.state.space.output_geometry(panel).unwrap().loc.into();
                let seen = window.client.outputs.values().find(|o| o.name == name).unwrap();
                assert_eq!(seen.published, Some((at, at)), "{name} geometry and logical position at wl_output.done");
            }
        };
        check(&mut window, &mut rig);
        rig.state.configure_output("DSI-2", olo_protocol::OutputConfig { position: Some((-WIDTH, 0)), ..Default::default() }).unwrap();
        assert_ne!(rig.state.space.output_geometry(&rig.panels[0]).unwrap().loc.x, 0);
        check(&mut window, &mut rig);
    });
}

#[test]
fn overview_wakes_the_display_showing_a_parked_window() {
    use wayland_client::Proxy;

    isolated("input_handler::touch_input_tests::overview_wakes_the_display_showing_a_parked_window", || {
        let mut rig = Rig::start();
        // A wallpaper load finishing during pre_repaint can wake both
        // panels independently of the client's commit. Use a plain desk.
        rig.state.settings.wallpaper = None;
        let mut client = Window::framed(&mut rig, 1);
        let window = rig.state.space.elements().next().unwrap().clone();
        rig.state.move_to_workspace(&window, 1);
        client.sync(&mut rig);
        let damage = |rig: &mut Rig, client: &mut Window| {
            rig.state.backend_data.woken.clear();
            client._surface.damage(0, 0, 1, 1);
            client._surface.commit();
            client.sync(rig);
            std::mem::take(&mut rig.state.backend_data.woken)
        };
        assert!(damage(&mut rig, &mut client).is_empty(), "a hidden window woke a display");
        rig.state.open_overview();
        assert_eq!(rig.state.overview_info().windows[0].output, rig.panels[1].name());
        client.sync(&mut rig);
        assert_eq!(damage(&mut rig, &mut client), [rig.panels[1].name()].into());

        // Even without damage, the next frame must reach the client.
        rig.state.backend_data.woken.clear();
        let frame = client._surface.frame(&client.queue.handle(), ());
        client._surface.commit();
        client.sync(&mut rig);
        assert_eq!(rig.state.backend_data.woken, [rig.panels[1].name()].into());
        rig.state.pre_repaint(&rig.panels[1], rig.state.clock.now());
        client.sync(&mut rig);
        assert!(!frame.is_alive(), "the parked window missed its frame");
        // A surface without a window has no display to narrow the wake to.
        let unknown = client.client.compositor.as_ref().unwrap().create_surface(&client.queue.handle(), ());
        rig.state.backend_data.woken.clear();
        unknown.commit();
        client.sync(&mut rig);
        assert_eq!(rig.state.backend_data.woken, rig.panels.iter().map(|p| p.name()).collect());

        rig.state.plug_display("DSI-2", false).unwrap();
        assert_eq!(rig.state.overview_info().windows[0].output, rig.panels[0].name());
        assert_eq!(damage(&mut rig, &mut client), [rig.panels[0].name()].into());
    });
}

#[test]
fn each_panel_owns_its_touch_switch_and_pointer_gesture() {
    isolated("input_handler::touch_input_tests::each_panel_owns_its_touch_switch_and_pointer_gesture", || {
        let mut rig = Rig::start();
        let left = test_touch_device(1, "left", "DSI-1");
        let right = test_touch_device(2, "right", "DSI-2");
        let mut watcher = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::Outputs] });
        rig.add(&left);
        assert_eq!(rig.reported_touch(&mut watcher), [Some(true), None]);
        rig.add(&right);
        assert_eq!(rig.reported_touch(&mut watcher), [Some(true), Some(true)]);

        rig.down(&left, Some(0), 0.25, 0.25);
        let first = rig.state.pointer.current_location();
        assert_eq!(first.x, f64::from(WIDTH) / 4.0);
        rig.down(&right, Some(0), 0.25, 0.25);
        rig.motion(&right, Some(0), 0.55, 0.25);
        rig.up(&right, Some(0));
        rig.motion(&left, Some(0), 0.50, 0.25);
        assert_eq!(rig.state.pointer.current_location().x, f64::from(WIDTH) / 2.0);
        assert!(rig.state.pointer.is_grabbed(), "the first panel can still drag");
        rig.up(&left, Some(0));
        assert!(!rig.state.pointer.is_grabbed());

        rig.state.settings.display.config_mut("DSI-2", "DSI-2").touch = Some(false);
        let before = rig.state.pointer.current_location();
        rig.down(&right, None, 0.25, 0.25);
        rig.up(&right, None);
        assert_eq!(rig.state.pointer.current_location(), before);
        rig.down(&left, None, 0.25, 0.25);
        rig.up(&left, None);
        assert_eq!(rig.state.pointer.current_location(), first);

        rig.state.settings.display.config_mut("DSI-2", "DSI-2").touch = Some(true);
        let mut pointer = Window::on_panel(&mut rig, 1, false);
        use wl_pointer::ButtonState::{Pressed, Released};
        rig.down(&right, None, 0.25, 0.25);
        assert_eq!(rig.state.pointer.current_location().x, f64::from(WIDTH) * 1.25);
        rig.motion(&right, None, 0.50, 0.25);
        assert!(rig.state.pointer.is_grabbed());
        assert_eq!(pointer.take_buttons(&mut rig), [Pressed]);
        rig.state.touch_screen_removed(right.touch_id());
        assert_eq!(rig.reported_touch(&mut watcher), [Some(true), None]);
        assert!(!rig.state.pointer.is_grabbed(), "removing the panel releases the held drag");
        assert_eq!(pointer.take_buttons(&mut rig), [Released]);
        rig.add(&right);
        assert_eq!(rig.reported_touch(&mut watcher), [Some(true), Some(true)]);
        rig.up(&right, None);
        rig.down(&right, None, 0.25, 0.25);
        rig.state.touch_screen_removed(right.touch_id());
        assert_eq!(rig.reported_touch(&mut watcher), [Some(true), None]);
        assert!(pointer.take_buttons(&mut rig).is_empty(), "unplugging a resting finger cannot make a tap");
        rig.add(&right);
        assert_eq!(rig.reported_touch(&mut watcher), [Some(true), Some(true)]);
        rig.down(&right, None, 0.25, 0.25);
        rig.up(&right, None);
        assert_eq!(pointer.take_buttons(&mut rig), [Pressed, Released]);
        assert_eq!(rig.state.pointer.current_location().x, f64::from(WIDTH) * 1.25);

        rig.down(&right, Some(0), 0.30, 0.25);
        let on_right = rig.state.pointer.current_location();
        rig.state.space.unmap_output(&rig.panels[1]);
        rig.state.refresh_touch_outputs();
        rig.motion(&right, Some(0), 0.50, 0.25);
        rig.up(&right, Some(0));
        assert_eq!(rig.state.pointer.current_location(), on_right, "a held contact never jumps to the fallback display");
    });
}

#[test]
fn a_disconnected_controller_cancels_only_the_contacts_it_started() {
    use olo_protocol::{SyntheticEvent as S, TouchPhase as Phase};
    use wl_pointer::ButtonState::{Pressed, Released};
    isolated("input_handler::touch_input_tests::a_disconnected_controller_cancels_only_the_contacts_it_started", || {
        let mut rig = Rig::start();
        let panel = test_touch_device(1, "right", "DSI-2");
        rig.add(&panel);
        let mut left = Window::on_panel(&mut rig, 0, false);
        let mut right = Window::on_panel(&mut rig, 1, true);
        let touch = |slot, phase, x| S::Touch { slot, phase, x, y: 240.0, window: None };
        let start = |rig: &mut Rig, events| {
            let (owner, _peer) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::OwnInput, &owner), Some(Reply::Ok));
            assert_eq!(rig.state.handle_ipc(Request::Synthetic { events }, &owner), Some(Reply::Ok));
            owner
        };
        let drag = start(&mut rig, vec![touch(0, Phase::Down, 300.0), touch(0, Phase::Motion, 340.0)]);
        assert_eq!(left.take_buttons(&mut rig), [Pressed]);
        let duplicate = start(&mut rig, vec![touch(0, Phase::Down, 310.0)]);
        rig.state.ipc_closed(&duplicate);
        assert!(left.take_buttons(&mut rig).is_empty());
        rig.state.ipc_closed(&drag);
        assert_eq!(left.take_buttons(&mut rig), [Released]);
        assert!(!rig.state.pointer.is_grabbed());

        let native = start(&mut rig, vec![touch(0, Phase::Down, 960.0)]);
        assert!(matches!(&right.take_touch(&mut rig)[..], [Touch::Down(_)]));
        let pending = start(&mut rig, vec![touch(1, Phase::Down, 300.0)]);
        rig.state.ipc_closed(&pending);
        assert!(left.take_buttons(&mut rig).is_empty());
        assert!(right.take_touch(&mut rig).is_empty());
        rig.state.ipc_closed(&native);
        assert_eq!(right.take_touch(&mut rig), [Touch::Cancel]);
        assert!(rig.state.synthetic_input(touch(1, Phase::Down, 300.0)));
        assert!(rig.state.synthetic_input(touch(1, Phase::Up, 300.0)));
        assert_eq!(left.take_buttons(&mut rig), [Pressed, Released]);

        rig.down(&panel, Some(0), 0.5, 0.5);
        let [Touch::Down(id)] = right.take_touch(&mut rig)[..] else { panic!("the panel did not receive a native down") };
        let second = start(&mut rig, vec![touch(0, Phase::Down, 960.0)]);
        let [Touch::Down(other)] = right.take_touch(&mut rig)[..] else { panic!("no second native contact") };
        assert_ne!(id, other);
        rig.state.ipc_closed(&second);
        assert_eq!(right.take_touch(&mut rig), [Touch::Up(other)]);
        let pending = start(&mut rig, vec![touch(0, Phase::Down, 300.0)]);
        rig.state.ipc_closed(&pending);
        rig.up(&panel, Some(0));
        assert_eq!(right.take_touch(&mut rig), [Touch::Up(id)]);
    });
}

#[test]
fn a_synthetic_touch_lift_does_not_click_where_a_mouse_moved() {
    use olo_protocol::{SyntheticEvent as S, TouchPhase as Phase};
    isolated("input_handler::touch_input_tests::a_synthetic_touch_lift_does_not_click_where_a_mouse_moved", || {
        let mut rig = Rig::start();
        let mut window = Window::on_panel(&mut rig, 0, false);
        let touch = |phase| S::Touch { slot: 0, phase, x: 300.0, y: 240.0, window: None };
        assert!(rig.state.synthetic_input(touch(Phase::Down)));
        assert!(rig.state.synthetic_input(S::Move { x: 400.0, y: 240.0 }));
        assert!(rig.state.synthetic_input(touch(Phase::Up)));
        assert!(window.take_buttons(&mut rig).is_empty());
    });
}

#[test]
fn a_disconnected_controller_leaves_a_plain_senders_button_held() {
    use olo_protocol::SyntheticEvent as S;
    use wl_pointer::ButtonState::{Pressed, Released};
    isolated("input_handler::touch_input_tests::a_disconnected_controller_leaves_a_plain_senders_button_held", || {
        let mut rig = Rig::start();
        let mut window = Window::on_panel(&mut rig, 0, false);
        let press = |pressed| S::Button { button: BTN_LEFT, pressed };
        assert!(rig.state.synthetic_input(S::Move { x: 300.0, y: 240.0 }));
        assert!(rig.state.synthetic_input(press(true)));
        let (owner, _peer) = crate::ipc::Conn::test_pair();
        assert_eq!(rig.state.handle_ipc(Request::OwnInput, &owner), Some(Reply::Ok));
        assert_eq!(rig.state.handle_ipc(Request::Synthetic { events: vec![press(true)] }, &owner), Some(Reply::Ok));
        rig.state.ipc_closed(&owner);
        assert_eq!(window.take_buttons(&mut rig), [Pressed]);
        assert!(rig.state.synthetic_input(press(false)));
        assert_eq!(window.take_buttons(&mut rig), [Released]);
    });
}

#[test]
fn native_touch_survives_the_other_panels_pointer_and_cancels_after_a_frame() {
    isolated("input_handler::touch_input_tests::native_touch_survives_the_other_panels_pointer_and_cancels_after_a_frame", || {
        let mut rig = Rig::start();
        let left = test_touch_device(1, "left", "DSI-1");
        let right = test_touch_device(2, "right", "DSI-2");
        rig.add(&left);
        rig.add(&right);
        let mut window = Window::on_panel(&mut rig, 1, true);
        for slot in [Some(0), None] {
            rig.down(&right, slot, 0.5, 0.5);
            let [Touch::Down(id)] = window.take_touch(&mut rig)[..] else { panic!("the right panel did not report a native down") };
            rig.down(&left, slot, 0.25, 0.25);
            rig.motion(&right, slot, 0.6, 0.5);
            rig.up(&right, slot);
            assert_eq!(window.take_touch(&mut rig), [Touch::Motion(id), Touch::Up(id)]);
            rig.up(&left, slot);

            rig.down(&left, slot, 0.25, 0.25);
            rig.down(&right, slot, 0.5, 0.5);
            assert!(matches!(&window.take_touch(&mut rig)[..], [Touch::Down(_)]), "the right panel receives a native down while the left panel owns the pointer");
            rig.state.touch_screen_removed(right.touch_id());
            assert_eq!(window.take_touch(&mut rig), [Touch::Cancel], "a contact in an already delivered frame is cancelled");
            rig.up(&left, slot);
            rig.add(&right);
        }
    });
}

#[test]
fn native_contacts_on_two_panels_get_distinct_ids_even_without_slots() {
    isolated("input_handler::touch_input_tests::native_contacts_on_two_panels_get_distinct_ids_even_without_slots", || {
        let mut rig = Rig::start();
        let left = test_touch_device(1, "left", "DSI-1");
        let right = test_touch_device(2, "right", "DSI-2");
        rig.add(&left);
        rig.add(&right);
        let mut a = Window::on_panel(&mut rig, 0, true);
        let mut b = Window::on_panel(&mut rig, 1, true);
        for (first, second) in [(None, None), (Some(64), Some(0))] {
            rig.down(&left, first, 0.5, 0.5);
            rig.down(&right, second, 0.5, 0.5);
            let [Touch::Down(one)] = a.take_touch(&mut rig)[..] else { panic!("the left client has one contact") };
            let [Touch::Down(two)] = b.take_touch(&mut rig)[..] else { panic!("the right client has one contact") };
            assert_ne!(one, two);
            let frames = [a.client.touch_frames, b.client.touch_frames];
            rig.up(&left, first);
            rig.up(&right, second);
            assert_eq!(a.take_touch(&mut rig), [Touch::Up(one)]);
            assert_eq!(b.take_touch(&mut rig), [Touch::Up(two)]);
            assert_eq!([a.client.touch_frames, b.client.touch_frames], frames.map(|n| n + 1));
        }
    });
}

#[path = "lid_tests.rs"]
mod lid_tests;

#[path = "remote_desktop_tests.rs"]
mod remote_desktop_tests;

#[path = "security_key_tests.rs"]
mod security_key_tests;

#[path = "roster_tests.rs"]
mod roster_tests;

#[path = "close_group_tests.rs"]
mod close_group_tests;

#[path = "raise_group_tests.rs"]
mod raise_group_tests;

#[path = "icon_tests.rs"]
mod icon_tests;

#[test]
fn a_delayed_unmap_keeps_a_newer_request_for_full_screen() {
    isolated("input_handler::touch_input_tests::a_delayed_unmap_keeps_a_newer_request_for_full_screen", || {
        use smithay::{
            reexports::wayland_server::Resource as _,
            wayland::compositor::{Barrier, CompositorHandler as _, add_blocker},
        };
        let mut outcomes = Vec::new();
        for parked in [false, true] {
            let mut rig = Rig::start();
            let mut app = Window::framed(&mut rig, 0);
            let window = rig.state.space.elements().find(|w| w.app_id() == "olo.test.touch-0").cloned().unwrap();
            let panel = rig.state.display_of(&window).unwrap();
            if parked {
                rig.state.minimize(&window);
            }
            app.follow_sizes(&mut rig);

            // The null commit waits behind the previous picture's fence.
            // The program asks to come back full screen in the meantime.
            let surface = window.wl_surface().unwrap().into_owned();
            let fence = Barrier::new(false);
            add_blocker(&surface, fence.clone());
            app._surface.commit();
            app.unmap(&mut rig);
            app.go_fullscreen(&mut rig);
            fence.signal();
            let display = rig.state.display_handle.clone();
            rig.state.client_compositor_state(&surface.client().unwrap()).blocker_cleared(&mut rig.state, &display);
            app.sync(&mut rig);
            app.sync(&mut rig);
            if parked {
                rig.state.restore(&window);
            }
            let told = app.told(&mut rig).1;
            // The backend refreshes output membership before it draws.
            rig.state.space.refresh();
            assert!(rig.state.space.outputs_for_element(&window).contains(&panel), "the remapped window is absent from its display");
            let shown = crate::shell::shown_fullscreen(&rig.state.space, &panel).as_ref() == Some(&window);

            // An ordinary unmap still gives the display back.
            app.unmap(&mut rig);
            app.sync(&mut rig);
            rig.state.space.refresh();
            assert!(rig.state.space.outputs_for_element(&window).contains(&panel), "the window did not return after the ordinary unmap");
            let cleared = crate::shell::shown_fullscreen(&rig.state.space, &panel).is_none();
            outcomes.push((told, shown, cleared));
        }
        assert_eq!(outcomes, [(true, true, true); 2], "the app and its display should agree before and after an ordinary unmap");
    });
}

/// Screenshot's region picker and the palette are Overlay surfaces that
/// take the keyboard. Under a full-screen window they still took it, but
/// nobody saw them and the clicks went to the window.
#[test]
fn an_overlay_surface_shows_and_takes_clicks_over_a_full_screen_window() {
    isolated("input_handler::touch_input_tests::an_overlay_surface_shows_and_takes_clicks_over_a_full_screen_window", || {
        use crate::focus::{KeyboardFocusTarget, WaylandFocus};
        use olo_protocol::SyntheticEvent::{Button, Move};
        use smithay::{
            backend::renderer::{
                Color32F,
                element::{Element, Id},
                pixman::PixmanRenderer,
            },
            reexports::wayland_server::protocol::wl_surface::WlSurface,
        };
        use zwlr_layer_shell_v1::Layer;
        use zwlr_layer_surface_v1::KeyboardInteractivity as Keyboard;

        let mut rig = Rig::start();
        let panel = rig.panels[0].clone();
        let mut film = Window::on_panel(&mut rig, 0, false);
        let full = rig.state.all_windows().pop().unwrap();
        film.go_fullscreen(&mut rig);
        film.follow_sizes(&mut rig);
        rig.state.space.refresh();
        assert_eq!(crate::shell::shown_fullscreen(&rig.state.space, &panel).as_ref(), Some(&full));

        let middle = (f64::from(WIDTH / 2), f64::from(HEIGHT / 2));
        let mut renderer = PixmanRenderer::new().unwrap();
        // What is drawn in front in the middle of the display, and what
        // the pointer finds there.
        let mut front = |rig: &Rig, surface: &WlSurface| {
            let (drawn, _) = crate::render::output_elements(&panel, &rig.state.space, [], &mut renderer, None, Color32F::BLACK, false);
            let top = drawn.iter().find(|e| e.geometry(1.0.into()).contains((WIDTH / 2, HEIGHT / 2))).map(|e| e.id().clone());
            let under = rig.state.surface_under(middle.into());
            (top == Some(Id::from_wayland_resource(surface)), matches!(under, Some((PointerFocusTarget::WlSurface(s), _)) if s == *surface))
        };
        let layer = |rig: &Rig, namespace: &str| layer_map_for_output(&rig.panels[0]).layers().find(|l| l.namespace() == namespace).unwrap().wl_surface().clone();
        let page = full.wl_surface().unwrap().into_owned();
        assert_eq!(front(&rig, &page), (true, true));

        // Deskbar's layer stays under a film.
        let mut bar = KeyboardLayer::uncommitted_as(&mut rig, "test-bar", Keyboard::None, Layer::Top, ClientState::default());
        bar._surface.commit();
        bar.sync(&mut rig);
        bar.sync(&mut rig);
        assert!(layer_shows(&rig, "test-bar"));
        assert_eq!(front(&rig, &page), (true, true), "the Top layer came over the full-screen window");

        // A recording's controls show on the screen and not in the
        // recording, over a film as over any window.
        let mut controls = KeyboardLayer::open_with_keyboard(&mut rig, olo_protocol::recording::CONTROLS_NAMESPACE, Keyboard::None);
        let stop = layer(&rig, olo_protocol::recording::CONTROLS_NAMESPACE);
        assert_eq!(front(&rig, &stop), (true, true), "(drawn in front, under the pointer)");
        let mut recorder = PixmanRenderer::new().unwrap();
        let (recorded, _, _) = crate::render::capture_elements(&mut recorder, &rig.panels[0], &rig.state.space, Vec::new(), None, Color32F::BLACK, false, None, true);
        let has = |surface: &WlSurface| recorded.iter().any(|e| *e.id() == Id::from_wayland_resource(surface));
        assert!(has(&page) && !has(&stop), "the recording has the film: {}, its controls: {}", has(&page), has(&stop));
        drop(recorded);
        controls.layer.destroy();
        controls._surface.destroy();
        controls.sync(&mut rig);

        let mut picking = KeyboardLayer::open(&mut rig, "test-picker");
        let picker = layer(&rig, "test-picker");
        assert_eq!(front(&rig, &picker), (true, true), "(drawn in front, under the pointer)");
        film.sync(&mut rig);
        film.client.buttons.clear();
        for event in [Move { x: middle.0, y: middle.1 }, Button { button: 0x110, pressed: true }, Button { button: 0x110, pressed: false }] {
            assert!(rig.state.synthetic_input(event));
        }
        picking.sync(&mut rig);
        film.sync(&mut rig);
        assert_eq!((picking.client.buttons.len(), film.client.buttons.len()), (2, 0), "a click on the picker: what the picker and the window under it heard");
        let typing = rig.state.seat.get_keyboard().unwrap().current_focus();
        assert!(
            matches!(&typing, Some(KeyboardFocusTarget::LayerSurface(l)) if l.wl_surface() == &picker),
            "a click on the picker gave the keyboard to {:?}",
            typing.and_then(|t| t.wl_surface().map(|s| s.into_owned()))
        );
    });
}

#[test]
fn a_client_shadow_keeps_the_surfaces_origin_in_the_window_listing() {
    isolated("input_handler::touch_input_tests::a_client_shadow_keeps_the_surfaces_origin_in_the_window_listing", || {
        use wayland_client::protocol::wl_output::Transform;
        let mut rig = Rig::start();
        let mut app = Window::open(&mut rig, 0, false, false);
        let listed = |rig: &mut Rig| {
            let (Reply::Windows { windows }, _) = rig.ask(&Request::ListWindows) else { panic!("no window list") };
            let w = windows.iter().find(|w| w.app_id == "olo.test.touch-0").unwrap();
            (w.content.unwrap(), serde_json::to_value(w).unwrap())
        };
        assert!(listed(&mut rig).1.get("surface_frame").is_none());
        let qh = app.queue.handle();
        let file = tempfile::tempfile().unwrap();
        let size = WIDTH * HEIGHT * 4;
        file.set_len(size as u64).unwrap();
        let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), size, &qh, ());
        // A client-side title bar casts more shadow below the window than above.
        for (scale, transform, width, height) in [(1, Transform::Normal, WIDTH, HEIGHT), (2, Transform::_90, HEIGHT / 2, WIDTH / 2)] {
            let buffer = pool.create_buffer(0, WIDTH, HEIGHT, WIDTH * 4, wl_shm::Format::Xrgb8888, &qh, ());
            app._surface.set_buffer_scale(scale);
            app._surface.set_buffer_transform(transform);
            app._surface.attach(Some(&buffer), 0, 0);
            app._xdg.set_window_geometry(17, 11, width - 34, height - 32);
            app._surface.commit();
            app.sync(&mut rig);
            let (content, reported) = listed(&mut rig);
            assert_eq!((content.width, content.height), (width - 34, height - 32));
            assert_eq!(reported["surface_frame"], serde_json::json!({ "x": content.x - 17, "y": content.y - 11, "width": width, "height": height }));
        }
    });
}

/// A framed window that its app takes from the screen (a null buffer)
/// and shows again keeps its frame.
#[test]
fn a_window_shown_again_after_a_null_buffer_keeps_its_frame() {
    isolated("input_handler::touch_input_tests::a_window_shown_again_after_a_null_buffer_keeps_its_frame", || {
        use zxdg_toplevel_decoration_v1::Mode;
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.space.elements().find(|w| w.app_id() == "olo.test.touch-0").cloned().unwrap();
        assert!(window.has_ssd() && app.decoration_mode(&mut rig) == Some(Mode::ServerSide), "it isn't framed to begin with");
        app.unmap(&mut rig);
        app.sync(&mut rig);
        assert!(window.content_size().w > 0 && !window.meta().no_buffer.get(), "it didn't show again");
        assert_eq!(app.decoration_mode(&mut rig), Some(Mode::ServerSide), "shown again, its app was told to draw its own frame");
        assert!(window.has_ssd(), "shown again, it has no frame");
    });
}

/// The same after its app destroyed its decoration object, whether
/// before it took the window from the screen, while it was off it, or
/// after it answered the configure that shows it again but before it
/// drew. Shown again, it isn't given Olo's frame, since its app now
/// draws its own, and zoomed, its app is asked the whole zoom with no
/// frame taken off.
#[test]
fn a_window_shown_again_without_its_decoration_object_has_no_frame() {
    isolated("input_handler::touch_input_tests::a_window_shown_again_without_its_decoration_object_has_no_frame", || {
        let mut rig = Rig::start();
        let mut wrong = Vec::new();
        for (n, destroyed) in [(0, "before the null buffer"), (1, "after the null buffer"), (2, "after the configure that shows it")] {
            let mut app = Window::framed(&mut rig, n);
            let window = rig.state.space.elements().find(|w| w.app_id() == format!("olo.test.touch-{n}")).cloned().unwrap();
            assert!(window.has_ssd(), "it isn't framed to begin with");
            match n {
                0 => {
                    app.drop_decoration(&mut rig);
                    app.unmap(&mut rig);
                }
                1 => app.unmap_then_drop_decoration(&mut rig),
                _ => app.unmap_then_drop_decoration_at_ack(&mut rig),
            }
            app.sync(&mut rig);
            assert!(window.content_size().w > 0 && !window.meta().no_buffer.get(), "it didn't show again (destroyed {destroyed})");
            if window.has_ssd() {
                wrong.push(format!("destroyed {destroyed}, shown again, Olo framed it"));
            }
            rig.state.toggle_zoom(&window);
            rig.state.glide_finish(&window);
            app.sync(&mut rig);
            app.sync(&mut rig);
            let area = rig.state.window_output(&window).and_then(|o| rig.state.tile_area(&o)).expect("its display's room for a zoom");
            let asked = app.told(&mut rig).0;
            if asked != Some((area.size.w, area.size.h)) {
                wrong.push(format!("destroyed {destroyed}, zoomed, its app was asked {asked:?} for a zoom of {:?}", (area.size.w, area.size.h)));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// A window put away (minimized) whose app makes a decoration object
/// again meanwhile, and asks for Olo's frame, comes back framed, since
/// the configure it answered while away settled it.
#[test]
fn a_window_whose_app_asks_for_a_frame_while_away_comes_back_framed() {
    isolated("input_handler::touch_input_tests::a_window_whose_app_asks_for_a_frame_while_away_comes_back_framed", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        // (Its decoration object destroyed and a configure answered
        // after: no frame, `ack_configure`.)
        app.drop_decoration(&mut rig);
        rig.request_ok(Request::Place { id: window.id(), frame: olo_protocol::Frame { x: 40, y: 40, width: 300, height: 200 } });
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert!(!window.has_ssd(), "framed with no decoration object, after a configure");

        rig.state.minimize_window(&window);
        app.add_decoration(&mut rig);
        assert_eq!(app.decoration_mode(&mut rig), Some(zxdg_toplevel_decoration_v1::Mode::ServerSide), "its new decoration object wasn't told Olo frames it");
        rig.state.restore(&window);
        app.sync(&mut rig);
        assert!(window.has_ssd(), "its app asked for Olo's frame while it was away, and it came back with none");
    });
}

/// Arrange moves only the windows it names. The third window fills the
/// same display independently of the pair, even after the margins change.
#[test]
fn independent_arrangements_keep_their_shared_edges_when_the_area_shrinks() {
    use crate::shell::WindowElement;
    fn open(rig: &mut Rig, reload: bool) -> ([Window; 3], [WindowElement; 3]) {
        let mut apps = [0, 2, 4].map(|n| if reload { Window::mapped(rig, n, false, false, ClientState::default()).0 } else { Window::on_panel(rig, n, false) });
        for (app, width) in apps.iter_mut().zip([360, 200, 1]) {
            app._toplevel.set_min_size(width, 80);
            app._surface.commit();
            app.follow_sizes(rig);
        }
        let windows = [0, 2, 4].map(|n| rig.state.all_windows().into_iter().find(|w| w.app_id() == format!("olo.test.touch-{n}")).unwrap());
        (apps, windows)
    }
    #[track_caller]
    fn check(rig: &mut Rig, apps: &mut [Window; 3], windows: &[WindowElement; 3], panel: usize) {
        for (window, app) in windows.iter().zip(apps) {
            rig.state.glide_finish(window);
            app.follow_sizes(rig);
        }
        let area = rig.state.tile_area(&rig.panels[panel]).unwrap();
        let [left, right, whole] = windows.each_ref().map(|w| rig.state.space.element_geometry(w).unwrap());
        assert_eq!(whole, area);
        assert_eq!(left.loc, area.loc);
        assert!(left.size.w >= 360 && right.size.w >= 200);
        assert_eq!(left.loc.x + left.size.w, right.loc.x, "{left:?} and {right:?}");
        assert_eq!(right.loc.x + right.size.w, area.loc.x + area.size.w);
    }
    crate::test_panels::isolated_with_env(
        "input_handler::touch_input_tests::independent_arrangements_keep_their_shared_edges_when_the_area_shrinks",
        &[("WAYLAND_DISPLAY", "wayland-arrange")],
        || {
            let mut rig = Rig::start();
            rig.state.settings.tiling.gap = 0;
            rig.state.settings.tiling.margin = 0;
            let (mut apps, windows) = open(&mut rig, false);
            let place = |i: usize, x, w| olo_protocol::Placement { id: windows[i].id(), x, y: 0.0, w, h: 1.0 };
            rig.request_ok(Request::Activate { id: windows[0].id() });
            rig.request_ok(Request::Arrange { windows: vec![place(0, 0.0, 0.5), place(1, 0.5, 0.5)] });
            rig.request_ok(Request::Arrange { windows: vec![place(2, 0.0, 1.0)] });
            check(&mut rig, &mut apps, &windows, 0);
            // A panel reserves room on its first commit, then folds away.
            use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity};
            let mut panel = KeyboardLayer::uncommitted(&mut rig, "test-panel", KeyboardInteractivity::None);
            panel.layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left);
            panel.layer.set_size(40, 0);
            for width in [40, 0] {
                panel.layer.set_exclusive_zone(width);
                panel._surface.commit();
                panel.sync(&mut rig);
                panel.sync(&mut rig);
                assert_eq!(rig.state.tile_area(&rig.panels[0]).unwrap().size.w, WIDTH - width);
                check(&mut rig, &mut apps, &windows, 0);
            }
            panel.layer.destroy();
            panel._surface.destroy();
            panel.sync(&mut rig);
            rig.state.settings.tiling.margin = 20;
            rig.state.tiling_space_changed();
            check(&mut rig, &mut apps, &windows, 0);

            // Take the right window out of the pair and put it back with Undo.
            rig.request_ok(Request::Arrange { windows: vec![place(1, 0.0, 1.0)] });
            rig.state.glide_finish(&windows[1]);
            apps[1].follow_sizes(&mut rig);
            assert_eq!(rig.state.space.element_geometry(&windows[1]), rig.state.tile_area(&rig.panels[0]));
            rig.state.undo_window_arrangement();
            check(&mut rig, &mut apps, &windows, 0);
            // Keep the fixture's 1x panel at 1x on reconnect. At the default
            // 2x the whole display is narrower than the left window alone.
            rig.state.settings.display.config_mut(&crate::desktop::display_key(&rig.panels[0]), "DSI-1").scale = Some(1.0);
            rig.state.plug_display("DSI-1", false).unwrap();
            check(&mut rig, &mut apps, &windows, 1);
            rig.state.plug_display("DSI-1", true).unwrap();
            check(&mut rig, &mut apps, &windows, 0);

            rig.state.save_layout();
            for app in &mut apps {
                app.accept_close(&mut rig);
            }
            rig.state.layout = crate::layout::load();
            let (mut apps, windows) = open(&mut rig, true);
            rig.state.settings.tiling.margin = 24;
            rig.state.tiling_space_changed();
            check(&mut rig, &mut apps, &windows, 0);
        },
    );
}

/// A window zoomed along one axis keeps its span as its app destroys
/// its decoration object and makes one again: its app is asked for the
/// span's whole height unframed, and for that height less the frame once
/// framed again. That holds too when the frame comes in full screen and
/// the app commits once more before it answers the leave.
#[test]
fn a_window_zoomed_along_one_axis_keeps_its_span_as_its_frame_goes_and_comes() {
    isolated("input_handler::touch_input_tests::a_window_zoomed_along_one_axis_keeps_its_span_as_its_frame_goes_and_comes", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        app.follow_sizes(&mut rig);
        let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        // (Asked again, it draws the size it was fitted to as it showed,
        // which it drew before it followed sizes.)
        window.0.toplevel().expect("a toplevel").send_configure();
        app.sync(&mut rig);
        app.sync(&mut rig);
        rig.state.toggle_zoom_along(&window, crate::shell::tiling::Axis::Vertical);
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        let span = rig.state.space.element_geometry(&window).expect("the window is on screen");
        assert!(window.has_ssd() && rig.state.held_size(&window) == (false, true), "it isn't framed and zoomed top to bottom to begin with");
        let spans = |rig: &mut Rig| rig.state.space.element_geometry(&window).map(|g| (g.loc.y, g.size.h));

        app.drop_decoration(&mut rig);
        assert!(!window.has_ssd(), "it kept its frame after its app destroyed its decoration object");
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert_eq!(app.told(&mut rig).0.map(|(_, h)| h), Some(span.size.h), "its app wasn't asked for the span's whole height once unframed");
        assert_eq!(spans(&mut rig), Some((span.loc.y, span.size.h)), "it doesn't span its display's height once unframed");

        app.add_decoration(&mut rig);
        assert!(window.has_ssd(), "it isn't framed after its app asked for the frame again");
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert_eq!(app.told(&mut rig).0.map(|(_, h)| h), Some(window.inner_size(span.size).h), "its app wasn't asked for the span's height less the frame once framed again");
        assert_eq!(spans(&mut rig), Some((span.loc.y, span.size.h)), "it doesn't span its display's height once framed again");

        // Unframed again, then framed in full screen; its app asks to
        // leave and commits before it answers the leave.
        app.drop_decoration(&mut rig);
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert_eq!(spans(&mut rig), Some((span.loc.y, span.size.h)), "it doesn't span its display's height unframed again");
        app.go_fullscreen(&mut rig);
        app.sync(&mut rig);
        app.add_decoration(&mut rig);
        assert!(window.has_ssd() && window.meta().fullscreen.get(), "it isn't framed in full screen");
        app.leave_fullscreen_drawing_first(&mut rig);
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert_eq!(app.told(&mut rig).0.map(|(_, h)| h), Some(window.inner_size(span.size).h), "its app wasn't asked for the span's height less the frame after it left full screen framed");
        assert_eq!(spans(&mut rig), Some((span.loc.y, span.size.h)), "it doesn't span its display's height after it left full screen framed");
    });
}

/// A tile whose app destroys its decoration object while it is full
/// screen fills its tile unframed once it leaves full screen, and one
/// whose app makes a decoration object again while full screen fits its
/// tile framed once it leaves.
#[test]
fn a_tile_whose_frame_goes_and_comes_in_full_screen_fits_its_tile_after() {
    isolated("input_handler::touch_input_tests::a_tile_whose_frame_goes_and_comes_in_full_screen_fits_its_tile_after", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        app.follow_sizes(&mut rig);
        let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        rig.state.tile_window(&window, olo_protocol::Tile::Left);
        rig.state.glide_finish(&window);
        app.sync(&mut rig);
        app.sync(&mut rig);
        let tile = rig.state.space.element_geometry(&window).expect("the tile is on screen");
        assert!(window.has_ssd(), "it isn't framed to begin with");

        for (framed, change) in [(false, "destroyed its decoration object"), (true, "made a decoration object again")] {
            app.go_fullscreen(&mut rig);
            app.sync(&mut rig);
            assert!(window.meta().fullscreen.get(), "it didn't go full screen");
            if framed {
                app.add_decoration(&mut rig);
            } else {
                app.drop_decoration(&mut rig);
            }
            assert_eq!(window.has_ssd(), framed, "its frame didn't follow as its app {change} in full screen");
            app.leave_fullscreen(&mut rig);
            rig.state.glide_finish(&window);
            app.sync(&mut rig);
            app.sync(&mut rig);
            let asked = window.inner_size(tile.size);
            assert_eq!(app.told(&mut rig).0, Some((asked.w, asked.h)), "its app wasn't asked for its tile as it is framed now, after it {change} in full screen");
            assert_eq!(rig.state.space.element_geometry(&window), Some(tile), "it doesn't fit its tile after its app {change} in full screen");
        }
    });
}

/// A tile whose app destroys its decoration object while it shows loses
/// its frame as its app next draws (as the protocol says, no frame from
/// the next commit), and its app is asked for its whole tile. That holds
/// too when the app answers a configure sent before the object went,
/// whose ack takes the frame off before the commit, and when it makes a
/// decoration object again and destroys that before the commit. A tile
/// whose app asks for Olo's frame again while it shows is fitted again,
/// its app asked for the tile less the frame.
#[test]
fn a_tile_whose_app_destroys_its_decoration_object_fills_its_tile_unframed() {
    isolated("input_handler::touch_input_tests::a_tile_whose_app_destroys_its_decoration_object_fills_its_tile_unframed", || {
        for (side, order) in [
            (olo_protocol::Tile::Left, "drew"),
            (olo_protocol::Tile::Right, "acked a configure, then drew"),
            (olo_protocol::Tile::Left, "acked a configure, made a decoration object again and destroyed it, then drew"),
        ] {
            let mut rig = Rig::start();
            let mut app = Window::framed(&mut rig, 0);
            app.follow_sizes(&mut rig);
            let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
            rig.state.tile_window(&window, side);
            rig.state.glide_finish(&window);
            app.sync(&mut rig);
            app.sync(&mut rig);
            let tile = rig.state.space.element_geometry(&window).expect("the tile is on screen");
            assert!(window.has_ssd(), "it isn't framed to begin with");

            if order == "drew" {
                app.drop_decoration(&mut rig);
            } else {
                window.0.toplevel().expect("a toplevel").send_configure();
                if order.contains("again") {
                    app.drop_decoration_then_answer_making_another(&mut rig);
                } else {
                    app.drop_decoration_then_answer(&mut rig);
                }
            }
            assert!(!window.has_ssd(), "it kept its frame after its app destroyed its decoration object and {order}");
            rig.state.glide_finish(&window);
            app.sync(&mut rig);
            app.sync(&mut rig);
            assert_eq!(app.told(&mut rig).0, Some((tile.size.w, tile.size.h)), "its app wasn't asked for its whole tile after it {order}");
            assert_eq!(rig.state.space.element_geometry(&window), Some(tile), "it doesn't fill its tile after it {order}");

            if order == "drew" {
                // Its app asks for Olo's frame again while it shows.
                app.add_decoration(&mut rig);
                assert!(window.has_ssd(), "it isn't framed after its app asked for the frame again");
                rig.state.glide_finish(&window);
                app.sync(&mut rig);
                app.sync(&mut rig);
                let inner = window.inner_size(tile.size);
                assert_eq!(app.told(&mut rig).0, Some((inner.w, inner.h)), "its app wasn't asked for its tile less the frame once framed again");
                assert_eq!(rig.state.space.element_geometry(&window), Some(tile), "it doesn't fit its tile once framed again");
            }
        }
    });
}

#[path = "private_tests.rs"]
mod private_tests;
