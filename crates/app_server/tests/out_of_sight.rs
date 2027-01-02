//! A real Wayland client can pause work while its window is out of sight.
//! The server keeps it drawing for the overview and for live shares.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

mod headless;
use headless::{Server, pump_until};

use std::{
    fs::File,
    os::{
        fd::AsFd,
        unix::{fs::FileExt, net::UnixStream},
    },
    time::{Duration, Instant},
};

use olo_protocol::{Event, EventKind, Frame, OutputConfig, Reply, Request, SyntheticEvent, WindowId, recording::CONTROLS_NAMESPACE};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{Primaries, RenderIntent, TransferFunction, WpColorManagerV1},
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_v1::WpImageDescriptionV1,
};
use wayland_protocols::wp::{
    commit_timing::v1::client::{wp_commit_timer_v1::WpCommitTimerV1, wp_commit_timing_manager_v1::WpCommitTimingManagerV1},
    fifo::v1::client::{wp_fifo_manager_v1::WpFifoManagerV1, wp_fifo_v1::WpFifoV1},
    single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_icon::v1::client::{xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, xdg_toplevel_icon_v1::XdgToplevelIconV1};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{ext_foreign_toplevel_handle_v1 as handle, ext_foreign_toplevel_list_v1 as list},
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as WindowSources, ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as DisplaySources,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_cursor_session_v1 as cursor, ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy, ext_image_copy_capture_session_v1 as session,
    },
};

#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
mod protocol {
    use wayland_client::{self, protocol::*};
    use wayland_protocols::ext::image_capture_source::v1::client::*;
    pub mod __interfaces {
        use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
        use wayland_protocols::ext::image_capture_source::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("../capture/protocols/olo-image-capture-source-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../capture/protocols/olo-image-capture-source-v1.xml");
}

use protocol::olo_image_capture_source_manager_v1::OloImageCaptureSourceManagerV1 as WorkspaceSources;

impl Server {
    // The tick that publishes the move has already sent any sight
    // changes. A Wayland round trip can now check even a missing event.
    fn move_to(&self, id: WindowId, index: u32) {
        let mut events = self.ipc().into_events_of(&[EventKind::Windows]).unwrap();
        self.ask(Request::MoveToWorkspace { id, index, output: None });
        assert!(events.any(|event| matches!(event.unwrap(), Event::WindowsChanged { windows } if windows.iter().any(|w| w.id == id && w.workspace == index))));
    }

    fn id(&self, app_id: &str) -> WindowId {
        let Reply::Windows { windows } = self.request(&Request::ListWindows) else { panic!("no windows") };
        windows.into_iter().find(|w| w.app_id == app_id).unwrap_or_else(|| panic!("no window {app_id}")).id
    }

    /// Put window `id` in the middle of the display.
    fn centre_window(&self, id: WindowId) {
        let Reply::Windows { windows } = self.request(&Request::ListWindows) else { panic!("no windows") };
        let frame = windows.into_iter().find(|w| w.id == id).and_then(|w| w.frame).expect("the window's frame");
        self.ask(Request::Place { id, frame: Frame { x: (1280 / self.scale() - frame.width) / 2, y: (800 / self.scale() - frame.height) / 2, ..frame } });
    }

    /// How many pictures app_server has drawn since the last call.
    fn draws(&self) -> u32 {
        let Reply::Timings { timings } = self.request(&Request::Timings { quiet: true }) else { panic!("no timings") };
        timings.phases.iter().find(|p| p.name == "draws").map_or(0, |p| p.count)
    }

    fn scale(&self) -> i32 {
        let Reply::Outputs { outputs } = self.request(&Request::Outputs) else { panic!("no outputs") };
        let scale = outputs.first().expect("a display").scale;
        assert_eq!(scale.fract(), 0.0, "the test draws at a whole scale");
        scale as i32
    }
}

/// Left, top, width and height.
type Rect = (i32, i32, i32, i32);

/// A Wayland connection with one or more toplevels.
#[derive(Default)]
struct Client {
    version: u32,
    output: Option<wl_output::WlOutput>,
    workspaces: Option<WorkspaceSources>,
    windows: Option<WindowSources>,
    displays: Option<DisplaySources>,
    seat: Option<wl_seat::WlSeat>,
    handles: std::collections::HashMap<String, handle::ExtForeignToplevelHandleV1>,
    copier: Option<copy::ExtImageCopyCaptureManagerV1>,
    size: Option<(i32, i32)>,
    ready: bool,
    stopped: bool,
    failed: Option<WEnum<frame::FailureReason>>,
    /// The damage told of the frame asked for last.
    damage: Vec<Rect>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    icons: Option<XdgToplevelIconManagerV1>,
    layers: Option<ZwlrLayerShellV1>,
    layer_configured: bool,
    colors: Option<WpColorManagerV1>,
    pixels: Option<WpSinglePixelBufferManagerV1>,
    viewporter: Option<WpViewporter>,
    timers: Option<WpCommitTimingManagerV1>,
    fifos: Option<WpFifoManagerV1>,
    subsurfaces: Option<wl_subcompositor::WlSubcompositor>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    /// Each window's states as its last configure said them: whether it
    /// is out of sight.
    suspended: Vec<bool>,
    /// The windows that have had a configure.
    configured: Vec<usize>,
    synced: usize,
    drew: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_output" => c.output = Some(registry.bind(name, 1, qh, ())),
                "olo_image_capture_source_manager_v1" => c.workspaces = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_image_capture_source_manager_v1" => c.windows = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_list_v1" => {
                    let _: list::ExtForeignToplevelListV1 = registry.bind(name, 1, qh, ());
                }
                "ext_image_copy_capture_manager_v1" => c.copier = Some(registry.bind(name, 1, qh, ())),
                "xdg_toplevel_icon_manager_v1" => c.icons = Some(registry.bind(name, 1, qh, ())),
                "ext_output_image_capture_source_manager_v1" => c.displays = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => c.layers = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_subcompositor" => c.subsurfaces = Some(registry.bind(name, 1, qh, ())),
                "wp_color_manager_v1" => c.colors = Some(registry.bind(name, 1, qh, ())),
                "wp_single_pixel_buffer_manager_v1" => c.pixels = Some(registry.bind(name, 1, qh, ())),
                "wp_commit_timing_manager_v1" => c.timers = Some(registry.bind(name, 1, qh, ())),
                "wp_fifo_manager_v1" => c.fifos = Some(registry.bind(name, 1, qh, ())),
                "wp_viewporter" => c.viewporter = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => {
                    assert!(version >= 6, "app_server offers xdg_wm_base version {version}, without `suspended`");
                    c.wm = Some(registry.bind(name, c.version, qh, ()));
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(Client: ignore wl_output::WlOutput);
delegate_noop!(Client: ignore WorkspaceSources);
delegate_noop!(Client: ignore WindowSources);
delegate_noop!(Client: ignore DisplaySources);
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore wl_pointer::WlPointer);
delegate_noop!(Client: ignore cursor::ExtImageCopyCaptureCursorSessionV1);
delegate_noop!(Client: ignore Source);
delegate_noop!(Client: ignore copy::ExtImageCopyCaptureManagerV1);

impl Dispatch<list::ExtForeignToplevelListV1, ()> for Client {
    fn event(_: &mut Self, _: &list::ExtForeignToplevelListV1, _: list::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}

    wayland_client::event_created_child!(Client, list::ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (handle::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<handle::ExtForeignToplevelHandleV1, ()> for Client {
    fn event(c: &mut Self, h: &handle::ExtForeignToplevelHandleV1, event: handle::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let handle::Event::Identifier { identifier } = event {
            c.handles.insert(identifier, h.clone());
        }
    }
}

impl Dispatch<session::ExtImageCopyCaptureSessionV1, ()> for Client {
    fn event(c: &mut Self, _: &session::ExtImageCopyCaptureSessionV1, event: session::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            session::Event::BufferSize { width, height } => c.size = Some((width as i32, height as i32)),
            session::Event::Stopped => c.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame::ExtImageCopyCaptureFrameV1, ()> for Client {
    fn event(c: &mut Self, _: &frame::ExtImageCopyCaptureFrameV1, event: frame::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            frame::Event::Ready => c.ready = true,
            frame::Event::Failed { reason } => c.failed = Some(reason),
            frame::Event::Damage { x, y, width, height } => c.damage.push((x, y, width, height)),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, usize> for Client {
    fn event(c: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Configure { states, .. } = event {
            let suspended = states.as_chunks::<4>().0.iter().map(|b| u32::from_ne_bytes(*b)).any(|s| s == xdg_toplevel::State::Suspended as u32);
            assert!(c.version >= 6 || !suspended, "a version 5 window received suspended");
            if c.suspended.len() <= *n {
                c.suspended.resize(*n + 1, false);
            }
            c.suspended[*n] = suspended;
        }
    }
}

// (Each configure answered as it comes: the windows keep the size they
// drew.)
impl Dispatch<xdg_surface::XdgSurface, usize> for Client {
    fn event(c: &mut Self, xdg: &xdg_surface::XdgSurface, event: xdg_surface::Event, n: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            c.configured.push(*n);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Client {
    fn event(c: &mut Self, layer: &ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            layer.ack_configure(serial);
            c.layer_configured = true;
        }
    }
}

struct NextFrame;
impl Dispatch<wl_callback::WlCallback, NextFrame> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &NextFrame, _: &Connection, _: &QueueHandle<Self>) {
        c.drew = true;
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(c: &mut Self, _: &wl_callback::WlCallback, event: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            c.synced += 1;
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(Client: ignore WpViewporter);
delegate_noop!(Client: ignore WpCommitTimingManagerV1);
delegate_noop!(Client: ignore WpCommitTimerV1);
delegate_noop!(Client: ignore WpFifoManagerV1);
delegate_noop!(Client: ignore WpFifoV1);
delegate_noop!(Client: ignore WpViewport);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore ZwlrLayerShellV1);
delegate_noop!(Client: ignore XdgToplevelIconManagerV1);
delegate_noop!(Client: ignore XdgToplevelIconV1);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore WpColorManagerV1);
delegate_noop!(Client: ignore WpColorManagementSurfaceV1);
delegate_noop!(Client: ignore WpImageDescriptionCreatorParamsV1);
delegate_noop!(Client: ignore WpImageDescriptionV1);

struct Window {
    surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
}

struct App {
    deadline: Instant,
    conn: Connection,
    queue: EventQueue<Client>,
    client: Client,
    pool: wl_shm_pool::WlShmPool,
    file: File,
    scale: i32,
    windows: Vec<Window>,
}

/// Each window's size, in points.
const SIZE: (i32, i32) = (320, 240);

/// A red (blue, green, red) for the tests of colours.
const RED: [u8; 3] = [60, 60, 200];

fn centre(file: &File, (w, h): (i32, i32)) -> [u8; 3] {
    let mut bgr = [0; 3];
    file.read_exact_at(&mut bgr, ((h / 2 * w + w / 2) * 4) as u64).unwrap();
    bgr
}

const POOL: usize = (SIZE.0 * SIZE.1 * 4 * 4) as usize;

impl App {
    fn connect(server: &Server, version: u32) -> Self {
        let conn = Connection::from_socket(UnixStream::connect(&server.wayland).expect("connect")).expect("wayland connection");
        let mut queue = conn.new_event_queue::<Client>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut client = Client { version, ..Client::default() };
        let _registered = conn.display().sync(&qh, ());
        pump_until(server.deadline, &mut queue, &mut client, "the Wayland registry round trip", |c| c.synced == 1);
        assert!(client.compositor.is_some() && client.shm.is_some() && client.wm.is_some(), "the server's required Wayland globals");
        let file = tempfile::tempfile_in(server.dir.path()).expect("a file for the windows' buffers");
        file.write_all_at(&vec![255; POOL], POOL as u64).unwrap();
        let pool = client.shm.as_ref().unwrap().create_pool(file.as_fd(), (POOL * 2) as i32, &qh, ());
        App { deadline: server.deadline, conn, queue, client, pool, file, scale: server.scale(), windows: Vec::new() }
    }

    fn toplevel(&mut self, app_id: &str) -> Window {
        let qh = self.queue.handle();
        let n = self.windows.len();
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = self.client.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, n);
        let toplevel = xdg.get_toplevel(&qh, n);
        toplevel.set_app_id(app_id.into());
        surface.set_buffer_scale(self.scale);
        Window { surface, _xdg: xdg, toplevel }
    }

    fn open(&mut self, app_id: &str) -> usize {
        let n = self.windows.len();
        let window = self.toplevel(app_id);
        let qh = self.queue.handle();
        let surface = &window.surface;
        surface.commit();
        self.pump_until("the first configure", |c| c.configured.contains(&n));
        let (w, h) = (SIZE.0 * self.scale, SIZE.1 * self.scale);
        let buffer = self.pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        buffer.destroy();
        self.windows.push(window);
        self.sync();
        n
    }

    /// Show a recording's controls, grey, in the middle of the display.
    fn recording_controls(&mut self, server: &Server) -> (wl_surface::WlSurface, ZwlrLayerSurfaceV1) {
        let qh = self.queue.handle();
        let (w, h) = (SIZE.0 / 2, SIZE.1 / 2);
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let layer = self.client.layers.as_ref().unwrap().get_layer_surface(&surface, None, Layer::Overlay, CONTROLS_NAMESPACE.into(), &qh, ());
        layer.set_size(w as u32, h as u32);
        surface.set_buffer_scale(self.scale);
        surface.commit();
        self.client.layer_configured = false;
        self.pump_until("the controls' configure", |c| c.layer_configured);
        let (w, h) = (w * self.scale, h * self.scale);
        let (buffer, file) = self.buffer(server, w, h);
        file.write_all_at(&vec![0x80; (w * h * 4) as usize], 0).unwrap();
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        buffer.destroy();
        self.sync();
        (surface, layer)
    }

    fn share(&mut self, source: Source) -> session::ExtImageCopyCaptureSessionV1 {
        let session = self.client.copier.as_ref().unwrap().create_session(&source, copy::Options::empty(), &self.queue.handle(), ());
        source.destroy();
        self.pump_until("the share's buffer size", |c| c.size.is_some());
        session
    }

    /// A window's worth of `RED`.
    fn red(&self, server: &Server) -> wl_buffer::WlBuffer {
        let (w, h) = (SIZE.0 * self.scale, SIZE.1 * self.scale);
        let (buffer, file) = self.buffer(server, w, h);
        file.write_all_at(&[RED[0], RED[1], RED[2], 255].repeat((w * h) as usize), 0).unwrap();
        buffer
    }

    /// Draw a whole window from `buffer`.
    fn show(&self, surface: &wl_surface::WlSurface, buffer: &wl_buffer::WlBuffer) {
        surface.attach(Some(buffer), 0, 0);
        surface.damage_buffer(0, 0, SIZE.0 * self.scale, SIZE.1 * self.scale);
        surface.commit();
    }

    fn describe(&self, transfer: TransferFunction, primaries: Primaries) -> WpImageDescriptionV1 {
        let qh = self.queue.handle();
        let creator = self.client.colors.as_ref().unwrap().create_parametric_creator(&qh, ());
        creator.set_tf_named(transfer);
        creator.set_primaries_named(primaries);
        creator.create(&qh, ())
    }

    fn share_display(&mut self) -> session::ExtImageCopyCaptureSessionV1 {
        let source = self.client.displays.as_ref().unwrap().create_source(self.client.output.as_ref().unwrap(), &self.queue.handle(), ());
        self.client.size = None;
        self.share(source)
    }

    fn share_window(&mut self, server: &Server, app_id: &str) -> session::ExtImageCopyCaptureSessionV1 {
        let name = format!("olo-{}", server.id(app_id));
        self.pump_until("the window's share handle", |c| c.handles.contains_key(&name));
        let source = self.client.windows.as_ref().unwrap().create_source(&self.client.handles[&name], &self.queue.handle(), ());
        self.client.size = None;
        self.share(source)
    }

    /// Ask for `frame` in `buffer`, all of it stale.
    fn capture(&mut self, frame: &frame::ExtImageCopyCaptureFrameV1, buffer: &wl_buffer::WlBuffer) {
        frame.attach_buffer(buffer);
        frame.damage_buffer(0, 0, i32::MAX, i32::MAX);
        (self.client.ready, self.client.failed) = (false, None);
        self.client.damage.clear();
        frame.capture();
    }

    /// The damage told of the frame asked for last, or why it failed.
    fn captured(&mut self) -> Result<Vec<Rect>, WEnum<frame::FailureReason>> {
        self.pump_until("the shared frame", |c| c.ready || c.failed.is_some());
        self.client.failed.map_or(Ok(std::mem::take(&mut self.client.damage)), Err)
    }

    fn pointer(&self) -> wl_pointer::WlPointer {
        self.client.seat.as_ref().unwrap().get_pointer(&self.queue.handle(), ())
    }

    /// A session of the pointer's picture on the display.
    fn cursor_session(&self, pointer: &wl_pointer::WlPointer) -> cursor::ExtImageCopyCaptureCursorSessionV1 {
        let (c, qh) = (&self.client, self.queue.handle());
        let source = c.displays.as_ref().unwrap().create_source(c.output.as_ref().unwrap(), &qh, ());
        let session = c.copier.as_ref().unwrap().create_pointer_cursor_session(&source, pointer, &qh, ());
        source.destroy();
        session
    }

    fn capture_into(&mut self, share: &session::ExtImageCopyCaptureSessionV1, buffer: &wl_buffer::WlBuffer, damage: Option<(i32, i32, i32, i32)>) {
        let frame = share.create_frame(&self.queue.handle(), ());
        frame.attach_buffer(buffer);
        if let Some((x, y, w, h)) = damage {
            frame.damage_buffer(x, y, w, h);
        }
        (self.client.ready, self.client.failed) = (false, None);
        frame.capture();
        self.captured().unwrap();
        frame.destroy();
    }

    /// A buffer for a frame of a share, and its pixels' file.
    fn buffer(&self, server: &Server, w: i32, h: i32) -> (wl_buffer::WlBuffer, File) {
        self.buffer_in(pixels(server, w * h * 4, false), w, h)
    }

    fn buffer_in(&self, file: File, w: i32, h: i32) -> (wl_buffer::WlBuffer, File) {
        let qh = self.queue.handle();
        let pool = self.client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        pool.destroy();
        (buffer, file)
    }

    /// Turn window `n` white, or black again.
    fn paint(&self, n: usize, white: bool) {
        let (w, h) = (SIZE.0 * self.scale, SIZE.1 * self.scale);
        let next = self.pool.create_buffer(if white { POOL as i32 } else { 0 }, w, h, w * 4, wl_shm::Format::Xrgb8888, &self.queue.handle(), ());
        let surface = &self.windows[n].surface;
        surface.attach(Some(&next), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
        next.destroy();
    }

    fn centre_pixel(&mut self, server: &Server, share: &session::ExtImageCopyCaptureSessionV1) -> [u8; 3] {
        let (w, h) = self.client.size.unwrap();
        let (buffer, file) = self.buffer(server, w, h);
        self.capture_into(share, &buffer, Some((0, 0, w, h)));
        buffer.destroy();
        centre(&file, (w, h))
    }

    fn pump_until(&mut self, what: &str, done: impl Fn(&Client) -> bool) {
        pump_until(self.deadline, &mut self.queue, &mut self.client, what, done);
    }

    /// A round trip: every event app_server has sent is in.
    fn sync(&mut self) {
        let before = self.client.synced;
        let _cb = self.conn.display().sync(&self.queue.handle(), ());
        self.pump_until("a round trip", |c| c.synced > before);
    }

    /// Whether window `n` was last told it is out of sight.
    fn away(&self, n: usize) -> bool {
        self.client.suspended.get(n).copied().unwrap_or(false)
    }

    /// Waits for window `n` to be told it is out of sight (`away`) or
    /// back.
    fn told(&mut self, n: usize, away: bool, what: &str) {
        self.pump_until(what, |c| c.suspended.get(n).copied().unwrap_or(false) == away);
    }
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_window_out_of_sight_is_told_so_and_told_again_when_it_is_back() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let a = app.open("olo.test.out-of-sight.a");
    let b = app.open("olo.test.out-of-sight.b");
    let id_a = server.id("olo.test.out-of-sight.a");
    assert!(!app.away(a) && !app.away(b), "both are in sight as they open");

    // Minimized, and brought back.
    server.ask(Request::Minimize { id: id_a });
    app.told(a, true, "A to be told it is out of sight once minimized");
    app.sync();
    assert!(!app.away(b), "B, still in sight, was told it is away");
    server.ask(Request::Activate { id: id_a });
    app.told(a, false, "A to be told it is back once brought back");

    // Moved to a workspace the display doesn't show, and shown there.
    server.ask(Request::MoveToWorkspace { id: id_a, index: 1, output: None });
    app.told(a, true, "A to be told it is out of sight on workspace 2");
    server.ask(Request::SwitchWorkspace { index: 1, output: None });
    app.told(a, false, "A to be told it is back once workspace 2 shows");
    app.told(b, true, "B to be told it is out of sight once workspace 1 no longer shows");

    // The display back on the first workspace.
    server.ask(Request::SwitchWorkspace { index: 0, output: None });
    app.told(b, false, "B to be told it is back once workspace 1 shows again");
    app.told(a, true, "A to be told it is out of sight again");

    // The overview shows every workspace's windows, drawing: A is in
    // sight while it is open, and out of it once it has gone.
    let Reply::Overview { overview } = server.request(&Request::Overview { show: Some(true), app: None }) else { panic!("no overview") };
    assert!(overview.shown, "the overview opened");
    app.told(a, false, "A to be told it is in sight in the overview");
    let Reply::Overview { .. } = server.request(&Request::Overview { show: Some(false), app: None }) else { panic!("no overview") };
    app.told(a, true, "A to be told it is out of sight once the overview has gone");
    app.sync();
    assert!(!app.away(b), "B, in sight throughout, was told it is away");
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_running_share_follows_moves_between_hidden_workspaces() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut old = App::connect(&server, 5);
    let a = app.open("olo.test.amber");
    let id = server.id("olo.test.amber");
    let b = app.open("olo.test.blue");
    let other = server.id("olo.test.blue");
    old.open("olo.test.old");
    server.move_to(server.id("olo.test.old"), 1);
    server.move_to(other, 1);
    server.move_to(id, 2);
    app.sync();
    old.sync();
    assert!(app.away(a) && app.away(b));
    let before = old.client.configured.len();

    // Neither move parks or brings back a window. Keep workspace 1 on
    // screen and workspace 2 in the same share throughout.
    let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 1, &app.queue.handle(), ());
    let share = app.share(source);
    app.told(b, false, "the workspace share to start");
    assert!(app.away(a));
    server.move_to(id, 1);
    app.sync();
    let entered = !app.away(a);
    server.move_to(other, 2);
    app.sync();
    assert_eq!((entered, app.away(b)), (true, true), "Amber should start drawing and Blue should stop");
    share.destroy();
    app.told(a, true, "the share to end");
    old.sync();
    assert_eq!(old.client.configured.len(), before, "a share sent a version 5 window an extra configure");
}

/// A share of the workspace showing keeps to that workspace while the
/// display slides under a swipe's fingers to the next one: the next
/// workspace's (black) window, held all the way in, is on the screen but
/// never in the share. A share drawn from the screen's picture as it
/// slid would fail here.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_workspace_share_keeps_to_its_workspace_while_the_display_slides() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    app.open("olo.test.next");
    let id = server.id("olo.test.next");
    server.centre_window(id);
    server.move_to(id, 1);
    let here = app.open("olo.test.here");
    server.centre_window(server.id("olo.test.here"));
    app.show(&app.windows[here].surface, &app.red(&server));
    app.sync();

    let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 0, &app.queue.handle(), ());
    let share = app.share(source);
    assert_eq!(app.centre_pixel(&server, &share), RED);

    let size = app.client.size.unwrap();
    let (buffer, file) = app.buffer(&server, size.0, size.1);
    let waiting = share.create_frame(&app.queue.handle(), ());
    app.capture(&waiting, &buffer);
    app.sync();

    // The display slides to the black window. Nothing on the shared
    // workspace has changed, so the frame must still be waiting.
    server.ask(Request::Synthetic { events: vec![SyntheticEvent::SwipeBegin { fingers: 4 }, SyntheticEvent::SwipeMove { dx: -400.0, dy: 0.0, ms: None }] });
    let shot = server.display_picture("HEADLESS-1");
    let (w, h) = (u32::from_le_bytes(shot[0..4].try_into().unwrap()), u32::from_le_bytes(shot[4..8].try_into().unwrap()));
    let at = 8 + ((h / 2 * w + w / 2) * 4) as usize;
    assert_eq!(shot[at..at + 3], [0; 3], "the screen doesn't show the next workspace's window slid in");
    app.sync();
    assert!(!app.client.ready, "the swipe changed the shared workspace");

    // While the swipe is held, only the share should see this repaint.
    app.paint(here, true);
    app.captured().unwrap();
    assert_eq!(centre(&file, size), [255; 3]);
    waiting.destroy();
    buffer.destroy();
    share.destroy();
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn sharing_a_minimized_window_keeps_its_picture_live() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let a = app.open("olo.test.amber");
    let id = server.id("olo.test.amber");
    server.ask(Request::Minimize { id });
    app.told(a, true, "the window to minimize");
    let name = format!("olo-{id}");
    app.pump_until("the window's share handle", |c| c.handles.contains_key(&name));
    let qh = app.queue.handle();
    let source = app.client.windows.as_ref().unwrap().create_source(&app.client.handles[&name], &qh, ());
    let share = app.share(source);
    app.told(a, false, "the window share to start");
    assert_eq!(app.centre_pixel(&server, &share), [0; 3]);

    // The second half of the pool holds a white frame.
    let (w, h) = (SIZE.0 * app.scale, SIZE.1 * app.scale);
    let buffer = app.pool.create_buffer(POOL as i32, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
    let surface = &app.windows[a].surface;
    let _frame = surface.frame(&qh, NextFrame);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, w, h);
    surface.commit();
    buffer.destroy();
    app.sync();
    assert_eq!(app.centre_pixel(&server, &share), [255; 3]);
    app.pump_until("a frame callback for the shared window", |c| c.drew);
    share.destroy();
    app.told(a, true, "the direct share to end");
}

/// A file for a buffer's pixels. The software renderer reads frames
/// straight into a sealed one. app_server copies them into an ordinary one.
fn pixels(server: &Server, len: i32, sealed: bool) -> File {
    use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
    let file = if sealed { File::from(memfd_create(c"capture", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap()) } else { tempfile::tempfile_in(server.dir.path()).unwrap() };
    file.set_len(len as u64).unwrap();
    if sealed {
        fcntl_add_seals(&file, SealFlags::SHRINK).unwrap();
    }
    file
}

/// The share can read the display's finished picture. A later commit
/// must reach it even if the screen has yet to draw that commit.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_screen_share_follows_the_latest_commit() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let window = app.open("olo.test.output");
    let source = app.client.displays.as_ref().unwrap().create_source(app.client.output.as_ref().unwrap(), &app.queue.handle(), ());
    let share = app.share(source);
    let (w, h) = app.client.size.unwrap();
    let (buffer, file) = app.buffer(&server, w, h);
    let picture = server.display_picture("HEADLESS-1");
    app.capture_into(&share, &buffer, None);
    let mut pixels = vec![0; (w * h * 4) as usize];
    file.read_exact_at(&mut pixels, 0).unwrap();
    for (got, shown) in pixels.as_chunks::<4>().0.iter().zip(picture[8..].as_chunks::<4>().0) {
        assert_eq!([got[2], got[1], got[0]], shown[..3]);
    }
    app.paint(window, true);
    app.capture_into(&share, &buffer, None);
    let mut changed = vec![0; pixels.len()];
    file.read_exact_at(&mut changed, 0).unwrap();
    let white = pixels.as_chunks::<4>().0.iter().zip(changed.as_chunks::<4>().0).filter(|(old, new)| old[..3] == [0; 3] && new[..3] == [255; 3]).count();
    assert!(white >= (SIZE.0 * SIZE.1 / 2) as usize);
    share.destroy();
    buffer.destroy();
}

// Let the first frames, including those that put the display to sleep,
// finish. Quiet timings do not wake it.
fn wait_for_rest(server: &Server) {
    let _ = server.display_picture("HEADLESS-1");
    let quiet = Request::Timings { quiet: true };
    server.request(&quiet);
    loop {
        std::thread::sleep(Duration::from_millis(150));
        let Reply::Timings { timings } = server.request(&quiet) else { panic!("no timings") };
        if timings.outputs.iter().all(|o| o.frames == 0) {
            return;
        }
        assert!(Instant::now() < server.deadline, "the private display did not rest");
    }
}

#[test]
#[ignore = "live: a resting software display"]
fn a_resting_software_display_leaves_unchanged_windows_alone() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.still");
    wait_for_rest(&server);

    // Cross the one-second callback interval without a client request.
    std::thread::sleep(Duration::from_millis(1200));
    let Reply::Timings { timings } = server.request(&Request::Timings { quiet: true }) else { panic!("no timings") };
    assert!(!timings.phases.iter().any(|p| p.name == "gather: windows" && p.count != 0), "inspected unchanged windows");

    let surface = &app.windows[n].surface;
    let _frame = surface.frame(&app.queue.handle(), NextFrame);
    surface.commit();
    pump_until(Instant::now() + Duration::from_secs(4), &mut app.queue, &mut app.client, "a callback after rest", |c| c.drew);
}

#[test]
#[ignore = "live: Wayland commit timing and FIFO on a resting software display"]
fn a_timed_commit_and_fifo_reach_a_covered_window_at_rest() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.behind");
    let qh = app.queue.handle();
    let surface = app.windows[n].surface.clone();
    let timer = app.client.timers.as_ref().unwrap().get_timer(&surface, &qh, ());
    let fifo = app.client.fifos.as_ref().unwrap().get_fifo(&surface, &qh, ());

    // Cover the window with an opaque XRGB layer.
    let cover = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
    let layer = app.client.layers.as_ref().unwrap().get_layer_surface(&cover, None, Layer::Overlay, "olo.test.cover".into(), &qh, ());
    layer.set_size(1280, 800);
    cover.commit();
    app.pump_until("the cover to configure", |c| c.layer_configured);
    let (buffer, _pixels) = app.buffer(&server, 1280, 800);
    cover.attach(Some(&buffer), 0, 0);
    cover.commit();
    app.sync();
    wait_for_rest(&server);

    // A timestamp in the past still needs the compositor to release
    // the commit. The next commit waits for its FIFO barrier. Neither
    // can rely on another client or on the ten-second safety redraw.
    timer.set_timestamp(0, 0, 1);
    fifo.set_barrier();
    surface.commit();
    fifo.wait_barrier();
    let _frame = surface.frame(&qh, NextFrame);
    surface.commit();
    pump_until(Instant::now() + Duration::from_secs(5), &mut app.queue, &mut app.client, "the covered window's frame", |c| c.drew);
}

#[test]
#[ignore = "live: drawing and sharing a single pixel on a private display"]
fn a_software_display_at_rest_draws_only_the_real_pixel_change() {
    check_still_display(Server::start(), false);
}

#[test]
#[ignore = "live: a waiting share of an ordinary private display"]
fn a_screen_share_waits_for_a_visible_change_on_a_still_desktop() {
    // Exercise the GPU's periodic pixel on the private software renderer.
    let parent = std::process::id().to_string();
    let server = Server::start_with(&[("OLO_TEST_DESKTOP_ID", "warm-pixel"), ("OLO_HEADLESS_TEST_WARMUP", &parent)]);
    check_still_display(server, true);
}

/// A change to the transparent pixel should never reach the viewer.
/// A real pixel painted at the same position must always reach it.
fn check_still_display(server: Server, warm: bool) {
    use zwlr_layer_surface_v1::Anchor;
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { scale: Some(1.), ..Default::default() } });
    let mut app = App::connect(&server, 6);
    let qh = app.queue.handle();
    let surface = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
    let layer = app.client.layers.as_ref().unwrap().get_layer_surface(&surface, None, Layer::Overlay, "olo.test.pixel".into(), &qh, ());
    layer.set_size(1, 1);
    layer.set_anchor(Anchor::Left | Anchor::Top);
    surface.commit();
    app.pump_until("the top left pixel's configure", |c| c.layer_configured);
    let paint = |app: &App, value| {
        let (pixel, file) = app.buffer(&server, 1, 1);
        file.write_all_at(&[value, value, value, 255], 0).unwrap();
        surface.attach(Some(&pixel), 0, 0);
        surface.damage_buffer(0, 0, 1, 1);
        surface.commit();
        pixel.destroy();
    };
    paint(&app, 0);
    app.sync();
    let share = app.share_display();
    let (w, h) = app.client.size.unwrap();
    let (buffer, file) = app.buffer(&server, w, h);
    let corner = || {
        let mut pixel = [0; 3];
        file.read_exact_at(&mut pixel, 0).unwrap();
        pixel
    };
    let original = server.display_picture("HEADLESS-1");
    app.capture_into(&share, &buffer, None);
    assert_eq!(corner(), [0; 3]);

    let waiting = share.create_frame(&app.queue.handle(), ());
    app.capture(&waiting, &buffer);
    app.sync();
    // Cross a full one-second warm-up interval. Reading the actual display
    // also gives a late compositor a chance to process the due frame.
    server.draws();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(server.display_picture("HEADLESS-1") == original, "the desktop changed");
    assert_eq!(server.draws() > 0, warm, "the compositor drew an unexpected number of pictures while idle");
    app.sync();
    assert!(!app.client.ready, "the still share reported damage at {:?}", app.client.damage);

    paint(&app, 255);
    assert_eq!(app.captured().unwrap(), [(0, 0, 1, 1)]);
    assert_eq!(corner(), [255; 3]);
    waiting.destroy();
    share.destroy();
    buffer.destroy();
}

/// A recording's controls show on the screen and never in a share of it.
/// Here they come and go over a window while one share keeps filling the
/// same buffer. Without them the share reads what the display has drawn
/// and draws nothing. With them it draws a picture of its own, over one
/// from before the frames it read from the display.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_screen_share_leaves_out_a_recordings_controls_as_they_come_and_go() {
    // (On an agent's screen nothing changes by itself. The others change
    // a pixel every second, to keep the GPU's memory.)
    let server = Server::start_with(&[("OLO_SCREEN", "test")]);
    let mut app = App::connect(&server, 6);
    let window = app.open("olo.test.output");
    server.centre_window(server.id("olo.test.output"));
    let share = app.share_display();
    let (w, h) = app.client.size.unwrap();
    let (buffer, file) = app.buffer(&server, w, h);
    let paint = |app: &mut App, white| {
        app.paint(window, white);
        app.sync();
        server.display_picture("HEADLESS-1")
    };
    let [black, white] = [false, true].map(|white| paint(&mut app, white));
    let mut pixels = vec![0; (w * h * 4) as usize];
    for (turn, (is_white, controls)) in [(false, false), (true, true), (false, false), (true, false), (false, true), (true, false)].into_iter().enumerate() {
        let shown = controls.then(|| app.recording_controls(&server));
        let display = paint(&mut app, is_white);
        let wanted = if is_white { &white } else { &black };
        assert_eq!(display != *wanted, controls, "turn {turn}: the controls on the display");
        server.draws();
        app.capture_into(&share, &buffer, None);
        let drawn = server.draws();
        file.read_exact_at(&mut pixels, 0).unwrap();
        let same = pixels.as_chunks::<4>().0.iter().zip(wanted[8..].as_chunks::<4>().0).all(|(got, want)| [got[2], got[1], got[0]] == want[..3]);
        assert!(same, "turn {turn}: the share shows something else");
        assert_eq!(drawn, u32::from(controls), "turn {turn}: what the share drew");
        if let Some((surface, layer)) = shown {
            layer.destroy();
            surface.destroy();
        }
    }
}

#[test]
#[ignore = "live: compare the same Wayland color in a solid buffer and a texture"]
fn a_single_pixel_buffer_uses_the_windows_pq_colors() {
    let server = Server::start_with(&[("OLO_SCREEN", "test")]);
    let mut app = App::connect(&server, 6);
    let window = app.open("olo.test.output");
    server.centre_window(server.id("olo.test.output"));
    let qh = app.queue.handle();
    let surface = app.windows[window].surface.clone();
    surface.set_buffer_scale(1);
    let viewport = app.client.viewporter.as_ref().unwrap().get_viewport(&surface, &qh, ());
    viewport.set_destination(SIZE.0, SIZE.1);
    let red = app.red(&server);
    let [b, g, r] = RED.map(|channel| u32::from(channel) * 0x01010101);
    let pixel = app.client.pixels.as_ref().unwrap().create_u32_rgba_buffer(r, g, b, u32::MAX, &qh, ());
    let color = app.client.colors.as_ref().unwrap().get_surface(&surface, &qh, ());
    let pq = app.describe(TransferFunction::St2084Pq, Primaries::Bt2020);
    let mut viewer = App::connect(&server, 6);
    for tagged in [false, true] {
        if tagged {
            color.set_image_description(&pq, RenderIntent::Perceptual);
        }
        let [texture, solid] = [&red, &pixel].map(|buffer| {
            app.show(&surface, buffer);
            app.sync();
            server.display_picture("HEADLESS-1");
            let share = viewer.share_display();
            let shown = viewer.centre_pixel(&server, &share);
            share.destroy();
            shown
        });
        assert_eq!(texture != RED, tagged, "the reference texture should change only with PQ");
        assert_eq!(solid, texture, "the same red with PQ set to {tagged}");
    }
}

/// What a program says of its colours counts from its next commit, also
/// one with no new buffer. For a synchronized subsurface that is its
/// parent's. The display must draw the surface again, a share that waits
/// for a change must get it, and a new share must not show the old colours.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn new_colours_for_the_same_buffer_reach_the_display_and_its_shares() {
    let server = Server::start_with(&[("OLO_SCREEN", "test")]);
    let mut app = App::connect(&server, 6);
    let window = app.open("olo.test.output");
    server.centre_window(server.id("olo.test.output"));
    let qh = app.queue.handle();
    let toplevel = app.windows[window].surface.clone();
    let child = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
    child.set_buffer_scale(app.scale);
    let red = app.red(&server);
    app.show(&toplevel, &red);
    let colors = app.client.colors.clone().unwrap();
    let [hdr, wide] = [TransferFunction::St2084Pq, TransferFunction::Gamma22].map(|transfer| app.describe(transfer, Primaries::Bt2020));

    let share = app.share_display();
    let (sw, sh) = app.client.size.unwrap();
    let (buffer, pixels) = app.buffer(&server, sw, sh);
    let mut viewer = App::connect(&server, 6);
    for surface in [&toplevel, &child] {
        let _subsurface = (surface == &child).then(|| {
            let sub = app.client.subsurfaces.as_ref().unwrap().get_subsurface(&child, &toplevel, &qh, ());
            app.show(&child, &red);
            toplevel.commit();
            sub
        });
        app.sync();
        server.display_picture("HEADLESS-1");
        app.capture_into(&share, &buffer, None);
        let mut before = centre(&pixels, (sw, sh));
        assert_eq!(before, RED);
        let color = colors.get_surface(surface, &qh, ());
        for (says, description) in [("HDR", Some(&hdr)), ("a wide gamut", Some(&wide)), ("nothing", None)] {
            let what = format!("the {} says {says}", if surface == &child { "subsurface" } else { "window" });
            let waiting = share.create_frame(&qh, ());
            waiting.attach_buffer(&buffer);
            (app.client.ready, app.client.failed) = (false, None);
            waiting.capture();
            app.sync();
            assert!(!app.client.ready, "{what}: nothing has changed yet");

            match description {
                Some(description) => color.set_image_description(description, RenderIntent::Perceptual),
                None => color.unset_image_description(),
            }
            surface.commit();
            if surface == &child {
                toplevel.commit();
            }
            app.sync();
            // (A new share of the window alone always draws it.)
            let alone = viewer.share_window(&server, "olo.test.output");
            let now = viewer.centre_pixel(&server, &alone);
            alone.destroy();
            assert_ne!(now, before, "{what}: its colours");

            app.captured().unwrap();
            waiting.destroy();
            assert_eq!(centre(&pixels, (sw, sh)), now, "{what}: the share that waited");

            server.display_picture("HEADLESS-1");
            let new = viewer.share_display();
            server.draws();
            let shown = viewer.centre_pixel(&server, &new);
            let drawn = server.draws();
            new.destroy();
            assert_eq!((shown, drawn), (now, 0), "{what}: a new share, read from the display");
            before = now;
        }
        color.destroy();
    }
}

/// What a program does with a synchronized subsurface's colours.
#[derive(Clone, Copy)]
enum Does {
    SaysHdr,
    Unsets,
    Destroys,
    CommitsChild,
    CommitsParent,
}
use Does::*;

/// `RED`'s numbers taken as HDR (PQ in BT.2020), on an sRGB display: more
/// red than it has, and less than none of the others.
const HDR_RED: [u8; 3] = [0, 0, 255];

/// After each step the display, a fresh drawing of the window and a share
/// that waits for a change must show its colour. If that is the colour
/// from before, the share must still wait.
fn check_subsurface_colours(steps: &[(&[Does], [u8; 3])]) {
    let server = Server::start_with(&[("OLO_SCREEN", "test")]);
    let mut app = App::connect(&server, 6);
    let window = app.open("olo.test.output");
    server.centre_window(server.id("olo.test.output"));
    let qh = app.queue.handle();
    let parent = app.windows[window].surface.clone();
    let child = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
    child.set_buffer_scale(app.scale);
    let _subsurface = app.client.subsurfaces.as_ref().unwrap().get_subsurface(&child, &parent, &qh, ());
    app.show(&child, &app.red(&server));
    parent.commit();
    app.sync();
    server.display_picture("HEADLESS-1");
    let hdr = app.describe(TransferFunction::St2084Pq, Primaries::Bt2020);
    let color = app.client.colors.as_ref().unwrap().get_surface(&child, &qh, ());

    let share = app.share_display();
    let (w, h) = app.client.size.unwrap();
    let (buffer, pixels) = app.buffer(&server, w, h);
    app.capture_into(&share, &buffer, None);
    let mut before = centre(&pixels, (w, h));
    assert_eq!(before, RED);
    let mut viewer = App::connect(&server, 6);
    let mut waiting = None;
    for (n, &(does, wanted)) in steps.iter().enumerate() {
        let frame = waiting.take().unwrap_or_else(|| {
            let frame = share.create_frame(&qh, ());
            app.capture(&frame, &buffer);
            frame
        });
        app.sync();
        assert!(!app.client.ready, "step {n}: nothing has changed yet");
        for step in does {
            match step {
                SaysHdr => color.set_image_description(&hdr, RenderIntent::Perceptual),
                Unsets => color.unset_image_description(),
                Destroys => color.destroy(),
                CommitsChild => child.commit(),
                CommitsParent => parent.commit(),
            }
        }
        app.sync();
        let picture = server.display_picture("HEADLESS-1");
        let at = 8 + ((h / 2 * w + w / 2) * 4) as usize;
        let display = [picture[at + 2], picture[at + 1], picture[at]];
        let alone = viewer.share_window(&server, "olo.test.output");
        let drawn = viewer.centre_pixel(&server, &alone);
        alone.destroy();
        assert_eq!([display, drawn], [wanted; 2], "step {n}: the display and a fresh drawing");
        if wanted == before {
            app.sync();
            assert!(!app.client.ready, "step {n}: the share heard of a change");
            waiting = Some(frame);
        } else {
            app.captured().unwrap();
            frame.destroy();
            assert_eq!(centre(&pixels, (w, h)), wanted, "step {n}: the share that waited");
            before = wanted;
        }
    }
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_program_can_destroy_the_colour_object_after_its_surface() {
    let server = Server::start_with(&[("OLO_SCREEN", "test")]);
    let mut app = App::connect(&server, 6);
    let qh = app.queue.handle();
    let surface = app.client.compositor.as_ref().unwrap().create_surface(&qh, ());
    let colour = app.client.colors.as_ref().unwrap().get_surface(&surface, &qh, ());
    surface.destroy();
    colour.destroy();
    // A protocol error here disconnects the program and all its windows.
    app.sync();
}

/// A subsurface's program is still changing it when its parent commits.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_subsurfaces_new_colours_wait_for_its_own_commit() {
    check_subsurface_colours(&[(&[SaysHdr, CommitsParent], RED), (&[CommitsChild, CommitsParent], HDR_RED)]);
}

/// What a subsurface has committed shows with its parent's commit, also
/// if its program has asked for something else since.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_subsurfaces_committed_colours_outlast_a_later_change_of_mind() {
    check_subsurface_colours(&[
        (&[SaysHdr, CommitsChild, Unsets, CommitsParent], HDR_RED),
        (&[CommitsChild, CommitsParent], RED),
        (&[SaysHdr, CommitsChild, Destroys, CommitsParent], HDR_RED),
        (&[CommitsChild, CommitsParent], RED),
    ]);
}

/// The viewer keeps a padded buffer. A small update near the top
/// and a repair requested elsewhere must both land in the right row.
/// The renderer reads straight into a sealed pool. The ordinary one comes
/// after it on the same server, so its copy also shows that the direct
/// read left the renderer's settings as they were.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_shared_window_repairs_the_viewers_buffer_alongside_its_own_changes() {
    let server = Server::start();
    check_padded_capture(&server, true, "olo.test.share.sealed");
    check_padded_capture(&server, false, "olo.test.share.ordinary");
}

fn check_padded_capture(server: &Server, sealed: bool, app_id: &str) {
    let mut app = App::connect(server, 6);
    let a = app.open(app_id);
    let name = format!("olo-{}", server.id(app_id));
    app.pump_until("the window's share handle", |c| c.handles.contains_key(&name));
    let qh = app.queue.handle();
    let source = app.client.windows.as_ref().unwrap().create_source(&app.client.handles[&name], &qh, ());
    let share = app.share(source);
    let (w, h) = app.client.size.unwrap();
    assert_eq!((w, h), (SIZE.0 * app.scale, SIZE.1 * app.scale));
    let stride = w * 4 + 16;
    let len = 32 + h * stride;
    let file = pixels(server, len, sealed);
    file.write_all_at(&vec![0xaa; len as usize], 0).unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), len, &qh, ());
    let buffer = pool.create_buffer(32, w, h, stride, wl_shm::Format::Xrgb8888, &qh, ());
    app.capture_into(&share, &buffer, Some((0, 0, w, h)));
    let at = |x, y| (32 + y * stride + x * 4) as u64;
    let pixel = |x, y| {
        let mut bgr = [0; 3];
        file.read_exact_at(&mut bgr, at(x, y)).unwrap();
        bgr
    };
    assert_eq!(pixel(24, 18), [0; 3]);
    file.write_all_at(&[255; 4], at(63, 45)).unwrap();
    // (Written over without a word to app_server, to see what it copies.)
    file.write_all_at(&[0x55; 4], at(w - 1, h - 1)).unwrap();

    // Different red and blue values catch a swap on either read path.
    let mut next = vec![0; POOL];
    for y in 16..32 {
        let start = ((y * w + 20) * 4) as usize;
        next[start..start + 16 * 4].as_chunks_mut().0.fill([0x21, 0x54, 0xb7, 0xff]);
    }
    app.file.write_all_at(&next, POOL as u64).unwrap();
    let paint = |app: &App, offset| {
        let surface = &app.windows[a].surface;
        let next = app.pool.create_buffer(offset, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&next), 0, 0);
        surface.damage_buffer(20, 16, 16, 16);
        surface.commit();
        next.destroy();
    };
    paint(&app, POOL as i32);
    app.capture_into(&share, &buffer, Some((63, 45, 1, 1)));
    assert_eq!(pixel(24, 18), [0x21, 0x54, 0xb7]);
    assert_eq!(pixel(63, 45), [0; 3]);
    assert_eq!(pixel(24, h - 19), [0; 3]);
    assert_eq!(pixel(w, 18), [0xaa; 3], "row padding");
    let mut prefix = [0; 32];
    file.read_exact_at(&mut prefix, 0).unwrap();
    assert_eq!(prefix, [0xaa; 32], "pool offset");
    assert_eq!(pixel(w - 1, h - 1), [0x55; 3], "only the bounds of the damage are copied");
    paint(&app, 0);
    app.capture_into(&share, &buffer, None);
    assert_eq!(pixel(24, 18), [0; 3]);

    // Give the session a different, empty buffer for the next update,
    // without saying that it is new.
    paint(&app, POOL as i32);
    let fresh = pool.create_buffer(32, w, h, stride, wl_shm::Format::Argb8888, &qh, ());
    file.write_all_at(&vec![0xaa; len as usize], 0).unwrap();
    app.capture_into(&share, &fresh, None);
    assert_eq!(pixel(24, 18), [0x21, 0x54, 0xb7]);
    assert_eq!(pixel(w - 1, h - 1), [0; 3]);
    fresh.destroy();
    buffer.destroy();
    pool.destroy();
    share.destroy();
}

/// Three rotating buffers each need the changes since their own last
/// frame. A repair the viewer requested for one belongs to that one alone.
/// Sealed and ordinary buffers alternate, so a direct read must pass the
/// changes on to a copy and the other way round. They then swap places.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn returning_an_older_buffer_catches_up_on_the_changes_it_missed() {
    let server = Server::start();
    check_rotation(&server, 0, "olo.test.rotate.even");
    check_rotation(&server, 1, "olo.test.rotate.odd");
}

/// Every second buffer from `first_sealed` on is sealed.
fn check_rotation(server: &Server, first_sealed: usize, app_id: &str) {
    let mut app = App::connect(server, 6);
    let id = app.open(app_id);
    let share = app.share_window(server, app_id);
    let (w, h) = app.client.size.unwrap();
    let buffers = (0..4).map(|i| app.buffer_in(pixels(server, w * h * 4, i % 2 == first_sealed), w, h)).collect::<Vec<_>>();
    let at = |x, y| ((y * w + x) * 4) as u64;
    let pixel = |i: usize, x, y| {
        let mut bgr = [0; 3];
        buffers[i].1.read_exact_at(&mut bgr, at(x, y)).unwrap();
        bgr
    };
    let paint = |app: &App, x| {
        // Each commit adds a white square to the previous picture.
        let file = tempfile::tempfile_in(server.dir.path()).unwrap();
        file.set_len((w * h * 4) as u64).unwrap();
        for left in (16..=x).step_by(32) {
            for y in 16..24 {
                file.write_all_at(&[255; 32], at(left, y)).unwrap();
            }
        }
        let qh = app.queue.handle();
        let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), w * h * 4, &qh, ());
        let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        let surface = &app.windows[id].surface;
        surface.attach(Some(&buf), 0, 0);
        surface.damage_buffer(x, 16, 8, 8);
        surface.commit();
        buf.destroy();
        pool.destroy();
    };
    app.capture_into(&share, &buffers[0].0, None);
    paint(&app, 16);
    app.capture_into(&share, &buffers[1].0, None);
    paint(&app, 48);
    app.capture_into(&share, &buffers[2].0, None);

    // Sentinels outside the updates reveal a full copy.
    for (_, file) in &buffers[..2] {
        file.write_all_at(&[0x55; 4], at(w - 1, h - 1)).unwrap();
    }
    paint(&app, 80);
    app.capture_into(&share, &buffers[0].0, Some((w - 1, h - 1, 1, 1)));
    assert_eq!(pixel(0, w - 1, h - 1), [0; 3]);
    paint(&app, 112);
    app.capture_into(&share, &buffers[1].0, None);
    for x in [16, 48, 80, 112] {
        assert_eq!(pixel(1, x, 16), [255; 3]);
    }
    assert_eq!(pixel(1, w - 1, h - 1), [0x55; 3]);

    // A fourth buffer evicts the least recently returned one.
    buffers[2].1.write_all_at(&[0x55; 4], at(w - 1, h - 1)).unwrap();
    paint(&app, 144);
    app.capture_into(&share, &buffers[3].0, None);
    paint(&app, 176);
    app.capture_into(&share, &buffers[2].0, None);
    assert_eq!(pixel(2, w - 1, h - 1), [0; 3]);
    assert_eq!(pixel(2, 176, 16), [255; 3]);
    share.destroy();
    for (buffer, _) in buffers {
        buffer.destroy();
    }
}

/// A viewer can use one buffer for two shares, and take back a request
/// for a frame. Neither share's buffer may end up with the other's
/// picture, and a frame taken back doesn't use up the change that the
/// next request waits for.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn two_shares_of_one_buffer_keep_their_pictures_apart() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut shares = Vec::new();
    for app_id in ["olo.test.share.a", "olo.test.share.b"] {
        app.open(app_id);
        shares.push(app.share_window(&server, app_id));
    }
    let (a, b) = (0, 1);
    let qh = app.queue.handle();
    let (w, h) = app.client.size.unwrap();
    let len = w * h * 4;
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.set_len(2 * len as u64).unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), 2 * len, &qh, ());
    let [one, two] = [0, len].map(|at| pool.create_buffer(at, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ()));
    // The last pixel of `one`, far from B's changes.
    let corner = || {
        let mut bgr = [0; 3];
        file.read_exact_at(&mut bgr, (len - 4) as u64).unwrap();
        bgr
    };
    // The windows start black. The pool's second half is white.
    let paint = |app: &App, n: usize, offset: usize, (dw, dh)| {
        let surface = &app.windows[n].surface;
        let next = app.pool.create_buffer(offset as i32, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        surface.attach(Some(&next), 0, 0);
        surface.damage_buffer(0, 0, dw, dh);
        surface.commit();
        next.destroy();
    };
    let all = Some((0, 0, w, h));

    app.capture_into(&shares[a], &two, all);
    let taken_back = shares[a].create_frame(&qh, ());
    taken_back.attach_buffer(&one);
    taken_back.damage_buffer(0, 0, w, h);
    taken_back.capture();
    taken_back.destroy();
    app.capture_into(&shares[b], &one, all);
    // Both change before the display's next frame, A in every pixel.
    paint(&app, a, POOL, (w, h));
    paint(&app, b, 0, (8, 8));
    app.capture_into(&shares[b], &one, None);
    assert_eq!(corner(), [0; 3], "the frame taken back was drawn");

    // The buffer goes to A and back to B, with no word of it to B's share.
    app.capture_into(&shares[a], &one, all);
    assert_eq!(corner(), [255; 3]);
    paint(&app, b, 0, (8, 8));
    app.capture_into(&shares[b], &one, None);
    assert_eq!(corner(), [0; 3], "B's share left A's picture in the buffer");

    // Repeat while B remembers one as an older buffer.
    paint(&app, b, 0, (8, 8));
    app.capture_into(&shares[b], &two, None);
    paint(&app, a, POOL, (8, 8));
    app.capture_into(&shares[a], &one, all);
    assert_eq!(corner(), [255; 3]);
    paint(&app, b, 0, (8, 8));
    app.capture_into(&shares[b], &one, None);
    assert_eq!(corner(), [0; 3], "B reused an older buffer after A wrote it");
}

/// A frame that fails must not use up the change it was for: the viewer
/// asks again, and nothing else may ever change.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_frame_that_fails_leaves_its_change_to_the_next() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    let share = app.share_window(&server, "olo.test.amber");
    let (w, h) = app.client.size.unwrap();
    let (wide, _) = app.buffer(&server, w + 1, h);
    let (good, file) = app.buffer(&server, w, h);
    let capture = |app: &mut App, buffer| {
        let frame = share.create_frame(&app.queue.handle(), ());
        app.capture(&frame, buffer);
        let told = app.captured();
        frame.destroy();
        told
    };
    let refused = Err(WEnum::Value(frame::FailureReason::BufferConstraints));
    let whole = Ok(vec![(0, 0, w, h)]);
    assert_eq!(capture(&mut app, &wide), refused);
    assert_eq!(capture(&mut app, &good), whole, "the first frame");
    app.paint(n, true);
    assert_eq!(capture(&mut app, &wide), refused);
    assert_eq!(capture(&mut app, &good), whole, "the frame after a failed one");
    assert_eq!(centre(&file, (w, h)), [255; 3]);
}

/// "This request doesn't affect ext_image_copy_capture_frame_v1 objects
/// created by this object": a viewer may end its share as soon as it has
/// asked for its last frame. The share's hidden window draws until that
/// frame has come or gone, and no longer.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_frame_outlives_its_share() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    server.move_to(server.id("olo.test.amber"), 1);
    app.told(n, true, "the window's workspace to hide");

    let mut asked = None;
    for ended in ["before it is captured", "while it waits", "while it waits, then taken back"] {
        let share = app.share_window(&server, "olo.test.amber");
        app.told(n, false, "the share to start");
        let size = app.client.size.unwrap();
        let (buffer, file) = app.buffer(&server, size.0, size.1);
        let frame = if ended == "before it is captured" {
            let frame = share.create_frame(&app.queue.handle(), ());
            share.destroy();
            app.sync();
            app.capture(&frame, &buffer);
            frame
        } else {
            app.capture_into(&share, &buffer, Some((0, 0, size.0, size.1)));
            let frame = share.create_frame(&app.queue.handle(), ());
            app.capture(&frame, &buffer);
            app.sync();
            share.destroy();
            app.sync();
            assert!(!app.away(n), "the window stopped drawing for the frame that waits");
            frame
        };
        if ended.ends_with("taken back") {
            frame.destroy();
        } else {
            app.paint(n, true);
            assert_eq!(app.captured().map(|_| ()), Ok(()), "its share ended {ended}");
            if ended == "while it waits" {
                assert_eq!(centre(&file, size), [255; 3]);
            }
            // (Kept: the share has to end without its destroy.)
            asked = Some(frame);
        }
        app.told(n, true, "the last frame to end the share");
        app.paint(n, false);
    }
    drop(asked);
}

/// The same of the cursor's picture, where a frame that failed has left
/// the first one to come. The capture session of a cursor session that
/// went is still the viewer's to use, and hears the cursor's new size.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_cursor_frame_outlives_its_session() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let qh = app.queue.handle();
    let cursor = app.cursor_session(&app.pointer());
    let share = cursor.get_capture_session(&qh, ());
    app.pump_until("the cursor's buffer size", |c| c.size.is_some());
    let (w, h) = app.client.size.unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(app.file.as_fd(), (POOL * 2) as i32, &qh, ());
    let [wide, good] = [w + 1, w].map(|w| pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ()));

    let frame = share.create_frame(&qh, ());
    app.capture(&frame, &wide);
    assert_eq!(app.captured(), Err(WEnum::Value(frame::FailureReason::BufferConstraints)));
    frame.destroy();
    let frame = share.create_frame(&qh, ());
    cursor.destroy();
    app.sync();
    app.capture(&frame, &good);
    assert_eq!(app.captured(), Ok(vec![(0, 0, w, h)]));
    frame.destroy();
    app.sync();
    // (A protocol error would end the connection.)
    for _ in 0..2 {
        share.create_frame(&qh, ()).destroy();
        app.sync();
    }

    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { scale: Some(1.0), ..Default::default() } });
    let frame = share.create_frame(&qh, ());
    app.capture(&frame, &good);
    assert_eq!(app.captured(), Err(WEnum::Value(frame::FailureReason::BufferConstraints)));
    frame.destroy();
    app.sync();
    let (w, h) = app.client.size.filter(|size| *size != (w, h)).expect("the cursor's new size");
    let small = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
    let frame = share.create_frame(&qh, ());
    app.capture(&frame, &small);
    assert_eq!(app.captured(), Ok(vec![(0, 0, w, h)]));
}

/// A window can close while its viewer asks for frames. Each one hears
/// that the share stopped, also one made before and captured after, whose
/// share the viewer may have ended by then. The viewer stays connected.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_viewer_survives_the_window_it_shows() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut viewer = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    let [waits, idle, over] = [(); 3].map(|_| viewer.share_window(&server, "olo.test.amber"));
    let (w, h) = viewer.client.size.unwrap();
    let (buffer, _) = viewer.buffer(&server, w, h);
    let qh = viewer.queue.handle();
    let late = [&idle, &over].map(|share| share.create_frame(&qh, ()));
    over.destroy();
    viewer.capture_into(&waits, &buffer, Some((0, 0, w, h)));
    let waiting = waits.create_frame(&qh, ());
    viewer.capture(&waiting, &buffer);
    viewer.sync();
    app.windows[n].toplevel.destroy();
    app.windows[n]._xdg.destroy();
    app.windows[n].surface.destroy();
    app.sync();
    let stopped = Err(WEnum::Value(frame::FailureReason::Stopped));
    assert_eq!(viewer.captured(), stopped, "the frame that waited");
    waiting.destroy();
    viewer.sync();
    assert!(viewer.client.stopped);
    let mut refused = |frame: frame::ExtImageCopyCaptureFrameV1| {
        viewer.capture(&frame, &buffer);
        assert_eq!(viewer.captured(), stopped);
        frame.destroy();
        viewer.sync();
    };
    for frame in late {
        refused(frame);
    }
    // (A session forgotten too early keeps the second frame for good, and
    // refuses the third as a duplicate.)
    for _ in 0..3 {
        refused(idle.create_frame(&qh, ()));
    }
}

/// A cursor session gives its capture session once. A client that asks
/// again is cut off, and nobody else is.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn asking_twice_for_a_cursors_share_ends_only_that_client() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let mut other = App::connect(&server, 6);
    let cursor = app.cursor_session(&app.pointer());
    let _twice = [(); 2].map(|_| cursor.get_capture_session(&app.queue.handle(), ()));
    assert!(app.queue.roundtrip(&mut app.client).is_err());
    let error = app.conn.protocol_error().expect("a protocol error");
    assert_eq!((error.object_interface.as_str(), error.code), ("ext_image_copy_capture_cursor_session_v1", cursor::Error::DuplicateSession as u32));
    other.sync();
}

/// olo-wlproxy can be busy with another program while app_server answers
/// it. libwayland alone ends a connection that leaves 4 KiB unread beyond
/// what its socket holds.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_program_that_reads_late_keeps_its_connection() {
    let server = Server::start();
    let mut other = App::connect(&server, 6);
    let mut app = App::connect(&server, 6);
    let before = app.client.synced;
    let qh = app.queue.handle();
    for _ in 0..20 {
        for _ in 0..1000 {
            let _cb = app.conn.display().sync(&qh, ());
        }
        app.conn.flush().expect("app_server keeps the connection");
        // app_server has answered what it had from `app` by now.
        other.sync();
        other.sync();
    }
    app.pump_until("the answers", |c| c.synced == before + 20_000);
}

fn rejected_pool_resize(size: i32) {
    let server = Server::start();
    let mut other = App::connect(&server, 6);
    let mut app = App::connect(&server, 6);
    app.pool.resize(size);
    assert!(app.queue.roundtrip(&mut app.client).is_err());
    other.queue.roundtrip(&mut other.client).unwrap_or_else(|e| {
        let log = std::fs::read_to_string(server.dir.path().join("app_server.log")).unwrap_or_default();
        panic!("another client lost app_server after a pool resize to {size}: {e}\n{log}");
    });
    let error = app.conn.protocol_error().expect("a protocol error for the pool");
    assert_eq!((error.object_interface.as_str(), error.code), ("wl_shm_pool", wl_shm::Error::InvalidFd as u32));
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_zero_shm_pool_size_ends_only_that_client() {
    rejected_pool_resize(0);
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_negative_shm_pool_size_ends_only_that_client() {
    rejected_pool_resize(-1);
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_growing_shm_pool_can_hold_a_buffer_in_the_added_space() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let end = (POOL * 2) as i32;
    app.file.set_len((end + 4) as u64).unwrap();
    app.pool.resize(end + 4);
    let buffer = app.pool.create_buffer(end, 1, 1, 4, wl_shm::Format::Xrgb8888, &app.queue.handle(), ());
    app.sync();
    buffer.destroy();
}

/// Nothing is drawn on a hidden, bare workspace, so only its colour can
/// change in a share of it.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn a_share_of_a_hidden_bare_workspace_follows_its_colour() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 1, &app.queue.handle(), ());
    let share = app.share(source);
    let (w, h) = app.client.size.unwrap();
    let (buffer, file) = app.buffer(&server, w, h);
    app.capture_into(&share, &buffer, Some((0, 0, w, h)));
    let frame = share.create_frame(&app.queue.handle(), ());
    app.capture(&frame, &buffer);
    app.sync();
    let Reply::Settings { mut settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings.workspace_colors = vec![[10, 200, 30]; 2];
    server.ask(Request::SetSettings { settings });
    assert_eq!(app.captured(), Ok(vec![(0, 0, w, h)]));
    assert_eq!(centre(&file, (w, h)), [30, 200, 10]);
}

/// A program may open a share for every picture it takes, for days. So
/// may one that follows the pointer.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn shares_that_ended_are_forgotten() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let qh = app.queue.handle();
    let kept = || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", server.pid)).unwrap();
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap();
        line.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
    };
    let pointer = app.pointer();
    let open_and_close = |app: &mut App, shares: usize| {
        for n in 0..shares {
            let source = app.client.workspaces.as_ref().unwrap().create_workspace_source(app.client.output.as_ref().unwrap(), 1, &qh, ());
            let share = app.client.copier.as_ref().unwrap().create_session(&source, copy::Options::empty(), &qh, ());
            source.destroy();
            share.destroy();
            let cursor = app.cursor_session(&pointer);
            let share = cursor.get_capture_session(&qh, ());
            cursor.destroy();
            share.destroy();
            if n % 500 == 499 {
                app.sync();
            }
        }
    };
    open_and_close(&mut app, 2_000);
    let before = kept();
    open_and_close(&mut app, 20_000);
    let grew = kept().saturating_sub(before);
    println!("20,000 shares and cursor sessions left {grew} KiB");
    assert!(grew < 8 << 10, "20,000 shares and cursor sessions that ended left {grew} KiB in app_server");
}

#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn parked_before_its_first_commit_gets_suspended_in_its_first_configure() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let window = app.toplevel("olo.test.amber");
    app.sync();
    server.move_to(server.id("olo.test.amber"), 1);
    app.sync();
    assert!(app.client.configured.is_empty());
    window.surface.commit();
    app.pump_until("the first configure", |c| !c.configured.is_empty());
    assert!(app.away(0));
}

/// A window icon may lose its buffer before the client destroys the icon.
/// The same connection must still be able to change the window title.
#[test]
#[ignore = "live: Wayland surfaces and shares on a headless display"]
fn losing_an_icon_buffer_keeps_the_window_connected() {
    let server = Server::start();
    let mut app = App::connect(&server, 6);
    let n = app.open("olo.test.amber");
    let qh = app.queue.handle();
    let icon = app.client.icons.as_ref().unwrap().create_icon(&qh, ());
    let file = tempfile::tempfile_in(server.dir.path()).unwrap();
    file.set_len(32 * 32 * 4).unwrap();
    let pool = app.client.shm.as_ref().unwrap().create_pool(file.as_fd(), 32 * 32 * 4, &qh, ());
    let buffer = pool.create_buffer(0, 32, 32, 32 * 4, wl_shm::Format::Argb8888, &qh, ());
    icon.add_buffer(&buffer, 1);
    app.client.icons.as_ref().unwrap().set_icon(&app.windows[n].toplevel, Some(&icon));
    app.windows[n].surface.commit();
    app.sync();

    pool.destroy();
    buffer.destroy();
    app.sync();
    app.windows[n].toplevel.set_title("Amber".into());
    app.windows[n].surface.commit();
    icon.destroy();
    app.sync();
    let Reply::Windows { windows } = server.request(&Request::ListWindows) else { panic!("no windows") };
    assert!(windows.iter().any(|w| w.app_id == "olo.test.amber" && w.title == "Amber"));
}
