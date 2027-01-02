//! One program's connection: passed through to app_server, with enough of
//! its state kept to build it again on a new app_server.
//!
//! Every message is decoded (the proxy knows each global's interface; it
//! hides the ones it doesn't). Requests are passed on in order, and as
//! they go each object's lasting state is noted: how it was made, the
//! setters that still hold (title, app id, window geometry, …), a
//! surface's committed buffer, scale and regions, a buffer's recipe (its
//! pool or dma-buf planes, descriptors kept), subsurface stacking.
//!
//! When app_server goes away the program is told what a restart ends
//! (pointer and keyboard leave, frame callbacks fire, popups are dismissed,
//! selections cancelled, buffers released) and its requests wait. On the
//! new app_server the objects are made again with the same ids, in the
//! order they were first made; then each window's role is committed and
//! its configure acknowledged, and its contents committed; then the
//! waiting requests go on and the program never knew.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use wayland_backend::protocol::{AllowNull, ArgumentType, Interface};

use crate::interfaces::{self as ifs, event, request};
use crate::wire::{Arg, Conn, Msg, SERVER_START, decode};

mod split;

/// In a buffer's recipe, the temporary pool or params object.
const TEMP: u32 = u32::MAX;
const SHORTCUT_MANAGER: &str = "zwp_keyboard_shortcuts_inhibit_manager_v1";
const SHORTCUT_INHIBITOR: &str = "zwp_keyboard_shortcuts_inhibitor_v1";
/// The hello on a connection to app_server, and its answer (with pids).
pub const HELLO: &[u8; 4] = b"TBPX";
pub const HELLO_LEN: usize = 16;
/// How many of a program's ids a replay makes and frees at once
/// (`replay_ids`). app_server answers each with 24 bytes, so a portion
/// is a fraction of what a socket holds.
const IDS_AT_ONCE: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for app_server's answer to our hello.
    Hello,
    /// Replaying: learning the new app_server's globals.
    Globals,
    /// Replaying: windows' roles committed, waiting for their configures.
    Configure,
    Live,
    /// app_server has gone; waiting for the next one.
    Down,
}

#[derive(Default, Clone)]
struct Surface {
    pending: Contents,
    current: Contents,
    /// This surface and its subsurfaces' surfaces, bottom to top.
    stack: Vec<u32>,
    /// The wl_subsurface making this a subsurface.
    sub: Option<u32>,
    xdg: Option<u32>,
    layer: Option<u32>,
    /// The program has committed it (`commit_tree` commits only those).
    committed: bool,
    /// It has been committed, had a role or been a cursor or drag icon
    /// (`release_held`).
    shown: bool,
}

type Rects = Vec<(bool, [i32; 4])>;

/// A surface can still show a destroyed buffer after the program gives
/// its id to another object. Copies on other connections keep its seq.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BufferId {
    id: u32,
    seq: u64,
}

#[derive(Default, Clone)]
struct Contents {
    /// `None` leaves the attachment alone. `Some(None)` detaches it.
    attachment: Option<Option<BufferId>>,
    scale: Option<i32>,
    transform: Option<i32>,
    /// `Some(None)`: the whole surface.
    input: Option<Option<Rects>>,
    opaque: Option<Option<Rects>>,
}

impl Contents {
    fn buffer(&self) -> Option<BufferId> {
        self.attachment.flatten()
    }

    fn apply(&mut self, p: Contents) {
        self.attachment = p.attachment.or(self.attachment);
        self.scale = p.scale.or(self.scale);
        self.transform = p.transform.or(self.transform);
        self.input = p.input.or(self.input.take());
        self.opaque = p.opaque.or(self.opaque.take());
    }
}

#[derive(Default)]
enum Extra {
    #[default]
    None,
    Surface(Box<Surface>),
    /// How to make the buffer again (`TEMP` standing for a temporary
    /// object), and whether app_server still holds it.
    Buffer {
        recipe: Vec<Msg>,
        busy: bool,
        via: Option<Parent>,
    },
    Pool {
        size: i32,
    },
    Params {
        adds: Vec<Msg>,
        used: bool,
    },
    Region(Rects),
    /// Contacts whose down reached the program on this connection.
    Touch {
        contacts: HashSet<i32>,
        frame: bool,
    },
    XdgSurface {
        surface: u32,
        role: Option<u32>,
    },
    Popup {
        xdg: u32,
    },
    Toplevel {
        xdg: u32,
    },
    Layer {
        surface: u32,
    },
    Subsurface {
        surface: u32,
        parent: u32,
    },
    /// The wl_seat of a pointer shape device. The client may release the
    /// wl_pointer it used to create the device and keep setting shapes.
    PointerShape {
        seat: Parent,
    },
    /// The program can release the seat and keep the inhibitor. Only
    /// the app_server that sent `active` has granted it the keyboard.
    ShortcutInhibitor {
        seat: Parent,
        active: bool,
    },
    Token {
        done: bool,
    },
}

/// What an object was made from, as it was then: the id may since have
/// been destroyed, or reused for something else.
#[derive(Clone, Copy)]
struct Parent {
    id: u32,
    seq: u64,
    iface: &'static Interface,
    version: u32,
    /// The global it was bound from, if it was.
    global: Option<u32>,
}

/// The program still owns this object. A later registry announcement,
/// seat capability or app_server can let us make it again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiting {
    Input,
    Touch(u32),
}

struct Obj {
    iface: &'static Interface,
    version: u32,
    /// When it was made, to make it again in the same order.
    seq: u64,
    /// The request that made it, descriptors duplicated.
    create: Option<Msg>,
    parent: Option<Parent>,
    /// Bound from this global (the program's name for it).
    global: Option<u32>,
    /// Made by a request still waiting to be passed on.
    unsent: bool,
    /// Can't be made again: requests to it are dropped until the program
    /// destroys it.
    zombie: bool,
    waiting: Option<Waiting>,
    /// Destroyed; the id is free again after wl_display.delete_id.
    destroyed: bool,
    /// Taken from this app_server by us (`split`: it is on another now,
    /// or was a popup of a window that went), and destroyed here: what
    /// this app_server still says of it is dropped, its delete_id too.
    left: bool,
    /// Setters that still hold, the latest of each kind:
    /// `(slot, request, obj_seq_at_record, state_seq_at_record)`.
    slots: Vec<(&'static str, Msg, u64, u64)>,
    x: Extra,
}

impl Obj {
    fn new(iface: &'static Interface, version: u32, seq: u64) -> Obj {
        Obj { iface, version, seq, create: None, parent: None, global: None, unsent: true, zombie: false, waiting: None, destroyed: false, left: false, slots: Vec::new(), x: Extra::None }
    }

    fn live(&self) -> bool {
        !self.zombie && self.waiting.is_none() && !self.destroyed && !self.unsent && !self.left
    }

    fn binding(&self, id: u32) -> Parent {
        Parent { id, seq: self.seq, iface: self.iface, version: self.version, global: self.global }
    }

    fn end_inhibition(&mut self, id: u32) -> Option<Msg> {
        let Extra::ShortcutInhibitor { active, .. } = &mut self.x else { return None };
        std::mem::take(active).then(|| Msg::new(id, event(self.iface, "inactive"), vec![]))
    }
}

#[derive(Clone)]
struct Global {
    /// The name the program knows it by.
    name: u32,
    /// Connector from wl_output.name, if the program has heard it.
    connector: Option<Vec<u8>>,
    iface: &'static Interface,
    /// Minimum version for a replacement. A side keeps the version from the split.
    version: u32,
    /// Highest version we can bind on this app_server, including during replay.
    up_version: u32,
    /// Its name on the app_server we're connected to.
    up: Option<u32>,
}

/// Objects of our own on app_server, made while replaying.
enum Temp {
    Filler,
    /// The last of a portion of the program's ids. The next portion
    /// starts at this one.
    Ids(u32),
    Barrier(Phase),
    Output(u32),
    OutputNames,
    /// Everything before it has been done by app_server, and said
    /// (`split::gate`).
    Gate,
    Other,
}

pub struct Client {
    pub down: Conn,
    pub up: Option<Conn>,
    pub pid: i32,
    pub control_id: u64,
    pub uid: u32,
    pub phase: Phase,
    /// The app_server we're connected to, and the one before.
    pub server: i32,
    old_server: i32,
    /// The app_server that dropped us in the middle of a replay.
    dropped_by: i32,
    pub down_since: Option<Instant>,
    pub last_try: Option<Instant>,
    pub(crate) reconnect: Option<crate::reconnect::Pending>,
    /// Moved to another app_server (an agent screen's, or from one to the
    /// person's): its socket for proxied programs. None: the proxy's own.
    pub away: Option<std::path::PathBuf>,
    /// Since when that app_server's socket has had no one listening (its
    /// session gone), while waiting for it.
    pub away_gone: Option<Instant>,
    /// app_server sent a protocol error: the connection ends for good.
    errored: bool,
    objs: HashMap<u32, Obj>,
    seq: u64,
    /// The highest id the program has used.
    max_id: u32,
    /// The highest client id sent on the current upstream connection (for
    /// `split::gate` and filling id gaps on the main connection:
    /// libwayland rejects any new id more than one past this).
    highest_up: u32,
    /// The program has split off a window. Ids used only on the side can
    /// leave gaps on main even after the side closes and main reconnects.
    split_used: bool,
    /// Requests waiting to be passed on.
    queue: VecDeque<Msg>,
    globals: Vec<Global>,
    /// Globals the new app_server announced while replaying. A side keeps
    /// these up to date for later binds to names from the main connection.
    fresh: Vec<(u32, &'static Interface, u32)>,
    /// Connector names by the new app_server's registry number during replay.
    output_names: HashMap<u32, Vec<u8>>,
    /// The program's ids for app_server's objects, and back.
    s_up: HashMap<u32, u32>,
    s_down: HashMap<u32, u32>,
    /// app_server objects the program destroyed, for decoding messages
    /// already on their way.
    /// (With its interface and version; and, for one of the program's
    /// own on a window's connection, the id whose delete_id the program
    /// is owed when app_server frees it, or 0.)
    graveyard: HashMap<u32, (&'static Interface, u32, u32)>,
    temps: HashMap<u32, (&'static Interface, Temp)>,
    next_temp: u32,
    /// Configures we acknowledged ourselves, and those the current
    /// app_server sent: (xdg or layer surface, serial).
    acked: HashSet<(u32, u32)>,
    sent_configures: HashSet<(u32, u32)>,
    /// Monotonic counter ordering toplevel state setters against upstream
    /// configures so acknowledging a compositor-revoked configure drops an
    /// earlier `set_fullscreen`/`set_maximized` without dropping a newer one.
    state_seq: u64,
    /// Latest `xdg_toplevel.configure` state flags (`(toplevel_id, fullscreen, maximized)`)
    /// waiting for the matching `xdg_surface.configure`, keyed by `xdg_surface` id.
    pending_toplevel_states: HashMap<u32, (u32, bool, bool)>,
    /// Toplevel state flags captured when `xdg_surface.configure(serial)` arrived,
    /// keyed by `(xdg_surface, serial)` -> `(toplevel_id, fullscreen, maximized, state_seq)`.
    sent_toplevel_states: HashMap<(u32, u32), (u32, bool, bool, u64)>,
    /// Device → the surface it entered (pointer, keyboard, text input,
    /// drag and drop). A drag's entry stays when its surface goes, with
    /// 0 for the surface (`unlink`), because `wl_data_device.leave` names
    /// no surface. Only devices the program still has are here.
    focus: HashMap<u32, u32>,
    /// What the program was last told of a surface's scale, by object and
    /// event (`told_again`).
    told: HashMap<(u32, u16), u32>,
    /// A fractional scale's latest preferred_scale, kept until its surface
    /// is shown (`held_for`): fractional scale → (its surface, the event).
    held: HashMap<u32, (u32, Msg)>,
    /// What app_server last said of a pointer or a keyboard that still
    /// holds, by device and event: the enter it is in a surface by, a
    /// keyboard's keymap, repeat and modifiers. For when the program has
    /// windows on several app_servers and one seat for them (`split`).
    seen: HashMap<(u32, u16), Msg>,
    started: Instant,
    /// Windows of the program on another app_server than its others,
    /// each with a connection of its own there (`split`).
    pub sides: Vec<Client>,
    /// What makes this one such a connection, of another's program.
    side: Option<split::Side>,
    /// The ids this connection's app_server knows the program's objects
    /// by (a window's connection: its ids there are its own).
    xlate: Option<split::Xlate>,
    /// What the program is to be told, while it has windows elsewhere:
    /// said through `split` (one seat for several app_servers), not
    /// straight to `down`.
    outbox: Option<Vec<Msg>>,
    /// Objects being destroyed whose delete_id another connection gives
    /// the program.
    quiet: HashSet<u32>,
    /// Barriers out after objects were taken from this app_server
    /// (`split::gate`): the program's next request waits for them.
    gates: u32,
    /// The program's requests and its one seat, among its connections.
    shared: split::Shared,
}

type Res<T = ()> = Result<T, String>;

impl Client {
    #[cfg(test)]
    pub(crate) fn fixture_ending(&mut self) {
        self.errored = true;
    }

    #[cfg(test)]
    pub fn fixture_toplevel(&mut self, present: bool) {
        use wayland_client::Proxy as _;
        use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
        if present {
            let mut object = Obj::new(XdgToplevel::interface(), 1, 2);
            object.unsent = false;
            self.objs.insert(2, object);
        } else {
            self.objs.remove(&2);
        }
        self.phase = Phase::Live;
    }

    pub fn new(down: Conn, pid: i32, uid: u32) -> Client {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_CONTROL_ID: AtomicU64 = AtomicU64::new(1);
        let mut objs = HashMap::new();
        let mut display = Obj::new(ifs::display(), 1, 0);
        display.unsent = false;
        objs.insert(1, display);
        Client {
            down,
            up: None,
            pid,
            control_id: NEXT_CONTROL_ID.fetch_add(1, Ordering::Relaxed),
            uid,
            phase: Phase::Down,
            server: 0,
            old_server: 0,
            dropped_by: 0,
            down_since: Some(Instant::now()),
            last_try: None,
            reconnect: None,
            away: None,
            away_gone: None,
            errored: false,
            objs,
            seq: 1,
            max_id: 1,
            highest_up: 1,
            split_used: false,
            queue: VecDeque::new(),
            globals: Vec::new(),
            fresh: Vec::new(),
            output_names: HashMap::new(),
            s_up: HashMap::new(),
            s_down: HashMap::new(),
            graveyard: HashMap::new(),
            temps: HashMap::new(),
            next_temp: 0,
            acked: HashSet::new(),
            sent_configures: HashSet::new(),
            state_seq: 0,
            pending_toplevel_states: HashMap::new(),
            sent_toplevel_states: HashMap::new(),
            focus: HashMap::new(),
            told: HashMap::new(),
            held: HashMap::new(),
            seen: HashMap::new(),
            started: Instant::now(),
            sides: Vec::new(),
            side: None,
            xlate: None,
            outbox: None,
            quiet: HashSet::new(),
            gates: 0,
            shared: split::Shared::default(),
        }
    }

    /// Connected (again): say who we're speaking for.
    pub fn connected(&mut self, mut up: Conn) {
        let mut hello = Vec::with_capacity(HELLO_LEN);
        hello.extend_from_slice(HELLO);
        hello.extend_from_slice(&1u32.to_ne_bytes());
        hello.extend_from_slice(&self.pid.to_ne_bytes());
        hello.extend_from_slice(&self.uid.to_ne_bytes());
        up.send_raw(&hello);
        self.up = Some(up);
        self.phase = Phase::Hello;
    }

    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    /// Take the program to another app_server (`to`: its socket for
    /// proxied programs; None, the proxy's own): this one is let go as if
    /// it had restarted (the program is told what a restart ends), and
    /// everything is replayed on that one, as after a restart. Refused
    /// while a replay is under way.
    pub fn move_to(&mut self, to: Option<std::path::PathBuf>) -> Res {
        self.check_move()?;
        if self.away == to {
            return Ok(());
        }
        self.away = to;
        self.reconnect = None;
        self.away_gone = None;
        if self.phase == Phase::Live {
            self.lost();
        }
        // (At once, not after the usual pause.)
        self.last_try = None;
        self.down_since = Some(Instant::now());
        Ok(())
    }

    pub fn check_move(&self) -> Res {
        if !matches!(self.phase, Phase::Live | Phase::Down) {
            return Err("it is being replayed; try again in a moment".into());
        }
        if self.errored {
            return Err("its connection is ending".into());
        }
        Ok(())
    }

    // ---- from the program -------------------------------------------------

    pub fn read_client(&mut self) -> Res {
        if self.split_up() {
            return self.read_program();
        }
        while let Some((id, op, len)) = self.down.peek()? {
            let body = self.down.inbuf[8..len].to_vec();
            self.down.inbuf.drain(..len);
            let Some(obj) = self.objs.get(&id) else {
                return Err(format!("request to unknown object {id}"));
            };
            let (iface, version) = (obj.iface, obj.version);
            let desc = iface.requests.get(op as usize).ok_or_else(|| format!("{}: no request {op}", iface.name))?;
            let msg = decode(id, op, &body, desc.signature, &mut self.down.infds)?;
            if let Some(new) = msg.new_id() {
                let (child, version) = if iface.name == "wl_registry" {
                    let child = ifs::global(msg.str(1)).ok_or_else(|| format!("bind to {}", String::from_utf8_lossy(msg.str(1))))?;
                    (child, msg.uint(2))
                } else {
                    (desc.child_interface.ok_or("untyped new id")?, version)
                };
                if new >= SERVER_START || new == 0 {
                    return Err(format!("bad new id {new}"));
                }
                self.max_id = self.max_id.max(new);
                self.seq += 1;
                self.objs.insert(new, Obj::new(child, version, self.seq));
                self.told.retain(|&(id, _), _| id != new);
            }
            self.queue.push_back(msg);
            if self.queue.len() > 200_000 {
                return Err("too many requests waiting".into());
            }
        }
        self.pump();
        Ok(())
    }

    /// Pass on waiting requests, if we're live.
    pub fn pump(&mut self) {
        while self.phase == Phase::Live
            && let Some(msg) = self.queue.pop_front()
        {
            self.request(msg);
        }
    }

    fn is_zombie(&self, id: u32) -> bool {
        if id >= SERVER_START && !self.s_up.contains_key(&id) {
            return true;
        }
        self.objs.get(&id).is_none_or(|o| o.zombie || o.left)
    }

    fn request(&mut self, mut msg: Msg) {
        let Some(obj) = self.objs.get(&msg.id) else { return };
        let iface = obj.iface;
        let desc = &iface.requests[msg.op as usize];
        let new = msg.new_id();
        if obj.waiting.is_some() && new.is_none() {
            if desc.is_destructor {
                self.forget(msg.id, true);
            }
            return;
        }
        let mut doomed = obj.zombie;
        for (i, t) in desc.signature.iter().enumerate() {
            if let ArgumentType::Object(null) = t {
                let o = msg.uint(i);
                if new.is_none() && self.objs.get(&o).is_some_and(|o| o.waiting.is_some()) {
                    return;
                }
                if o != 0 && self.is_zombie(o) {
                    if *null == AllowNull::Yes {
                        msg.args[i] = Arg::Object(0);
                    } else {
                        doomed = true;
                    }
                }
            }
        }
        if !doomed && msg.id >= SERVER_START && !self.s_up.contains_key(&msg.id) {
            doomed = true;
        }
        if let Some(new) = new
            && let Some(o) = self.objs.get_mut(&new)
        {
            o.unsent = false;
        }
        let client_bind_global = (iface.name == "wl_registry" && desc.name == "bind").then(|| msg.uint(0));
        if !doomed && !self.record(&mut msg, desc.name) {
            doomed = true;
        }
        if doomed {
            if let Some(new) = new {
                self.zombify(new);
            }
            if desc.is_destructor && self.objs.get(&msg.id).is_some_and(|o| o.zombie) {
                self.forget(msg.id, true);
            }
            return;
        }
        if let Some(new) = new {
            let parent = self.objs.get(&msg.id).map(|p| p.binding(msg.id));
            if let Some(o) = self.objs.get_mut(&new) {
                o.create = msg.dup().ok().map(|mut m| {
                    // `record` translated `wl_registry.bind`'s global name to
                    // the current app_server's `up`; keep the program's own
                    // global name in `create` so `prepare()` can look it up in
                    // `self.globals` on the next app_server restart.
                    if let Some(name) = client_bind_global {
                        m.args[0] = Arg::Uint(name);
                    }
                    m
                });
                o.parent = parent;
            }
            if self.defer_input(new) {
                return;
            }
        }
        // The scale held for a surface this shows is the program's now.
        if let Some(surface) = Self::shows(iface.name, desc.name, &msg) {
            self.release_held(surface);
        }
        // (Sent as app_server knows it first: once destroyed, the program's
        // id for one of app_server's objects no longer maps to app_server's.
        // The two are the same until app_server restarts, when an id the
        // program still held makes the next app_server's differ.)
        let id = msg.id;
        self.send_up(msg);
        if desc.is_destructor {
            self.destroyed(id);
        }
    }

    /// Note what a request changes; false to drop it.
    fn record(&mut self, msg: &mut Msg, name: &'static str) -> bool {
        let iface = self.objs[&msg.id].iface.name;
        let new = msg.new_id();
        // What a new object is.
        if let Some(new) = new {
            let x = match self.objs[&new].iface.name {
                "wl_surface" => Extra::Surface(Box::new(Surface { stack: vec![new], ..Default::default() })),
                "wl_region" => Extra::Region(Vec::new()),
                "wl_touch" => Extra::Touch { contacts: HashSet::new(), frame: false },
                "wl_shm_pool" => Extra::Pool { size: msg.int(2) },
                "zwp_linux_buffer_params_v1" => Extra::Params { adds: Vec::new(), used: false },
                "xdg_surface" => {
                    let surface = msg.uint(1);
                    if let Some(s) = self.surface(surface) {
                        s.xdg = Some(new);
                    }
                    Extra::XdgSurface { surface, role: None }
                }
                "xdg_toplevel" => {
                    if let Some(Extra::XdgSurface { role, .. }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                        *role = Some(new);
                    }
                    Extra::Toplevel { xdg: msg.id }
                }
                "xdg_popup" => {
                    if let Some(Extra::XdgSurface { role, .. }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                        *role = Some(new);
                    }
                    Extra::Popup { xdg: msg.id }
                }
                "zwlr_layer_surface_v1" => {
                    let surface = msg.uint(1);
                    if let Some(s) = self.surface(surface) {
                        s.layer = Some(new);
                    }
                    Extra::Layer { surface }
                }
                "wl_subsurface" => {
                    let (surface, parent) = (msg.uint(1), msg.uint(2));
                    if let Some(s) = self.surface(surface) {
                        s.sub = Some(new);
                    }
                    if let Some(p) = self.surface(parent) {
                        p.stack.retain(|&s| s != surface);
                        p.stack.push(surface);
                    }
                    Extra::Subsurface { surface, parent }
                }
                "xdg_activation_token_v1" => Extra::Token { done: false },
                "wl_buffer" => self.buffer_recipe(msg),
                "wp_cursor_shape_device_v1" if name == "get_pointer" => self.objs.get(&msg.uint(1)).and_then(|pointer| pointer.parent).map_or(Extra::None, |seat| Extra::PointerShape { seat }),
                SHORTCUT_INHIBITOR => {
                    let seat = msg.uint(2);
                    let Some(o) = self.objs.get(&seat).filter(|o| o.iface.name == "wl_seat") else { return false };
                    Extra::ShortcutInhibitor { seat: o.binding(seat), active: false }
                }
                _ => Extra::None,
            };
            self.objs.get_mut(&new).unwrap().x = x;
        }
        match (iface, name) {
            ("wl_fixes", "destroy_registry") => self.destroyed(msg.uint(0)),
            ("wl_registry", "bind") => {
                if let Some(o) = new.and_then(|n| self.objs.get_mut(&n)) {
                    o.global = Some(msg.uint(0));
                }
                let Some(g) = self.globals.iter().find(|g| g.name == msg.uint(0)) else { return false };
                if g.iface.name.as_bytes() != msg.str(1) {
                    return false;
                }
                let Some(up) = g.up.filter(|_| msg.uint(2) <= g.up_version) else {
                    return self.side.is_some() && matches!(g.iface.name, "wl_seat" | SHORTCUT_MANAGER);
                };
                msg.args[0] = Arg::Uint(up);
            }
            ("wl_surface", _) => {
                let id = msg.id;
                let rects = |c: &Client, r: u32| -> Option<Rects> {
                    match c.objs.get(&r).map(|o| &o.x) {
                        Some(Extra::Region(r)) => Some(r.clone()),
                        _ => None,
                    }
                };
                let input = (name == "set_input_region").then(|| rects(self, msg.uint(0)));
                let opaque = (name == "set_opaque_region").then(|| rects(self, msg.uint(0)));
                let attachment = (name == "attach").then(|| self.buffer_id(msg.uint(0)));
                let mut busy = None;
                let mut unmapped_xdg = None;
                if let Some(s) = self.surface(id) {
                    match name {
                        "attach" => s.pending.attachment = attachment,
                        "set_buffer_scale" => s.pending.scale = Some(msg.int(0)),
                        "set_buffer_transform" => s.pending.transform = Some(msg.int(0)),
                        "set_input_region" => s.pending.input = input,
                        "set_opaque_region" => s.pending.opaque = opaque,
                        "commit" => {
                            let had_buffer = s.current.buffer().is_some();
                            busy = s.pending.buffer();
                            let p = std::mem::take(&mut s.pending);
                            s.current.apply(p);
                            s.committed = true;
                            if had_buffer && s.current.buffer().is_none() {
                                unmapped_xdg = s.xdg;
                            }
                        }
                        _ => {}
                    }
                }
                // A null-buffer unmap resets xdg_toplevel role state on
                // app_server; clear all remembered xdg_toplevel setters so a
                // later restart does not replay stale fullscreen, maximized,
                // title, or parent state. Its tag stays: app_server keeps
                // it through an unmap.
                let unmapped_role = unmapped_xdg.and_then(|xdg| match self.objs.get(&xdg).map(|o| &o.x) {
                    Some(Extra::XdgSurface { role: Some(role), .. }) => Some(*role),
                    _ => None,
                });
                if let Some(role) = unmapped_role
                    && let Some(o) = self.objs.get_mut(&role)
                    && o.iface.name == "xdg_toplevel"
                {
                    o.slots.retain(|(slot, ..)| matches!(*slot, "set_toplevel_tag" | "set_toplevel_description"));
                }
                self.mark_buffer_busy(busy);
            }
            ("wl_region", "add" | "subtract") => {
                let r = [msg.int(0), msg.int(1), msg.int(2), msg.int(3)];
                if let Some(Extra::Region(rects)) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                    rects.push((name == "add", r));
                }
            }
            ("wl_shm_pool", "resize") => {
                let new_size = msg.int(0);
                let Some(Extra::Pool { size }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) else { return true };
                if new_size <= 0 || new_size < *size {
                    // Let app_server report the protocol error. Keep the
                    // previous size for replaying the pool and its buffers.
                    return true;
                }
                *size = new_size;
            }
            ("zwp_linux_buffer_params_v1", "add") => {
                if let (Ok(m), Some(Extra::Params { adds, .. })) = (msg.dup(), self.objs.get_mut(&msg.id).map(|o| &mut o.x)) {
                    adds.push(m);
                }
            }
            ("zwp_linux_buffer_params_v1", "create" | "create_immed") => {
                if let Some(Extra::Params { used, .. }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                    *used = true;
                }
            }
            ("wl_subsurface", "place_above" | "place_below") => {
                if let Some(Extra::Subsurface { surface, parent }) = self.objs.get(&msg.id).map(|o| &o.x) {
                    let (surface, parent, sibling) = (*surface, *parent, msg.uint(0));
                    if let Some(p) = self.surface(parent)
                        && surface != sibling
                    {
                        p.stack.retain(|&s| s != surface);
                        let at = p.stack.iter().position(|&s| s == sibling).unwrap_or(p.stack.len() - 1);
                        p.stack.insert(if name == "place_above" { at + 1 } else { at }, surface);
                    }
                }
            }
            ("xdg_surface" | "zwlr_layer_surface_v1", "ack_configure") => {
                let key = (msg.id, msg.uint(0));
                if self.acked.remove(&key) {
                    return false;
                }
                if !self.sent_configures.contains(&key) {
                    // Sent by an app_server that has gone.
                    return false;
                }
                self.sent_configures.retain(|&(o, s)| o != key.0 || s > key.1);
                if let Some((tl_id, is_fs, is_max, cfg_seq)) = self.sent_toplevel_states.remove(&key) {
                    self.sent_toplevel_states.retain(|&(o, s), _| o != key.0 || s > key.1);
                    if let Some(tl) = self.objs.get_mut(&tl_id) {
                        // If the compositor configured the toplevel out of
                        // fullscreen/maximized (e.g. another window took over
                        // or the output disappeared) and the client acked that
                        // configure without sending a newer setter, drop the
                        // stale setter so a restart never resurrects it.
                        tl.slots.retain(|(s, _, _, slot_seq)| {
                            if *slot_seq >= cfg_seq {
                                return true;
                            }
                            !((*s == "fullscreen" && !is_fs) || (*s == "maximized" && !is_max))
                        });
                    }
                }
            }
            _ => {}
        }
        // A toplevel's tag (xdg-toplevel-tag: `private`, `floating`) is set
        // by a request of the manager's about the toplevel: kept with the
        // toplevel, as its other setters are.
        let holder = match (iface, name) {
            ("xdg_toplevel_tag_manager_v1", "set_toplevel_tag" | "set_toplevel_description") => msg.uint(0),
            _ => msg.id,
        };
        if let Some(slot) = slot(iface, name)
            && let Ok(m) = msg.dup()
        {
            self.state_seq += 1;
            let obj_seq = self.seq;
            let state_seq = self.state_seq;
            if let Some(o) = self.objs.get_mut(&holder) {
                o.slots.retain(|(s, ..)| *s != slot);
                o.slots.push((slot, m, obj_seq, state_seq));
            }
        }
        true
    }

    /// How to make a new buffer again.
    fn buffer_recipe(&self, msg: &Msg) -> Extra {
        let parent = &self.objs[&msg.id];
        let mut recipe = Vec::new();
        match parent.iface.name {
            "wl_shm_pool" => {
                let (Some(create), Extra::Pool { size }) = (&parent.create, &parent.x) else { return Extra::None };
                let Some(Arg::Fd(fd)) = create.args.get(1) else { return Extra::None };
                let Ok(fd) = fd.try_clone() else { return Extra::None };
                let Ok(buffer) = msg.dup() else { return Extra::None };
                let shm = &self.objs.get(&create.id);
                let Some(shm) = shm else { return Extra::None };
                recipe.push(Msg::new(create.id, request(shm.iface, "create_pool"), vec![Arg::NewId(TEMP), Arg::Fd(fd), Arg::Int(*size)]));
                recipe.push(Msg { id: TEMP, ..buffer });
                recipe.push(Msg::new(TEMP, request(parent.iface, "destroy"), vec![]));
            }
            "zwp_linux_buffer_params_v1" => {
                let (Some(create), Extra::Params { adds, .. }) = (&parent.create, &parent.x) else { return Extra::None };
                let Some(dmabuf) = self.objs.get(&create.id) else { return Extra::None };
                recipe.push(Msg::new(create.id, request(dmabuf.iface, "create_params"), vec![Arg::NewId(TEMP)]));
                for add in adds {
                    let Ok(add) = add.dup() else { return Extra::None };
                    recipe.push(Msg { id: TEMP, ..add });
                }
                let Ok(buffer) = msg.dup() else { return Extra::None };
                recipe.push(Msg { id: TEMP, ..buffer });
                recipe.push(Msg::new(TEMP, request(parent.iface, "destroy"), vec![]));
            }
            _ => {
                let Ok(m) = msg.dup() else { return Extra::None };
                recipe.push(m);
                return Extra::Buffer { recipe, busy: false, via: None };
            }
        }
        Extra::Buffer { recipe, busy: false, via: parent.parent }
    }

    fn buffer_id(&self, id: u32) -> Option<BufferId> {
        let o = self.objs.get(&id)?;
        (o.live() && o.iface.name == "wl_buffer").then_some(BufferId { id, seq: o.seq })
    }

    fn mark_buffer_busy(&mut self, buffer: Option<BufferId>) {
        if let Some(b) = buffer
            && let Some(o) = self.objs.get_mut(&b.id)
            && o.live()
            && o.seq == b.seq
            && let Extra::Buffer { busy, .. } = &mut o.x
        {
            *busy = true;
        }
    }

    fn surface(&mut self, id: u32) -> Option<&mut Surface> {
        match self.objs.get_mut(&id).map(|o| &mut o.x) {
            Some(Extra::Surface(s)) => Some(s),
            _ => None,
        }
    }

    /// The program destroyed `id` (passed on).
    fn destroyed(&mut self, id: u32) {
        self.unlink(id);
        self.held.remove(&id);
        if id >= SERVER_START {
            if let Some(up) = self.s_up.remove(&id) {
                self.s_down.remove(&up);
                let o = &self.objs[&id];
                self.graveyard.insert(up, (o.iface, o.version, 0));
            }
            self.objs.remove(&id);
        } else if self.xlate.is_some() {
            // A window's connection: the program's id is free of it at
            // once (the program hears of the id's end from the main
            // connection, or from here when app_server has freed ours).
            let Some(o) = self.objs.remove(&id) else { return };
            let notify = if self.quiet.remove(&id) { 0 } else { id };
            match self.xlate.as_mut().and_then(|x| x.retire(id)) {
                Some(up) => {
                    self.graveyard.insert(up, (o.iface, o.version, notify));
                }
                None if notify != 0 => self.send_down(Msg::new(1, event(ifs::display(), "delete_id"), vec![Arg::Uint(id)])),
                None => {}
            }
        } else if let Some(o) = self.objs.get_mut(&id) {
            o.destroyed = true;
            o.slots.clear();
            o.create = None;
        }
    }

    /// Undo an object's links to others as it goes.
    fn unlink(&mut self, id: u32) {
        // A device's input ends with the device. Once its delete_id has
        // come, the program can give its id to another object, and a
        // leave sent at a restart would reach that object instead.
        self.focus.remove(&id);
        if !self.seen.is_empty() && self.objs.get(&id).is_some_and(|o| matches!(o.iface.name, "wl_pointer" | "wl_keyboard")) {
            self.seen.retain(|(dev, _), _| *dev != id);
        }
        let x = match self.objs.get_mut(&id) {
            Some(o) => std::mem::take(&mut o.x),
            None => return,
        };
        match x {
            Extra::XdgSurface { surface, .. } => {
                if let Some(s) = self.surface(surface) {
                    s.xdg = None;
                }
            }
            Extra::Toplevel { xdg } | Extra::Popup { xdg } => {
                if let Some(Extra::XdgSurface { role, .. }) = self.objs.get_mut(&xdg).map(|o| &mut o.x) {
                    *role = None;
                }
            }
            Extra::Layer { surface } => {
                if let Some(s) = self.surface(surface) {
                    s.layer = None;
                }
            }
            Extra::Subsurface { surface, parent } => {
                if let Some(s) = self.surface(surface) {
                    s.sub = None;
                }
                if let Some(p) = self.surface(parent) {
                    p.stack.retain(|&s| s != surface);
                }
            }
            Extra::Surface(s) => {
                // Its subsurfaces lose their parent.
                for child in s.stack.iter().filter(|&&c| c != id) {
                    if let Some(c) = self.surface(*child) {
                        c.sub = None;
                    }
                }
                // Input in it ends with it, unsaid: app_server tells no
                // leave of a surface that's gone, and once its delete_id
                // has come, libwayland takes an event naming the id for a
                // fatal error ("unknown object"). Chrome ended at an
                // upgrade on a text input's leave of a surface it had
                // destroyed with the keyboard in it (2026-12-22). A drag
                // over the surface stays noted while the program keeps its
                // data device. The drag's leave names no surface, and the
                // program waits for that leave to end the drag and destroy
                // its offer. The drag keeps 0 for the surface. If it kept
                // the surface's id, a new surface given that id would end
                // the drag when its window moved (`take_out`).
                self.focus.retain(|dev, surface| {
                    if *surface != id {
                        return true;
                    }
                    *surface = 0;
                    self.objs.get(dev).is_some_and(|o| o.live() && o.iface.name == "wl_data_device")
                });
                self.seen.retain(|_, m| !matches!(m.args.get(1), Some(Arg::Object(surface)) if *surface == id));
            }
            _ => {}
        }
    }

    /// The program destroyed an object app_server never had. Answer for it.
    fn forget(&mut self, id: u32, by_client: bool) {
        self.unlink(id);
        self.held.remove(&id);
        self.objs.remove(&id);
        if let Some(x) = self.xlate.as_mut() {
            x.retire(id);
        }
        if id < SERVER_START && by_client && !self.quiet.remove(&id) {
            self.send_down(Msg::new(1, event(ifs::display(), "delete_id"), vec![Arg::Uint(id)]));
        }
    }

    /// `id` can't be made again; tell the program what that means for it.
    fn zombify(&mut self, id: u32) {
        let Some(o) = self.objs.get_mut(&id) else { return };
        if o.zombie {
            return;
        }
        o.zombie = true;
        let iface = o.iface;
        // (On a window's connection, an object every connection has is the
        // program's still: the main connection speaks for it.)
        if self.side.is_some() && split::shared(iface.name) {
            return;
        }
        let popup = match o.x {
            Extra::Popup { xdg } => Some(xdg),
            _ => None,
        };
        let token_pending = matches!(o.x, Extra::Token { done: false });
        let ev = |name: &str, args: Vec<Arg>| Msg::new(id, event(iface, name), args);
        let msg = match iface.name {
            "xdg_popup" => Some(ev("popup_done", vec![])),
            "wl_data_source" | "zwp_primary_selection_source_v1" | "ext_data_control_source_v1" | "zwlr_data_control_source_v1" => Some(ev("cancelled", vec![])),
            "zwp_locked_pointer_v1" => Some(ev("unlocked", vec![])),
            SHORTCUT_INHIBITOR => o.end_inhibition(id),
            // A lease is the old app_server's; tablets, tools and pads come
            // again (announced anew) from the next.
            "wp_drm_lease_v1" => Some(ev("finished", vec![])),
            "zwp_tablet_v2" | "zwp_tablet_tool_v2" | "zwp_tablet_pad_v2" => Some(ev("removed", vec![])),
            "zwp_confined_pointer_v1" => Some(ev("unconfined", vec![])),
            "zxdg_imported_v2" => Some(ev("destroyed", vec![])),
            "xdg_activation_token_v1" if token_pending => Some(ev("done", vec![Arg::Str(Some(Vec::new()))])),
            _ => None,
        };
        if let Some(xdg) = popup {
            self.zombify(xdg);
        }
        if let Some(m) = msg {
            self.send_down(m);
        }
    }

    fn send_up(&mut self, mut msg: Msg) {
        if self.phase != Phase::Live && debug() {
            let o = self.objs.get(&msg.id);
            let (iface, name) = match self.temps.get(&msg.id) {
                Some((i, _)) => (i.name, i.requests.get(msg.op as usize).map_or("?", |d| d.name)),
                None => o.map_or(("?", "?"), |o| (o.iface.name, o.iface.requests.get(msg.op as usize).map_or("?", |d| d.name))),
            };
            eprintln!("olo-wlproxy: replay {iface}@{}.{name} {:?}", msg.id, msg.args);
        }
        // The program's ids for app_server's objects become app_server's.
        if msg.id >= SERVER_START {
            msg.id = self.s_up.get(&msg.id).copied().unwrap_or(msg.id);
        }
        for a in &mut msg.args {
            if let Arg::Object(o) = a
                && *o >= SERVER_START
            {
                *o = self.s_up.get(o).copied().unwrap_or(0);
            }
        }
        // A window's connection: the program's own ids become this
        // app_server's. On the main connection (raw program ids), fill any
        // gap left by ids allocated only on a side, or by a frame callback
        // waiting with a new window's first picture, so libwayland never
        // rejects `n > highest_up + 1`.
        if let Some(x) = self.xlate.as_mut() {
            if !x.outgoing(&mut msg) {
                return;
            }
        } else if self.up.is_some()
            && let Some(n) = msg.new_id()
            && n > 1
            && n < SERVER_START
        {
            if self.split_used || self.outbox.is_some() {
                while self.highest_up + 1 < n {
                    let gap = self.highest_up + 1;
                    self.highest_up = gap;
                    self.temps.insert(gap, (Self::callback_iface(), Temp::Filler));
                    if let Some(up) = &mut self.up {
                        up.send(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(gap)]));
                    }
                }
            }
            self.highest_up = self.highest_up.max(n);
        }
        if let Some(up) = &mut self.up {
            up.send(msg);
        }
    }

    fn send_down(&mut self, msg: Msg) {
        match &mut self.outbox {
            Some(out) => out.push(msg),
            None => self.down.send(msg),
        }
    }

    // ---- from app_server --------------------------------------------------

    pub fn read_server(&mut self) -> Res {
        if self.phase == Phase::Hello {
            let Some(reply) = self.up.as_mut().and_then(|u| u.take_raw(HELLO_LEN)) else { return Ok(()) };
            if &reply[..4] != HELLO {
                return Err("app_server didn't answer our hello".into());
            }
            let pid = i32::from_ne_bytes(reply[8..12].try_into().unwrap());
            if self.old_server != 0 && pid == self.old_server {
                // The old app_server, still on its way out: try again.
                self.up = None;
                self.phase = Phase::Down;
                return Ok(());
            }
            self.server = pid;
            if self.old_server == 0 {
                self.phase = Phase::Live;
                self.down_since = None;
                self.pump();
            } else {
                eprintln!("olo-wlproxy: replaying pid {}'s {} objects on app_server {pid}", self.pid, self.objs.len());
                self.replay_start();
            }
        }
        loop {
            let Some(up) = self.up.as_mut() else { return Ok(()) };
            let Some((id, op, len)) = up.peek()? else { return Ok(()) };
            let body = up.inbuf[8..len].to_vec();
            up.inbuf.drain(..len);
            // A window's connection: app_server's id for one of the
            // program's own objects, back to the program's.
            let id = match self.xlate.as_ref() {
                Some(x) if id > 1 && id < SERVER_START => match x.down(id) {
                    Some(c) => c,
                    None => {
                        // Destroyed by the program, the message already on
                        // its way.
                        let Some((iface, ..)) = self.graveyard.get(&id) else { return Err(format!("event from unknown object {id}")) };
                        let desc = iface.events.get(op as usize).ok_or("bad event")?;
                        decode(id, op, &body, desc.signature, &mut self.up.as_mut().unwrap().infds)?;
                        continue;
                    }
                },
                _ => id,
            };
            // Ours?
            if let Some((iface, kind)) = self.temps.get(&id) {
                let desc = iface.events.get(op as usize).ok_or("bad event")?;
                let msg = decode(id, op, &body, desc.signature, &mut self.up.as_mut().unwrap().infds)?;
                match (desc.name, kind) {
                    ("name", Temp::Output(up)) if !msg.str(0).is_empty() => {
                        self.output_names.insert(*up, msg.str(0).to_vec());
                    }
                    ("done", Temp::OutputNames) => self.replay_objects(),
                    ("done", Temp::Barrier(phase)) => self.barrier(*phase),
                    ("done", Temp::Ids(next)) => self.replay_ids(*next),
                    _ => {}
                }
                continue;
            }
            let (cid, iface, version) = if id >= SERVER_START {
                match self.s_down.get(&id) {
                    Some(c) => {
                        let o = &self.objs[c];
                        (*c, o.iface, o.version)
                    }
                    None => match self.graveyard.get(&id) {
                        Some((i, v, _)) => (0, *i, *v),
                        None => return Err(format!("event from unknown object {id}")),
                    },
                }
            } else {
                match self.objs.get(&id) {
                    Some(o) => (id, o.iface, o.version),
                    None => return Err(format!("event from unknown object {id}")),
                }
            };
            let desc = iface.events.get(op as usize).ok_or_else(|| format!("{}: no event {op}", iface.name))?;
            let mut msg = decode(id, op, &body, desc.signature, &mut self.up.as_mut().unwrap().infds)?;
            // (One taken from this app_server: no longer its to speak of.)
            if cid == 0 || self.objs.get(&cid).is_some_and(|o| o.left) {
                continue;
            }
            msg.id = cid;
            if !self.event(&mut msg, iface, version, desc.name, desc.child_interface) {
                continue;
            }
            if desc.is_destructor {
                if cid >= SERVER_START {
                    self.destroyed(cid);
                } else if let Some(o) = self.objs.get_mut(&cid) {
                    o.destroyed = true;
                }
            }
            self.send_down(msg);
        }
    }

    /// Note what an event changes and make it the program's; false to drop
    /// it.
    fn event(&mut self, msg: &mut Msg, iface: &'static Interface, version: u32, name: &str, child: Option<&'static Interface>) -> bool {
        // Objects app_server makes get ids of the program's.
        for i in 0..msg.args.len() {
            match msg.args[i] {
                Arg::NewId(up) => {
                    let Some(child) = child else { return false };
                    let c = self.server_id(up);
                    self.seq += 1;
                    let mut o = Obj::new(child, version, self.seq);
                    o.unsent = false;
                    if child.name == "wl_buffer" {
                        o.x = Extra::Buffer { recipe: Vec::new(), busy: false, via: None };
                    }
                    self.objs.insert(c, o);
                    self.graveyard.remove(&up);
                    msg.args[i] = Arg::NewId(c);
                }
                Arg::Object(o) if o >= SERVER_START => {
                    msg.args[i] = Arg::Object(self.s_down.get(&o).copied().unwrap_or(0));
                }
                Arg::Object(o) if o > 1 && self.xlate.is_some() => {
                    msg.args[i] = Arg::Object(self.xlate.as_ref().and_then(|x| x.down(o)).unwrap_or(0));
                }
                _ => {}
            }
        }
        if self.side.is_some() && !self.side_event(msg, iface, name) {
            return false;
        }
        match (iface.name, name) {
            ("wl_display", "error") => {
                self.errored = true;
                let iface = self.objs.get(&msg.uint(0)).map_or("?", |o| o.iface.name);
                eprintln!("olo-wlproxy: pid {}: app_server's error on {iface}@{}: {} {}", self.pid, msg.uint(0), msg.uint(1), String::from_utf8_lossy(msg.str(2)));
            }
            ("wl_display", "delete_id") => {
                let mut id = msg.uint(0);
                if id < SERVER_START
                    && let Some(x) = self.xlate.as_mut()
                {
                    // Freed on this app_server: one the program destroyed
                    // (it is told now, if it's ours to tell), or one of
                    // the program's still (a callback that fired).
                    if let Some((.., notify)) = self.graveyard.remove(&id) {
                        x.freed(id);
                        msg.args[0] = Arg::Uint(notify);
                        return notify != 0;
                    }
                    let Some(c) = x.freed(id) else { return false };
                    id = c;
                    msg.args[0] = Arg::Uint(id);
                }
                if let Some((_, kind)) = self.temps.remove(&id) {
                    if matches!(kind, Temp::Gate) {
                        self.gate_done();
                    }
                    return false;
                }
                // (One we took from this app_server ourselves: the program
                // has it still, elsewhere or as a popup it was told is
                // done.)
                if let Some(o) = self.objs.get_mut(&id)
                    && o.left
                {
                    // (But a callback it was told is done: its id is free
                    // for the program now, as after any callback.)
                    let waited = o.destroyed && !o.zombie;
                    if o.zombie {
                        o.left = false;
                    } else {
                        self.objs.remove(&id);
                    }
                    return waited;
                }
                self.objs.remove(&id);
            }
            ("wl_registry", "global") => {
                let (up, version) = (msg.uint(0), msg.uint(2));
                let Some(known) = ifs::global(msg.str(1)) else { return false };
                let version = version.min(known.version);
                if matches!(self.phase, Phase::Globals) {
                    if !self.fresh.iter().any(|f| f.0 == up) {
                        self.fresh.push((up, known, version));
                    }
                    return false;
                }
                let name = match self.globals.iter().find(|g| g.up == Some(up)) {
                    Some(g) => g.name,
                    None => {
                        let name = self.global_name(up);
                        self.globals.push(Global { name, connector: None, iface: known, version, up_version: version, up: Some(up) });
                        name
                    }
                };
                msg.args[0] = Arg::Uint(name);
                msg.args[2] = Arg::Uint(version);
            }
            ("wl_registry", "global_remove") => {
                if matches!(self.phase, Phase::Globals) {
                    self.fresh.retain(|f| f.0 != msg.uint(0));
                    self.output_names.remove(&msg.uint(0));
                    for (_, kind) in self.temps.values_mut() {
                        if matches!(kind, Temp::Output(up) if *up == msg.uint(0)) {
                            *kind = Temp::Other;
                        }
                    }
                    return false;
                }
                let Some(g) = self.globals.iter_mut().find(|g| g.up == Some(msg.uint(0))) else { return false };
                g.up = None;
                msg.args[0] = Arg::Uint(g.name);
            }
            ("wl_buffer", "release") => {
                if let Some(Extra::Buffer { busy, .. }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                    *busy = false;
                }
            }
            ("wl_output", "name") if !msg.str(0).is_empty() => {
                if let Some(name) = self.objs.get(&msg.id).and_then(|o| o.global)
                    && let Some(g) = self.globals.iter_mut().find(|g| g.name == name && g.up.is_some())
                {
                    g.connector = Some(msg.str(0).to_vec());
                }
            }
            // A destroy can cross an enter or leave in flight. Neither
            // event can name a null surface, even on a side connection.
            ("wl_pointer" | "wl_keyboard", "enter" | "leave") if !self.has_surface(msg.uint(1)) => return false,
            // Only the down names a surface. If it crossed a destroy,
            // drop the rest of that finger's events too. Other fingers
            // in the same frame can still belong to a live surface.
            ("wl_touch", _) => {
                let valid = name != "down" || self.has_surface(msg.uint(2));
                let Some(Extra::Touch { contacts, frame }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) else { return false };
                let send = match name {
                    "down" => valid && contacts.insert(msg.int(3)),
                    "shape" | "orientation" => contacts.contains(&msg.int(0)),
                    "motion" => contacts.contains(&msg.int(1)),
                    "up" => contacts.remove(&msg.int(2)),
                    "frame" => return std::mem::take(frame),
                    "cancel" => {
                        let had = !contacts.is_empty();
                        contacts.clear();
                        *frame = false;
                        return had;
                    }
                    _ => false,
                };
                *frame |= send;
                return send;
            }
            // Nothing is noted for a device the program has released.
            // app_server sent these before it heard of the release, and
            // `unlink` forgot the device's input when it went.
            ("wl_pointer" | "wl_keyboard" | "zwp_text_input_v3" | "wl_data_device", "enter") | ("wl_keyboard", "keymap" | "repeat_info" | "modifiers")
                if !self.objs.get(&msg.id).is_some_and(Obj::live) => {}
            ("wl_pointer" | "wl_keyboard", "enter") => {
                self.focus.insert(msg.id, msg.uint(1));
                self.note_seen(msg);
            }
            ("wl_keyboard", "keymap" | "repeat_info" | "modifiers") => self.note_seen(msg),
            ("zwp_text_input_v3", "enter") => {
                self.note_focus(msg.id, msg.uint(0));
            }
            // A drag is noted even over a surface the program has
            // destroyed, with 0 for the surface (as in `unlink`). The
            // program still has the drag's offer, and the leave that ends
            // the drag names no surface.
            ("wl_data_device", "enter") => {
                let surface = msg.uint(1);
                self.focus.insert(msg.id, if self.has_surface(surface) { surface } else { 0 });
            }
            ("wl_pointer" | "wl_keyboard" | "zwp_text_input_v3" | "wl_data_device", "leave") | ("wl_data_device", "drop") => {
                self.focus.remove(&msg.id);
                if matches!(iface.name, "wl_pointer" | "wl_keyboard") {
                    let enter = event(iface, "enter");
                    self.seen.remove(&(msg.id, enter));
                }
            }
            ("xdg_toplevel", "configure") => {
                if let Some(Extra::Toplevel { xdg }) = self.objs.get(&msg.id).map(|o| &o.x)
                    && let Some(Arg::Array(bytes)) = msg.args.get(2)
                {
                    let (mut is_fs, mut is_max) = (false, false);
                    for chunk in bytes.as_chunks::<4>().0 {
                        match u32::from_ne_bytes(*chunk) {
                            1 => is_max = true,
                            2 => is_fs = true,
                            _ => {}
                        }
                    }
                    self.pending_toplevel_states.insert(*xdg, (msg.id, is_fs, is_max));
                }
            }
            ("xdg_surface", "configure") | ("zwlr_layer_surface_v1", "configure") => {
                let key = (msg.id, msg.uint(0));
                let pending_tl = self.pending_toplevel_states.remove(&msg.id);
                if self.phase == Phase::Configure {
                    // Acknowledged now, so the contents can follow; the
                    // program's own acknowledgement is dropped.
                    let ack = Msg::new(msg.id, request(iface, "ack_configure"), vec![Arg::Uint(key.1)]);
                    self.send_up(ack);
                    self.acked.insert(key);
                } else {
                    self.sent_configures.insert(key);
                    if let Some((tl_id, is_fs, is_max)) = pending_tl {
                        self.state_seq += 1;
                        self.sent_toplevel_states.insert(key, (tl_id, is_fs, is_max, self.state_seq));
                    }
                }
            }
            ("xdg_activation_token_v1", "done") => {
                if let Some(Extra::Token { done }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                    *done = true;
                }
            }
            (SHORTCUT_INHIBITOR, "active" | "inactive") => {
                if let Some(Extra::ShortcutInhibitor { active, .. }) = self.objs.get_mut(&msg.id).map(|o| &mut o.x) {
                    *active = name == "active";
                }
            }
            ("wl_seat", "capabilities") => self.seat_capabilities(msg.id, msg.uint(0)),
            ("wp_fractional_scale_v1", "preferred_scale") if self.surface_gone(msg.id) => return false,
            ("wp_fractional_scale_v1", "preferred_scale") if let Some(surface) = self.idle_surface_of(msg.id) => {
                if let Ok(m) = msg.dup() {
                    self.held.insert(msg.id, (surface, m));
                }
                return false;
            }
            ("wp_fractional_scale_v1", "preferred_scale") | ("wl_surface", "preferred_buffer_scale" | "preferred_buffer_transform") => return !self.told_again(msg),
            _ => {}
        }
        true
    }

    /// If app_server goes away, `lost` tells the text input it left
    /// the surface, provided the program still has it.
    fn note_focus(&mut self, dev: u32, surface: u32) {
        if self.has_surface(surface) {
            self.focus.insert(dev, surface);
        } else {
            self.focus.remove(&dev);
        }
    }

    /// Whether the program still has surface `id`: an event can name one
    /// it has destroyed, sent while the destroy was on its way.
    fn has_surface(&self, id: u32) -> bool {
        self.objs.get(&id).is_some_and(|o| o.live() && o.iface.name == "wl_surface")
    }

    fn note_seen(&mut self, msg: &Msg) {
        if let Ok(copy) = msg.dup() {
            self.seen.insert((msg.id, msg.op), copy);
        }
    }

    /// The surface an object was made for (a fractional scale's) is gone
    /// for the program: destroyed, its destroy waiting to be passed on, or
    /// its id another's since. GTK destroys a removed tablet's cursor
    /// surface and frees what it had for it but keeps the surface's
    /// wp_fractional_scale_v1; app_server tells a fractional scale its
    /// scale as it's made, so the one made again at a restart was told
    /// after GTK had freed it, and Chrome crashed (2026-11-05).
    fn surface_gone(&self, id: u32) -> bool {
        let Some(o) = self.objs.get(&id) else { return true };
        let Some(surface) = o.create.as_ref().map(|c| c.uint(1)) else { return false };
        let gone = match self.objs.get(&surface) {
            Some(s) => s.destroyed || s.zombie || s.seq > o.seq,
            None => true,
        };
        gone || self.queue.iter().any(|m| m.id == surface && self.objs.get(&surface).is_some_and(|s| s.iface.requests.get(m.op as usize).is_some_and(|d| d.is_destructor)))
    }

    /// The surface of fractional scale `id` while it's shown nowhere: no
    /// role (not a window, layer, subsurface), never committed, never a
    /// cursor or drag icon. Its scale waits until it is (`release_held`):
    /// GTK makes a cursor surface and its fractional scale for each tablet
    /// as it's announced and keeps the fractional scale when the tablet
    /// goes, freeing what its events land on; at a restart Chrome's GTK
    /// (25 s in a call to the accessibility bus) sent the fractional
    /// scale's making after it had been told the tablet went, read the new
    /// app_server's answer after freeing the tablet, and crashed.
    fn idle_surface_of(&self, id: u32) -> Option<u32> {
        let surface = self.objs.get(&id)?.create.as_ref()?.uint(1);
        match self.objs.get(&surface).map(|o| &o.x) {
            Some(Extra::Surface(s)) if !s.committed && s.xdg.is_none() && s.layer.is_none() && s.sub.is_none() && !s.shown => Some(surface),
            _ => None,
        }
    }

    /// `surface` is shown now (committed, given a role, a cursor or a drag
    /// icon): the scale held for it is the program's.
    fn release_held(&mut self, surface: u32) {
        if let Some(Extra::Surface(s)) = self.objs.get_mut(&surface).map(|o| &mut o.x) {
            s.shown = true;
        }
        let ids: Vec<u32> = self.held.iter().filter(|(_, (s, _))| *s == surface).map(|(id, _)| *id).collect();
        for id in ids {
            let Some((_, msg)) = self.held.remove(&id) else { continue };
            if self.surface_gone(id) || self.told_again(&msg) {
                continue;
            }
            self.send_down(msg);
        }
    }

    /// The surface a request shows (commits, gives a role, makes a cursor
    /// or drag icon), if any.
    fn shows(iface: &str, name: &str, msg: &Msg) -> Option<u32> {
        let at = match (iface, name) {
            ("wl_surface", "commit") => return Some(msg.id),
            ("wl_pointer" | "zwp_tablet_tool_v2", "set_cursor") => 1,
            ("wl_data_device", "start_drag") => 2,
            ("xdg_wm_base", "get_xdg_surface") | ("zwlr_layer_shell_v1", "get_layer_surface") | ("wl_subcompositor", "get_subsurface") => 1,
            _ => return None,
        };
        Some(msg.uint(at)).filter(|&s| s != 0)
    }

    /// A surface's scale as the program was last told it (a replayed
    /// object's first event, the scale unchanged across the restart): not
    /// said again. GTK leaks a removed tablet's cursor surface's
    /// wp_fractional_scale_v1, its data freed with the tablet; told at the
    /// loss that the tablet was removed, Chrome's GTK read that and the
    /// replayed object's preferred_scale together and crashed on the second
    /// (2026-11-04 and -05). A compositor never repeats it unasked.
    fn told_again(&mut self, msg: &Msg) -> bool {
        let value = msg.uint(0);
        let again = self.told.insert((msg.id, msg.op), value) == Some(value);
        if debug() {
            let surface = self.objs.get(&msg.id).and_then(|o| o.create.as_ref()).map(|c| c.uint(1));
            eprintln!(
                "olo-wlproxy: pid {}: {}@{}.{} {value} (surface {surface:?}, phase {:?}): {}",
                self.pid,
                self.objs.get(&msg.id).map_or("?", |o| o.iface.name),
                msg.id,
                msg.op,
                self.phase,
                if again { "said before, dropped" } else { "passed on" }
            );
        }
        again
    }

    /// The program's id for a new object of app_server's: the same, unless
    /// the program still has that id (from an app_server before).
    fn server_id(&mut self, up: u32) -> u32 {
        let free = |c: &Client, id: u32| !c.objs.contains_key(&id) && !c.s_up.contains_key(&id);
        // (A window's connection takes the program's ids for its
        // app_server's objects from a range of its own: the program's
        // other connections give theirs from the bottom.)
        let id = match &self.side {
            Some(side) => (side.server_ids()..).find(|&id| free(self, id)).unwrap(),
            None if free(self, up) => up,
            None => (SERVER_START..).find(|&id| free(self, id)).unwrap(),
        };
        self.s_up.insert(id, up);
        self.s_down.insert(up, id);
        id
    }

    fn global_name(&self, up: u32) -> u32 {
        if self.globals.iter().all(|g| g.name != up) { up } else { self.globals.iter().map(|g| g.name).max().unwrap_or(0) + 1 }
    }

    // ---- app_server went away ---------------------------------------------

    /// The connection to app_server ended. True if the program can wait
    /// for the next app_server; false if it must end too.
    pub fn lost(&mut self) -> bool {
        self.up = None;
        self.reconnect = None;
        if self.errored {
            return false;
        }
        if self.phase == Phase::Down {
            return true;
        }
        let replaying = self.phase != Phase::Live;
        // Dropped halfway through a replay, by the app_server that was
        // taking it: that one isn't on its way out, so the next try may
        // find it again. One that keeps dropping us gets no more time
        // than one that stays away.
        let halfway = matches!(self.phase, Phase::Globals | Phase::Configure);
        if !halfway || self.dropped_by != self.server {
            self.down_since = Some(Instant::now());
        }
        self.dropped_by = if halfway { self.server } else { 0 };
        self.phase = Phase::Down;
        self.last_try = Some(Instant::now());
        if halfway {
            // (Any but 0: replayed there, not passed through.)
            self.old_server = -1;
        } else if self.server != 0 {
            self.old_server = self.server;
        }
        self.temps.clear();
        self.acked.clear();
        self.sent_configures.clear();
        self.pending_toplevel_states.clear();
        self.sent_toplevel_states.clear();
        // (A window's connection: the ids it owed the program the end of
        // are free with the app_server that held them.)
        let owed: Vec<u32> = self.graveyard.values().map(|g| g.2).filter(|&n| n != 0).collect();
        for id in owed {
            self.send_down(Msg::new(1, event(ifs::display(), "delete_id"), vec![Arg::Uint(id)]));
        }
        self.graveyard.clear();
        self.s_up.clear();
        self.s_down.clear();
        self.fresh.clear();
        self.output_names.clear();
        self.highest_up = 1;
        if let Some(x) = self.xlate.as_mut() {
            x.reset();
        }
        // What was taken from this app_server went with it (free ids of
        // callbacks/feedback still waiting for that app_server's delete_id).
        self.gates = 0;
        let left_waited: Vec<u32> = self.objs.iter().filter(|(_, o)| o.left && o.destroyed && !o.zombie).map(|(id, _)| *id).collect();
        for id in left_waited {
            self.send_down(Msg::new(1, event(ifs::display(), "delete_id"), vec![Arg::Uint(id)]));
        }
        self.objs.retain(|_, o| !o.left || o.zombie);
        for o in self.objs.values_mut() {
            o.left = false;
            o.waiting = None;
            if let Extra::Touch { contacts, frame } = &mut o.x {
                contacts.clear();
                *frame = false;
            }
        }
        if replaying {
            // The program already heard what ended on the old screen.
            // The new one can grant the keyboard before replay finishes.
            let ended: Vec<_> = self.objs.iter_mut().filter_map(|(&id, o)| o.end_inhibition(id)).collect();
            for msg in ended {
                self.send_down(msg);
            }
            return true;
        }
        // Input leaves, and what was said of it was that app_server's.
        self.seen.clear();
        let focus: Vec<(u32, u32)> = self.focus.drain().collect();
        for (dev, surface) in focus {
            let Some(o) = self.objs.get(&dev) else { continue };
            let (iface, version) = (o.iface, o.version);
            match iface.name {
                "wl_pointer" => {
                    self.send_down(Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(surface)]));
                    if version >= 5 {
                        self.send_down(Msg::new(dev, event(iface, "frame"), vec![]));
                    }
                }
                "wl_keyboard" => self.send_down(Msg::new(dev, event(iface, "leave"), vec![Arg::Uint(0), Arg::Object(surface)])),
                "zwp_text_input_v3" => self.send_down(Msg::new(dev, event(iface, "leave"), vec![Arg::Object(surface)])),
                "wl_data_device" => self.send_down(Msg::new(dev, event(iface, "leave"), vec![])),
                _ => {}
            }
        }
        let current: HashSet<BufferId> = self
            .objs
            .values()
            .filter_map(|o| match &o.x {
                Extra::Surface(s) if !o.zombie && !o.destroyed => s.current.buffer(),
                _ => None,
            })
            .collect();
        let time = self.started.elapsed().as_millis() as u32;
        let mut ids: Vec<u32> = self.objs.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let Some(o) = self.objs.get_mut(&id) else { continue };
            if o.unsent || o.zombie {
                continue;
            }
            let iface = o.iface;
            let display = ifs::display();
            if o.destroyed {
                // app_server would have freed the id.
                self.objs.remove(&id);
                self.send_down(Msg::new(1, event(display, "delete_id"), vec![Arg::Uint(id)]));
                continue;
            }
            match iface.name {
                "wl_callback" => {
                    self.objs.remove(&id);
                    self.send_down(Msg::new(id, event(iface, "done"), vec![Arg::Uint(time)]));
                    self.send_down(Msg::new(1, event(display, "delete_id"), vec![Arg::Uint(id)]));
                }
                "wp_presentation_feedback" => {
                    self.objs.remove(&id);
                    self.send_down(Msg::new(id, event(iface, "discarded"), vec![]));
                    self.send_down(Msg::new(1, event(display, "delete_id"), vec![Arg::Uint(id)]));
                }
                "wl_buffer" => {
                    let Extra::Buffer { busy, .. } = &mut o.x else { continue };
                    if *busy && !current.contains(&BufferId { id, seq: o.seq }) {
                        *busy = false;
                        self.send_down(Msg::new(id, event(iface, "release"), vec![]));
                    }
                    if id >= SERVER_START {
                        self.zombify(id);
                    }
                }
                "xdg_popup"
                | "xdg_positioner"
                | "wl_data_source"
                | "zwp_primary_selection_source_v1"
                | "ext_data_control_source_v1"
                | "zwlr_data_control_source_v1"
                | "zwp_locked_pointer_v1"
                | "zwp_confined_pointer_v1"
                | "zxdg_exported_v2"
                | "zxdg_imported_v2"
                | "xdg_activation_token_v1"
                | "wp_drm_lease_v1"
                | "wp_drm_lease_request_v1" => self.zombify(id),
                // The keyboard was the program's own only with that
                // app_server. The next one says `active` if it is again,
                // and nothing at all where the person refuses.
                SHORTCUT_INHIBITOR => {
                    if let Some(msg) = o.end_inhibition(id) {
                        self.send_down(msg);
                    }
                }
                _ if id >= SERVER_START => self.zombify(id),
                _ => {}
            }
        }
        true
    }

    // ---- replaying on a new app_server ------------------------------------

    fn temp(&mut self, iface: &'static Interface, kind: Temp) -> u32 {
        let id = self.next_temp;
        self.next_temp += 1;
        self.temps.insert(id, (iface, kind));
        id
    }

    fn callback_iface() -> &'static Interface {
        ifs::display().requests[0].child_interface.unwrap()
    }

    fn barrier_now(&mut self, phase: Phase) {
        let id = self.temp(Self::callback_iface(), Temp::Barrier(phase));
        self.send_up(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(id)]));
    }

    fn replay_start(&mut self) {
        // Every id the program has used is made and freed, so the ids it
        // holds can be made again in any order (libwayland takes a new id
        // only up to one past the highest yet).
        // (A window's connection has ids of its own there, given from the
        // bottom as they are needed.)
        self.phase = Phase::Globals;
        self.fresh.clear();
        if self.xlate.is_none() {
            self.next_temp = self.max_id + 1;
            self.replay_ids(2);
        } else {
            self.replay_registries();
        }
    }

    /// Make and free the program's ids from `from` on, a portion at a
    /// time. app_server answers each id, and ends a connection whose
    /// answers it can't get rid of. A program that had been open for days
    /// had used so many that, sent at once, they ended it while we were
    /// busy with another program's replay (Warp, 2027-01-01).
    fn replay_ids(&mut self, from: u32) {
        let end = self.next_temp;
        let next = end.min(from + IDS_AT_ONCE);
        for id in from..next {
            let kind = if id + 1 == next && next < end { Temp::Ids(next) } else { Temp::Filler };
            self.temps.insert(id, (Self::callback_iface(), kind));
            self.send_up(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(id)]));
        }
        if next == end {
            self.replay_registries();
        }
    }

    fn replay_registries(&mut self) {
        for id in self.registries() {
            self.send_up(Msg::new(1, request(ifs::display(), "get_registry"), vec![Arg::NewId(id)]));
        }
        self.barrier_now(Phase::Globals);
    }

    fn barrier(&mut self, phase: Phase) {
        match phase {
            Phase::Globals if self.probe_outputs() => {}
            Phase::Globals => self.replay_objects(),
            Phase::Configure => self.replay_contents(),
            _ => {}
        }
    }

    fn registries(&self) -> Vec<u32> {
        self.objs.iter().filter(|(_, o)| o.iface.name == "wl_registry" && o.live()).map(|(id, _)| *id).collect()
    }

    /// The registry gives us only numbers. Ask for connector names
    /// before restoring bindings if the program knew any on this display.
    /// A program using older wl_output versions needs no extra round trip.
    fn probe_outputs(&mut self) -> bool {
        if self.side.is_some() || !self.globals.iter().any(|g| g.up.is_some() && g.connector.is_some()) {
            return false;
        }
        let Some(registry) = self.registries().into_iter().next() else { return false };
        let bind = request(self.objs[&registry].iface, "bind");
        let outputs: Vec<_> = self.fresh.iter().copied().filter(|(_, iface, version)| iface.name == "wl_output" && *version >= 4).collect();
        if outputs.is_empty() {
            return false;
        }
        for (up, iface, _) in outputs {
            let id = self.temp(iface, Temp::Output(up));
            self.send_up(Msg::new(registry, bind, vec![Arg::Uint(up), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(id)]));
            self.send_up(Msg::new(id, request(iface, "release"), vec![]));
        }
        let id = self.temp(Self::callback_iface(), Temp::OutputNames);
        self.send_up(Msg::new(1, request(ifs::display(), "sync"), vec![Arg::NewId(id)]));
        true
    }

    /// Match the new app_server's globals to the ones the program knows,
    /// report any that came or went, and make every object again.
    fn replay_objects(&mut self) {
        let mut fresh = std::mem::take(&mut self.fresh);
        fresh.sort_by_key(|f| f.0);
        // Match surviving globals in their previous upstream order (not client
        // name order, which can invert after a hotplug + restart when a new
        // monitor reuses a lower client name than a surviving one).
        // A side keeps the names the main connection advertised at the
        // split. Match what its last screen lacked after the survivors.
        let mut olds: Vec<usize> = (0..self.globals.len()).filter(|&i| self.side.is_some() || self.globals[i].up.is_some()).collect();
        olds.sort_by_key(|&i| (self.globals[i].up.is_none(), self.globals[i].up, self.globals[i].name));
        // Reserve each named output for its connector before matching
        // unnamed ones in order. Duplicate names on either side are
        // ambiguous. Retire them and let the program bind fresh globals.
        let names = std::mem::take(&mut self.output_names);
        let mut displays = HashMap::new();
        for (&up, name) in &names {
            let mut old = olds.iter().copied().filter(|&i| self.globals[i].connector.as_ref() == Some(name));
            if names.values().filter(|n| *n == name).count() > 1 {
                displays.insert(up, None);
            } else if let Some(i) = old.next() {
                displays.insert(up, old.next().is_none().then_some(i));
            }
        }
        for g in &mut self.globals {
            g.up = None;
        }
        let registries = self.registries();
        let mut added = Vec::new();
        for &(up, iface, version) in &fresh {
            // Only reuse an existing client global when the replacement
            // advertises at least the previously advertised version; on a
            // downgrade, retire the old global via `global_remove` and
            // announce a fresh name at the lower version so the client
            // discovers the supported version.
            match olds.iter().position(|&i| {
                let g = &self.globals[i];
                std::ptr::eq(g.iface, iface) && version >= g.version && displays.get(&up).map_or(g.connector.is_none(), |matched| *matched == Some(i))
            }) {
                Some(at) => {
                    let i = olds.remove(at);
                    self.globals[i].up = Some(up);
                    self.globals[i].up_version = version;
                    if self.side.is_none() {
                        self.globals[i].version = version;
                    }
                }
                None => added.push((up, iface, version)),
            }
        }
        let reg = ifs::display().requests[1].child_interface.unwrap();
        // (A window's connection: the program's globals are its main
        // connection's; what this app_server lacks of them, the window
        // does without, and what it has besides is not the program's.)
        if self.side.is_some() {
            self.fresh = fresh;
            self.match_shared_globals();
            olds.clear();
            added.clear();
        }
        for i in olds {
            let name = self.globals[i].name;
            for &r in &registries {
                self.send_down(Msg::new(r, event(reg, "global_remove"), vec![Arg::Uint(name)]));
            }
        }
        for (up, iface, version) in added {
            let name = self.global_name(up);
            self.globals.push(Global { name, connector: None, iface, version, up_version: version, up: Some(up) });
            for &r in &registries {
                self.send_down(Msg::new(r, event(reg, "global"), vec![Arg::Uint(name), Arg::Str(Some(iface.name.as_bytes().to_vec())), Arg::Uint(version)]));
            }
        }

        // A surface the program destroyed while app_server was away (the
        // request waiting, `queue`) isn't made again, nor what was made
        // from it: told its tablet was removed at the loss (`lost`), GTK
        // destroys the tablet's cursor surface and frees what it had for
        // it, but never destroys the surface's wp_fractional_scale_v1; made
        // again, its first preferred_scale ran GTK on freed memory (Chrome
        // and xdg-desktop-portal-gnome crashed at an upgrade, 2026-11-04).
        // The destroy, when it's passed on, finds a zombie and is answered
        // here (`request`).
        let dying: Vec<u32> = self
            .queue
            .iter()
            .filter(|m| self.objs.get(&m.id).is_some_and(|o| o.iface.name == "wl_surface" && o.iface.requests.get(m.op as usize).is_some_and(|d| d.is_destructor)))
            .map(|m| m.id)
            .collect();
        for id in dying {
            if let Some(o) = self.objs.get_mut(&id) {
                o.zombie = true;
            }
        }
        let mut order: Vec<(u64, u32)> = self.objs.iter().filter(|(id, o)| **id > 1 && **id < SERVER_START && o.live() && o.iface.name != "wl_registry").map(|(id, o)| (o.seq, *id)).collect();
        order.sort_unstable();
        for &(_, id) in &order {
            if self.objs.get(&id).is_some_and(|o| o.iface.name == "wl_surface") {
                self.dodge_surface_id();
            }
            self.replay_create(id);
        }
        for &(_, id) in &order {
            self.replay_setters(id);
        }
        // Each window's role, committed without contents for its configure.
        let roles: Vec<u32> = order
            .iter()
            .filter(|(_, id)| {
                let o = &self.objs[id];
                match &o.x {
                    Extra::Surface(s) if !o.zombie => s.layer.is_some_and(|l| !self.is_zombie(l)) || s.xdg.and_then(|x| self.role(x)).is_some_and(|r| self.objs[&r].iface.name == "xdg_toplevel"),
                    _ => false,
                }
            })
            .map(|(_, id)| *id)
            .collect();
        for id in roles {
            let iface = self.objs[&id].iface;
            self.send_up(Msg::new(id, request(iface, "commit"), vec![]));
        }
        self.phase = Phase::Configure;
        self.barrier_now(Phase::Configure);
    }

    /// What an object made again was set to: the setters that still
    /// hold, a region's rectangles, the planes of buffer parameters not
    /// yet used.
    fn replay_setters(&mut self, id: u32) {
        let Some(o) = self.objs.get(&id) else { return };
        if o.zombie || o.waiting.is_some() {
            return;
        }
        // (A setter sent on another object, a toplevel's tag on the tag
        // manager, only while that object is the one it was sent on and is
        // made again.)
        let mut msgs: Vec<(Msg, Option<u64>)> = o
            .slots
            .iter()
            .filter(|(_, m, obj_seq, _)| m.id == id || self.objs.get(&m.id).is_some_and(|by| by.live() && by.seq <= *obj_seq))
            .filter_map(|(_, m, obj_seq, _)| m.dup().ok().map(|m| (m, Some(*obj_seq))))
            .collect();
        match &o.x {
            Extra::Params { adds, used: false } => msgs.extend(adds.iter().filter_map(|m| m.dup().ok().map(|m| (m, None)))),
            Extra::Region(rects) => {
                for &(add, [x, y, w, h]) in rects {
                    let op = request(o.iface, if add { "add" } else { "subtract" });
                    msgs.push((Msg::new(id, op, vec![Arg::Int(x), Arg::Int(y), Arg::Int(w), Arg::Int(h)]), None));
                }
            }
            _ => {}
        }
        for (m, made) in msgs {
            self.replay_msg(m, made);
        }
    }

    /// A wl_touch's seat, if it's still the one the touch was made from
    /// (a touch from a seat since destroyed is made from a temporary one,
    /// as other objects are).
    fn touch_seat(&self, id: u32) -> Option<u32> {
        let o = self.objs.get(&id)?;
        let parent = o.parent.as_ref()?;
        let seat = self.objs.get(&parent.id)?;
        (o.iface.name == "wl_touch" && parent.iface.name == "wl_seat" && seat.live() && seat.seq == parent.seq).then_some(parent.id)
    }

    /// The new app_server's `seat` says what it has: the touches waiting
    /// for it are made again if it has touch.
    fn seat_capabilities(&mut self, seat: u32, caps: u32) {
        const TOUCH: u32 = 4;
        if caps & TOUCH == 0 {
            return;
        }
        let now: Vec<_> = self.objs.iter().filter_map(|(&id, o)| (o.waiting == Some(Waiting::Touch(seat)) && !o.destroyed && !o.zombie && self.touch_seat(id) == Some(seat)).then_some(id)).collect();
        for id in now {
            let o = self.objs.get_mut(&id).unwrap();
            let Some(create) = o.create.as_ref().and_then(|m| m.dup().ok()) else { continue };
            o.waiting = None;
            if debug() {
                eprintln!("olo-wlproxy: pid {}: wl_touch@{id} made again (its seat has touch now)", self.pid);
            }
            self.send_up(create);
        }
    }

    /// The live role (toplevel or popup) of an xdg_surface.
    fn role(&self, xdg: u32) -> Option<u32> {
        match self.objs.get(&xdg) {
            Some(o) if !o.zombie => match o.x {
                Extra::XdgSurface { role: Some(r), .. } if !self.is_zombie(r) => Some(r),
                _ => None,
            },
            _ => None,
        }
    }

    /// A side can lack the seat version or shortcut manager advertised
    /// on the main connection. Keep the bind and its children. A child
    /// can outlive either binding and need a temporary one on replay.
    fn defer_input(&mut self, id: u32) -> bool {
        if self.side.is_none() {
            return false;
        }
        let Some(o) = self.objs.get(&id) else { return false };
        let missing = |p: Parent| {
            matches!(p.iface.name, "wl_seat" | SHORTCUT_MANAGER)
                && !self.globals.iter().any(|g| Some(g.name) == p.global && g.iface.name == p.iface.name && g.up.is_some() && g.up_version >= p.version)
        };
        // Removing a global does not retire its existing bindings.
        let unavailable = |p: Parent| match self.objs.get(&p.id) {
            Some(bound) if bound.seq == p.seq && !bound.destroyed && !bound.zombie && !bound.left => bound.waiting.is_some(),
            _ => missing(p),
        };
        let wait = missing(o.binding(id))
            || o.parent.is_some_and(unavailable)
            || match o.x {
                Extra::ShortcutInhibitor { seat, .. } | Extra::PointerShape { seat } => unavailable(seat),
                _ => o.create.as_ref().is_some_and(|m| m.args.iter().any(|arg| matches!(arg, Arg::Object(n) if self.objs.get(n).is_some_and(|a| a.seq < o.seq && a.waiting.is_some())))),
            };
        if wait {
            self.objs.get_mut(&id).unwrap().waiting = Some(Waiting::Input);
        }
        wait
    }

    fn resume_inputs(&mut self) {
        let mut order: Vec<_> = self.objs.iter().filter_map(|(&id, o)| (o.waiting == Some(Waiting::Input) && !o.destroyed && !o.zombie && !o.left).then_some((o.seq, id))).collect();
        order.sort_unstable();
        for (_, id) in order {
            self.objs.get_mut(&id).unwrap().waiting = None;
            self.replay_create(id);
            self.replay_setters(id);
        }
    }

    /// Make one object again (or give up on it).
    fn replay_create(&mut self, id: u32) {
        if self.defer_input(id) {
            return;
        }
        // A new app_server can take seconds to find its touch screen.
        // Asking for touch before then ends the program's connection.
        if let Some(seat) = self.touch_seat(id) {
            self.objs.get_mut(&id).unwrap().waiting = Some(Waiting::Touch(seat));
            return;
        }
        let o = &self.objs[&id];
        let (mut recipe, parent): (Vec<Msg>, Option<Parent>) = match (&o.x, &o.create) {
            (Extra::Buffer { recipe, via, .. }, _) if !recipe.is_empty() => (recipe.iter().filter_map(|m| m.dup().ok()).collect(), via.or(o.parent)),
            (_, Some(create)) => (create.dup().into_iter().collect(), o.parent),
            _ => (Vec::new(), None),
        };
        let (Some(parent), false) = (parent, recipe.is_empty()) else {
            self.zombify(id);
            return;
        };
        let first_temp = self.next_temp;
        let mut temps = Vec::new();
        if recipe.iter().any(|m| m.args.iter().any(|a| matches!(a, Arg::NewId(TEMP)))) {
            temps.push(self.next_temp);
            self.next_temp += 1;
        }
        for m in &mut recipe {
            if m.id == TEMP {
                m.id = temps[0];
            }
            for a in &mut m.args {
                if let Arg::NewId(n) | Arg::Object(n) = a
                    && *n == TEMP
                {
                    *n = temps[0];
                }
            }
        }
        // A shape device survives its original wl_pointer. Rebuild it
        // using a temporary pointer of the same seat if the old id is gone.
        let shape_seat = match self.objs[&id].x {
            Extra::PointerShape { seat } if self.objs.get(&recipe[0].uint(1)).is_none_or(|p| !p.live() || p.seq > self.objs[&id].seq) => Some(seat),
            _ => None,
        };
        let mut before = Vec::new();
        let mut after = Vec::new();
        let Some(target) = self.replay_parent(parent, &mut before, &mut after, &mut temps) else {
            return self.abandon_recipe(id, first_temp);
        };
        if recipe[0].id == parent.id {
            recipe[0].id = target;
        }
        if let Some(&t) = temps.first()
            && recipe[0].new_id() == Some(t)
            && let Some(iface) = parent.iface.requests.get(recipe[0].op as usize).and_then(|d| d.child_interface)
        {
            // The recipe's pool or params, freed by its last step.
            self.temps.insert(t, (iface, Temp::Other));
        }
        if let Extra::ShortcutInhibitor { seat, .. } = self.objs[&id].x {
            let Some(seat_id) = self.replay_parent(seat, &mut before, &mut after, &mut temps) else {
                return self.abandon_recipe(id, first_temp);
            };
            recipe[0].args[2] = Arg::Object(seat_id);
        }
        if let Some(seat) = shape_seat {
            let Some(seat_id) = self.replay_parent(seat, &mut before, &mut after, &mut temps) else {
                return self.abandon_recipe(id, first_temp);
            };
            let get = request(seat.iface, "get_pointer");
            let iface = seat.iface.requests[get as usize].child_interface.unwrap();
            let pointer = self.temp(iface, Temp::Other);
            temps.push(pointer);
            before.push(Msg::new(seat_id, get, vec![Arg::NewId(pointer)]));
            recipe[0].args[1] = Arg::Object(pointer);
            after.insert(0, Msg::new(pointer, request(iface, "release"), vec![]));
        }
        // Check every step before sending any.
        let made = self.objs[&id].seq;
        let mut out = Vec::new();
        for m in before.into_iter().chain(recipe).chain(after) {
            match self.prepare(m, &temps, Some(made)) {
                Some(m) => out.push(m),
                None => return self.abandon_recipe(id, first_temp),
            }
        }
        for m in out {
            self.send_up(m);
        }
    }

    /// No request in this recipe went upstream. Return its reserved ids
    /// so the next object sent to libwayland does not leave a gap.
    fn abandon_recipe(&mut self, id: u32, first_temp: u32) {
        for t in first_temp..self.next_temp {
            self.temps.remove(&t);
        }
        self.next_temp = first_temp;
        self.zombify(id);
    }

    /// The original binding if it still exists, otherwise a temporary
    /// binding of the same global for the duration of this recipe.
    fn replay_parent(&mut self, parent: Parent, before: &mut Vec<Msg>, after: &mut Vec<Msg>, temps: &mut Vec<u32>) -> Option<u32> {
        if parent.iface.name == "wl_registry" {
            return self.registries().into_iter().next();
        }
        if self.objs.get(&parent.id).is_some_and(|p| p.live() && p.seq == parent.seq) {
            return Some(parent.id);
        }
        let g = parent.global?;
        let r = self.registries().into_iter().next()?;
        let destroy = parent.iface.requests.iter().position(|d| d.is_destructor && d.signature.is_empty() && d.since <= parent.version)?;
        let t = self.temp(parent.iface, Temp::Other);
        temps.push(t);
        before.push(Msg::new(r, request(self.objs[&r].iface, "bind"), vec![Arg::Uint(g), Arg::Str(Some(parent.iface.name.as_bytes().to_vec())), Arg::Uint(parent.version), Arg::NewId(t)]));
        after.push(Msg::new(t, destroy as u16, vec![]));
        Some(t)
    }

    /// A recorded request made fit for the new app_server: globals renamed,
    /// gone objects left out (`None` if it can't be sent). `made`: when
    /// the object it makes was made; an object it names that was made
    /// after that has the id of one that's gone (a fractional scale or
    /// viewport the program never destroyed names its destroyed surface,
    /// whose id went to something else).
    fn prepare(&self, mut m: Msg, temps: &[u32], made: Option<u64>) -> Option<Msg> {
        let ours = |id: u32| temps.contains(&id);
        let gone = |id: u32| self.is_zombie(id) || self.objs.get(&id).is_some_and(|o| o.waiting.is_some() || made.is_some_and(|made| o.seq > made));
        if !ours(m.id) && self.is_zombie(m.id) {
            return None;
        }
        let iface = if ours(m.id) { self.temps.get(&m.id).map(|t| t.0) } else { Some(self.objs[&m.id].iface) };
        if let Some(iface) = iface {
            if iface.name == "wl_registry" {
                let g = self.globals.iter().find(|g| g.name == m.uint(0))?;
                if g.iface.name.as_bytes() != m.str(1) || m.uint(2) > g.up_version {
                    return None;
                }
                m.args[0] = Arg::Uint(g.up?);
            }
            let desc = iface.requests.get(m.op as usize)?;
            for (i, t) in desc.signature.iter().enumerate() {
                if let ArgumentType::Object(null) = t {
                    let o = m.uint(i);
                    if o != 0 && !ours(o) && gone(o) {
                        if *null == AllowNull::Yes {
                            m.args[i] = Arg::Object(0);
                        } else {
                            return None;
                        }
                    }
                }
            }
        }
        Some(m)
    }

    fn replay_msg(&mut self, m: Msg, made: Option<u64>) {
        if let Some(m) = self.prepare(m, &[], made) {
            self.send_up(m);
        }
    }

    /// Commit each surface's contents again, subsurfaces before their
    /// parents, then let the program carry on.
    fn replay_contents(&mut self) {
        let compositor = self.objs.iter().find(|(_, o)| o.iface.name == "wl_compositor" && o.live()).map(|(id, o)| (*id, o.iface));
        let surfaces: Vec<u32> = self.objs.iter().filter(|(_, o)| o.live() && matches!(o.x, Extra::Surface(_))).map(|(id, _)| *id).collect();
        // Stacking first (it takes effect with the parent's commit).
        for &id in &surfaces {
            let Some(Extra::Surface(s)) = self.objs.get(&id).map(|o| &o.x) else { continue };
            let stack: Vec<u32> = s.stack.iter().copied().filter(|&c| c == id || !self.is_zombie(c)).collect();
            let Some(me) = stack.iter().position(|&c| c == id) else { continue };
            let mut steps = Vec::new();
            for i in (0..me).rev() {
                steps.push((stack[i], "place_below", stack[i + 1]));
            }
            for i in me + 1..stack.len() {
                steps.push((stack[i], "place_above", stack[i - 1]));
            }
            for (child, how, sibling) in steps {
                let sub = match self.objs.get(&child).map(|o| &o.x) {
                    Some(Extra::Surface(c)) => c.sub,
                    _ => None,
                };
                if let Some(sub) = sub.filter(|&s| !self.is_zombie(s)) {
                    let iface = self.objs[&sub].iface;
                    self.send_up(Msg::new(sub, request(iface, how), vec![Arg::Object(sibling)]));
                }
            }
        }
        let roots: Vec<u32> = surfaces
            .iter()
            .copied()
            .filter(|&id| match self.objs.get(&id).map(|o| &o.x) {
                Some(Extra::Surface(s)) => s.sub.is_none_or(|sub| self.is_zombie(sub)),
                _ => false,
            })
            .collect();
        let mut done = HashSet::new();
        for root in roots {
            self.commit_tree(root, compositor, &mut done);
        }
        self.phase = Phase::Live;
        self.down_since = None;
        self.pump();
    }

    fn commit_tree(&mut self, id: u32, compositor: Option<(u32, &'static Interface)>, done: &mut HashSet<u32>) {
        if !done.insert(id) {
            return;
        }
        let Some(Extra::Surface(s)) = self.objs.get(&id).map(|o| &o.x) else { return };
        let children: Vec<u32> = s.stack.iter().copied().filter(|&c| c != id).collect();
        for c in children {
            if !self.is_zombie(c) {
                self.commit_tree(c, compositor, done);
            }
        }
        let o = &self.objs[&id];
        let (iface, version) = (o.iface, o.version);
        let Extra::Surface(s) = &o.x else { return };
        // One the program never committed isn't committed for it: a commit
        // has app_server tell the surface its scale, which the program then
        // hears of for the first time (GTK's cursor surfaces for a tablet,
        // made and never shown: told it as GTK freed them with the tablet,
        // Chrome crashed; see `told_again`).
        if !s.committed {
            return;
        }
        let c = s.current.clone();
        // An xdg_surface with no role yet can't have a buffer.
        let roleless = s.xdg.is_some_and(|x| !self.is_zombie(x) && self.role(x).is_none());
        let mut out = Vec::new();
        let attached = c.buffer().filter(|b| !roleless && self.buffer_id(b.id) == Some(*b));
        if let Some(b) = attached {
            out.push(Msg::new(id, request(iface, "attach"), vec![Arg::Object(b.id), Arg::Int(0), Arg::Int(0)]));
            let damage = if version >= 4 { "damage_buffer" } else { "damage" };
            out.push(Msg::new(id, request(iface, damage), vec![Arg::Int(0), Arg::Int(0), Arg::Int(i32::MAX), Arg::Int(i32::MAX)]));
        }
        if let Some(v) = c.scale {
            out.push(Msg::new(id, request(iface, "set_buffer_scale"), vec![Arg::Int(v)]));
        }
        if let Some(v) = c.transform {
            out.push(Msg::new(id, request(iface, "set_buffer_transform"), vec![Arg::Int(v)]));
        }
        for m in out {
            self.send_up(m);
        }
        for (which, rects) in [("set_input_region", c.input), ("set_opaque_region", c.opaque)] {
            let Some(rects) = rects else { continue };
            match (rects, compositor) {
                (None, _) => self.send_up(Msg::new(id, request(iface, which), vec![Arg::Object(0)])),
                (Some(rects), Some((comp, comp_iface))) => {
                    let region_iface = comp_iface.requests[request(comp_iface, "create_region") as usize].child_interface.unwrap();
                    let r = self.temp(region_iface, Temp::Other);
                    self.send_up(Msg::new(comp, request(comp_iface, "create_region"), vec![Arg::NewId(r)]));
                    for (add, [x, y, w, h]) in rects {
                        let op = request(region_iface, if add { "add" } else { "subtract" });
                        self.send_up(Msg::new(r, op, vec![Arg::Int(x), Arg::Int(y), Arg::Int(w), Arg::Int(h)]));
                    }
                    self.send_up(Msg::new(id, request(iface, which), vec![Arg::Object(r)]));
                    self.send_up(Msg::new(r, request(region_iface, "destroy"), vec![]));
                }
                _ => {}
            }
        }
        self.send_up(Msg::new(id, request(iface, "commit"), vec![]));
        self.mark_buffer_busy(attached);
    }
}

fn debug() -> bool {
    static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var_os("OLO_WLPROXY_DEBUG").is_some())
}

/// Setters whose latest call holds until changed: (interface, request)
/// → the state it sets.
fn slot(iface: &str, req: &'static str) -> Option<&'static str> {
    Some(match (iface, req) {
        ("xdg_toplevel", "set_maximized" | "unset_maximized") => "maximized",
        ("xdg_toplevel", "set_fullscreen" | "unset_fullscreen") => "fullscreen",
        ("xdg_toplevel", "set_parent" | "set_title" | "set_app_id" | "set_max_size" | "set_min_size") => req,
        ("xdg_surface", "set_window_geometry") => req,
        ("wp_viewport", "set_source" | "set_destination") => req,
        ("zxdg_toplevel_decoration_v1", "set_mode" | "unset_mode") => "mode",
        ("wl_subsurface", "set_position") => req,
        ("wl_subsurface", "set_sync" | "set_desync") => "sync",
        ("wl_shm_pool", "resize") => req,
        ("zwlr_layer_surface_v1", "set_size" | "set_anchor" | "set_exclusive_zone" | "set_margin" | "set_keyboard_interactivity" | "set_layer" | "set_exclusive_edge") => req,
        ("org_kde_kwin_server_decoration", "request_mode") => req,
        ("xdg_dialog_v1", "set_modal" | "unset_modal") => "modal",
        ("wp_alpha_modifier_surface_v1", "set_multiplier") => req,
        ("wp_content_type_v1", "set_content_type") => req,
        ("zwp_virtual_keyboard_v1", "keymap") => req,
        ("xdg_toplevel_tag_manager_v1", "set_toplevel_tag" | "set_toplevel_description") => req,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn hello_reply(pid: i32) -> [u8; HELLO_LEN] {
        let mut buf = [0u8; HELLO_LEN];
        buf[..4].copy_from_slice(HELLO);
        buf[4..8].copy_from_slice(&1u32.to_ne_bytes());
        buf[8..12].copy_from_slice(&pid.to_ne_bytes());
        buf
    }

    fn drain_messages(conn: &mut Conn, iface_of: impl Fn(u32) -> &'static Interface) -> Vec<Msg> {
        let _ = conn.fill();
        let mut msgs = Vec::new();
        while let Ok(Some((id, op, len))) = conn.peek() {
            let body = conn.inbuf[8..len].to_vec();
            conn.inbuf.drain(..len);
            let iface = iface_of(id);
            let desc = &iface.requests[op as usize];
            msgs.push(decode(id, op, &body, desc.signature, &mut conn.infds).expect("decode"));
        }
        msgs
    }

    fn drain_events(conn: &mut Conn, iface_of: impl Fn(u32) -> &'static Interface) -> Vec<Msg> {
        let _ = conn.fill();
        let mut msgs = Vec::new();
        while let Ok(Some((id, op, len))) = conn.peek() {
            let body = conn.inbuf[8..len].to_vec();
            conn.inbuf.drain(..len);
            let iface = iface_of(id);
            let desc = &iface.events[op as usize];
            msgs.push(decode(id, op, &body, desc.signature, &mut conn.infds).expect("decode event"));
        }
        msgs
    }

    /// Binding a global whose client-facing name differs from `app_server`'s
    /// `up` name (e.g. a monitor hotplugged after a previous removal reused
    /// the upstream global id) must keep the client's global name in
    /// `o.create`, so `prepare()` resolves it on the next `app_server`
    /// restart instead of zombifying the `wl_output`.
    #[test]
    fn rebind_preserves_client_global_name_across_restart() {
        let (down_a, down_b) = UnixStream::pair().unwrap();
        let (up1_a, up1_b) = UnixStream::pair().unwrap();
        let mut down_peer = Conn::new(down_b).unwrap();
        let mut up1_peer = Conn::new(up1_b).unwrap();

        let mut client = Client::new(Conn::new(down_a).unwrap(), 4242, 1000);
        client.connected(Conn::new(up1_a).unwrap());
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = up1_peer.fill();
        let _ = up1_peer.take_raw(HELLO_LEN).expect("hello");

        up1_peer.send_raw(&hello_reply(101));
        up1_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        assert_eq!(client.phase, Phase::Live);

        // Program creates wl_registry@2.
        let disp = ifs::display();
        let reg_iface = disp.requests[1].child_interface.unwrap();
        down_peer.send(Msg::new(1, request(disp, "get_registry"), vec![Arg::NewId(2)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = drain_messages(&mut up1_peer, |id| if id == 1 { disp } else { reg_iface });

        // app_server #1 announces wl_output (up=20), removes it, then
        // announces a replacement wl_output with the same upstream id (up=20).
        // wlproxy gives the replacement a distinct client global name (21).
        up1_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(20), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up1_peer.send(Msg::new(2, event(reg_iface, "global_remove"), vec![Arg::Uint(20)]));
        up1_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(20), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up1_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();

        let live_global = client.globals.iter().find(|g| g.up == Some(20)).expect("replacement global");
        assert_eq!(live_global.name, 21);

        // Program binds the replacement wl_output using its client name (21).
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(21), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();

        let up1_msgs = drain_messages(&mut up1_peer, |id| if id == 1 { disp } else { reg_iface });
        assert_eq!(up1_msgs.len(), 1);
        assert_eq!(up1_msgs[0].uint(0), 20, "live request uses upstream global id");
        assert_eq!(client.objs[&3].global, Some(21));
        assert_eq!(client.objs[&3].create.as_ref().unwrap().uint(0), 21, "stored create recipe keeps client global name");

        // app_server restarts (#2, pid 202) and announces wl_output at up=7.
        assert!(client.lost());
        let (up2_a, up2_b) = UnixStream::pair().unwrap();
        let mut up2_peer = Conn::new(up2_b).unwrap();
        client.connected(Conn::new(up2_a).unwrap());
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = up2_peer.fill();
        let _ = up2_peer.take_raw(HELLO_LEN).expect("hello 2");

        up2_peer.send_raw(&hello_reply(202));
        up2_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        assert_eq!(client.phase, Phase::Globals);
        client.up.as_mut().unwrap().flush().unwrap();

        // Read replay_start's filler syncs, get_registry, and Globals barrier.
        let init_msgs = drain_messages(&mut up2_peer, |_| disp);
        let reg_id = init_msgs.iter().find(|m| m.op == request(disp, "get_registry")).expect("get_registry").new_id().unwrap();
        let syncs: Vec<u32> = init_msgs.iter().filter(|m| m.op == request(disp, "sync")).map(|m| m.new_id().unwrap()).collect();
        let (&barrier_id, fillers) = syncs.split_last().expect("barrier sync");
        let cb_iface = disp.requests[0].child_interface.unwrap();

        for &filler in fillers {
            up2_peer.send(Msg::new(filler, event(cb_iface, "done"), vec![Arg::Uint(0)]));
            up2_peer.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(filler)]));
        }
        up2_peer.send(Msg::new(reg_id, event(reg_iface, "global"), vec![Arg::Uint(7), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up2_peer.send(Msg::new(barrier_id, event(cb_iface, "done"), vec![Arg::Uint(0)]));
        up2_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();

        // wl_output@3 must NOT be zombified, and must bind upstream global 7.
        assert!(client.objs[&3].live(), "wl_output@3 must survive replay");
        let replay_msgs = drain_messages(&mut up2_peer, |id| if id == 1 { disp } else { reg_iface });
        let rebind = replay_msgs.iter().find(|m| m.id == 2 && m.op == request(reg_iface, "bind")).expect("replayed wl_registry.bind");
        assert_eq!(rebind.uint(0), 7, "replayed bind must target new app_server's wl_output global");
        assert_eq!(rebind.new_id(), Some(3));
    }

    fn setup_live_with_registry() -> (Client, Conn, Conn, &'static Interface, &'static Interface) {
        let (down_a, down_b) = UnixStream::pair().unwrap();
        let (up_a, up_b) = UnixStream::pair().unwrap();
        let mut down_peer = Conn::new(down_b).unwrap();
        let mut up_peer = Conn::new(up_b).unwrap();

        let mut client = Client::new(Conn::new(down_a).unwrap(), 4242, 1000);
        client.connected(Conn::new(up_a).unwrap());
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = up_peer.fill();
        let _ = up_peer.take_raw(HELLO_LEN).expect("hello");
        up_peer.send_raw(&hello_reply(101));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        assert_eq!(client.phase, Phase::Live);

        let disp = ifs::display();
        let reg_iface = disp.requests[1].child_interface.unwrap();
        down_peer.send(Msg::new(1, request(disp, "get_registry"), vec![Arg::NewId(2)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = drain_messages(&mut up_peer, |id| if id == 1 { disp } else { reg_iface });
        (client, down_peer, up_peer, disp, reg_iface)
    }

    /// The program's next connection to app_server, which answers as `pid`.
    fn reconnect(client: &mut Client, pid: i32) -> Conn {
        let (up_a, up_b) = UnixStream::pair().unwrap();
        let mut up_peer = Conn::new(up_b).unwrap();
        client.connected(Conn::new(up_a).unwrap());
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = up_peer.fill();
        let _ = up_peer.take_raw(HELLO_LEN).expect("hello");
        up_peer.send_raw(&hello_reply(pid));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        up_peer
    }

    fn restart_with_globals(client: &mut Client, pid: i32, disp: &'static Interface, reg_iface: &'static Interface, globals: &[(u32, &[u8], u32)]) -> Conn {
        assert!(client.lost());
        let mut up_peer = reconnect(client, pid);
        assert_eq!(client.phase, Phase::Globals);
        client.up.as_mut().unwrap().flush().unwrap();

        let init_msgs = drain_messages(&mut up_peer, |_| disp);
        let reg_id = init_msgs.iter().find(|m| m.op == request(disp, "get_registry")).expect("get_registry").new_id().unwrap();
        let syncs: Vec<u32> = init_msgs.iter().filter(|m| m.op == request(disp, "sync")).map(|m| m.new_id().unwrap()).collect();
        let (&barrier_id, fillers) = syncs.split_last().expect("barrier sync");
        let cb_iface = disp.requests[0].child_interface.unwrap();
        for &filler in fillers {
            up_peer.send(Msg::new(filler, event(cb_iface, "done"), vec![Arg::Uint(0)]));
            up_peer.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(filler)]));
        }
        for &(up, iface, ver) in globals {
            up_peer.send(Msg::new(reg_id, event(reg_iface, "global"), vec![Arg::Uint(up), Arg::Str(Some(iface.to_vec())), Arg::Uint(ver)]));
        }
        up_peer.send(Msg::new(barrier_id, event(cb_iface, "done"), vec![Arg::Uint(0)]));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        up_peer
    }

    #[test]
    fn prepare_rejects_mismatched_interface() {
        let (mut client, _down_peer, mut up_peer, _disp, reg_iface) = setup_live_with_registry();
        up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(10), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();

        // Matching interface succeeds.
        let ok = Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(10), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(3)]);
        assert!(client.prepare(ok, &[], None).is_some());

        // Same client global name and valid version, but wrong interface string: must reject.
        let bad = Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(10), Arg::Str(Some(b"wl_seat".to_vec())), Arg::Uint(4), Arg::NewId(3)]);
        assert!(client.prepare(bad, &[], None).is_none());
    }

    #[test]
    fn replay_preserves_two_output_order_across_restarts() {
        let (mut client, mut down_peer, mut up1_peer, disp, reg_iface) = setup_live_with_registry();
        // Monitor A starts at global 20; client binds it as id 3.
        up1_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(20), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up1_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(20), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = drain_messages(&mut up1_peer, |id| if id == 1 { disp } else { reg_iface });

        // Restart #1: A becomes upstream 7, and new monitor B arrives at
        // upstream 8 (getting unused client name 8, which is < 20).
        let mut up2_peer = restart_with_globals(&mut client, 202, disp, reg_iface, &[(7, b"wl_output", 4), (8, b"wl_output", 4)]);
        let _ = drain_messages(&mut up2_peer, |id| if id == 1 { disp } else { reg_iface });
        // Finish Phase::Configure barrier so client returns to Live.
        let cfg_sync = client.temps.iter().find_map(|(&id, (_, k))| matches!(k, Temp::Barrier(Phase::Configure)).then_some(id)).unwrap();
        let cb_iface = disp.requests[0].child_interface.unwrap();
        up2_peer.send(Msg::new(cfg_sync, event(cb_iface, "done"), vec![Arg::Uint(0)]));
        up2_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        assert_eq!(client.phase, Phase::Live);

        // Client binds monitor B (client name 8) as id 4.
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(8), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(4)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = drain_messages(&mut up2_peer, |id| if id == 1 { disp } else { reg_iface });

        // Restart #2 with the same A-then-B upstream order (11, 12):
        // id 3 (A) must bind 11 and id 4 (B) must bind 12 — never swapped!
        let mut up3_peer = restart_with_globals(&mut client, 303, disp, reg_iface, &[(11, b"wl_output", 4), (12, b"wl_output", 4)]);
        let replay_msgs = drain_messages(&mut up3_peer, |id| if id == 1 { disp } else { reg_iface });
        let bind_a = replay_msgs.iter().find(|m| m.new_id() == Some(3)).expect("rebind A");
        let bind_b = replay_msgs.iter().find(|m| m.new_id() == Some(4)).expect("rebind B");
        assert_eq!(bind_a.uint(0), 11, "monitor A must stay bound to first output");
        assert_eq!(bind_b.uint(0), 12, "monitor B must stay bound to second output");
    }

    /// The program binds the first displays at ids 3, 4, ... . Answer
    /// every output bind on the next app_server as a monitor would.
    fn replay_displays(before: &[Option<&str>], after: &[Option<&str>], expected: &[Option<u32>]) {
        let (mut client, mut down, mut first, disp, reg) = setup_live_with_registry();
        let output = ifs::global(b"wl_output").unwrap();
        let iface = |id| match id {
            1 => disp,
            2 => reg,
            _ => output,
        };
        let advertise = || Arg::Str(Some(b"wl_output".to_vec()));
        let tell = |peer: &mut Conn, id, connector: Option<&str>| {
            if let Some(name) = connector {
                peer.send(Msg::new(id, event(output, "name"), vec![Arg::Str(Some(name.as_bytes().to_vec()))]));
            }
            peer.send(Msg::new(id, event(output, "done"), vec![]));
        };
        for (i, name) in before.iter().enumerate() {
            let global = 20 + i as u32;
            first.send(Msg::new(2, event(reg, "global"), vec![Arg::Uint(global), advertise(), Arg::Uint(4)]));
            let version = if name.is_some() { 4 } else { 3 };
            down.send(Msg::new(2, request(reg, "bind"), vec![Arg::Uint(global), advertise(), Arg::Uint(version), Arg::NewId(3 + i as u32)]));
        }
        first.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        down.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        for m in drain_messages(&mut first, iface) {
            tell(&mut first, m.new_id().unwrap(), before[(m.uint(0) - 20) as usize]);
        }
        first.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        client.down.flush().unwrap();
        let _ = drain_events(&mut down, iface);

        let globals: Vec<_> = (0..after.len()).map(|i| (7 + i as u32, &b"wl_output"[..], 4)).collect();
        let mut next = restart_with_globals(&mut client, 202, disp, reg, &globals);
        let mut replayed = vec![None; before.len()];
        for _ in 0..4 {
            let requests = drain_messages(&mut next, iface);
            if requests.is_empty() {
                break;
            }
            for m in requests {
                match iface(m.id).requests[m.op as usize].name {
                    "bind" => {
                        let id = m.new_id().unwrap();
                        if let Some(slot) = replayed.get_mut((id - 3) as usize) {
                            assert!(slot.replace(m.uint(0)).is_none());
                        }
                        tell(&mut next, id, after[(m.uint(0) - 7) as usize]);
                    }
                    "release" => next.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(m.id)])),
                    "sync" => {
                        let id = m.new_id().unwrap();
                        next.send(Msg::new(id, event(Client::callback_iface(), "done"), vec![Arg::Uint(0)]));
                        next.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(id)]));
                    }
                    other => panic!("unexpected replay request {other}"),
                }
            }
            next.flush().unwrap();
            client.up.as_mut().unwrap().fill().unwrap();
            client.read_server().unwrap();
            client.up.as_mut().unwrap().flush().unwrap();
        }
        assert_eq!(replayed, expected);
        client.down.flush().unwrap();
        let events = drain_events(&mut down, iface);
        assert!(events.iter().all(|m| m.id < 3 + before.len() as u32));
        let mut gone: Vec<_> = events.iter().filter(|m| m.id == 2 && m.op == event(reg, "global_remove")).map(|m| m.uint(0)).collect();
        gone.sort_unstable();
        assert_eq!(gone, expected.iter().enumerate().filter_map(|(i, id)| id.is_none().then_some(20 + i as u32)).collect::<Vec<_>>());
        let added = events.iter().filter(|m| m.id == 2 && m.op == event(reg, "global")).count();
        assert_eq!(added, after.len() - expected.iter().flatten().count());
    }

    #[test]
    fn replay_keeps_named_displays_when_their_order_changes() {
        replay_displays(&[Some("eDP-1"), Some("DP-2")], &[Some("DP-2"), Some("eDP-1")], &[Some(8), Some(7)]);
    }

    #[test]
    fn replay_never_gives_an_unplugged_display_the_remaining_connector() {
        replay_displays(&[Some("eDP-1"), Some("DP-2")], &[Some("DP-2")], &[None, Some(7)]);
    }

    #[test]
    fn replay_retires_ambiguous_display_names() {
        replay_displays(&[Some("DP-2")], &[Some("DP-2"), Some("DP-2")], &[None]);
        replay_displays(&[Some("DP-2"), Some("DP-2")], &[Some("DP-2")], &[None, None]);
        replay_displays(&[Some("DP-2")], &[None], &[None]);
    }

    #[test]
    fn replay_keeps_unnamed_displays_in_order_for_an_older_program() {
        replay_displays(&[None, None], &[Some("DP-2"), Some("DP-1")], &[Some(7), Some(8)]);
    }

    #[test]
    fn queued_bind_with_downgraded_version_is_zombified() {
        let (mut client, mut down_peer, mut up1_peer, disp, reg_iface) = setup_live_with_registry();
        up1_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(10), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up1_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();

        // Connection drops; while down, program queues bind at version 4.
        assert!(client.lost());
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(10), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        assert_eq!(client.queue.len(), 1);

        // Replacement app_server advertises wl_output only at version 2.
        let (up2_a, up2_b) = UnixStream::pair().unwrap();
        let mut up2_peer = Conn::new(up2_b).unwrap();
        client.connected(Conn::new(up2_a).unwrap());
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = up2_peer.fill();
        let _ = up2_peer.take_raw(HELLO_LEN).expect("hello");
        up2_peer.send_raw(&hello_reply(202));
        up2_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();

        let init_msgs = drain_messages(&mut up2_peer, |_| disp);
        let reg_id = init_msgs.iter().find(|m| m.op == request(disp, "get_registry")).expect("get_registry").new_id().unwrap();
        let syncs: Vec<u32> = init_msgs.iter().filter(|m| m.op == request(disp, "sync")).map(|m| m.new_id().unwrap()).collect();
        let (&barrier_id, fillers) = syncs.split_last().expect("barrier sync");
        let cb_iface = disp.requests[0].child_interface.unwrap();
        for &filler in fillers {
            up2_peer.send(Msg::new(filler, event(cb_iface, "done"), vec![Arg::Uint(0)]));
            up2_peer.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(filler)]));
        }
        up2_peer.send(Msg::new(reg_id, event(reg_iface, "global"), vec![Arg::Uint(5), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(2)]));
        up2_peer.send(Msg::new(barrier_id, event(cb_iface, "done"), vec![Arg::Uint(0)]));
        up2_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = drain_messages(&mut up2_peer, |id| if id == 1 { disp } else { reg_iface });

        let cfg_sync = client.temps.iter().find_map(|(&id, (_, k))| matches!(k, Temp::Barrier(Phase::Configure)).then_some(id)).unwrap();
        up2_peer.send(Msg::new(cfg_sync, event(cb_iface, "done"), vec![Arg::Uint(0)]));
        up2_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();

        // The incompatible queued bind must be dropped locally (zombified),
        // never forwarded upstream with version 4; AND the downgraded global
        // must be retired via global_remove + re-announced as a fresh global
        // at version 2 so the client can bind v2 cleanly.
        assert!(client.objs[&3].zombie, "incompatible queued bind must be zombified");
        let sent = drain_messages(&mut up2_peer, |id| if id == 1 { disp } else { reg_iface });
        assert!(sent.iter().all(|m| m.new_id() != Some(3)), "unsupported bind must not go upstream");
        client.down.flush().unwrap();
        let down_msgs = drain_events(&mut down_peer, |id| if id == 1 { disp } else { reg_iface });
        assert!(down_msgs.iter().any(|m| m.op == event(reg_iface, "global_remove") && m.uint(0) == 10), "downgraded global 10 must be removed");
        let fresh_global = down_msgs.iter().find(|m| m.op == event(reg_iface, "global") && m.str(1) == b"wl_output" && m.uint(2) == 2).expect("fresh v2 wl_output must be announced");
        let fresh_name = fresh_global.uint(0);
        assert_ne!(fresh_name, 10, "fresh v2 global must use a new client name");
        // Client binds the newly announced v2 global cleanly as id 4.
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(fresh_name), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(2), Arg::NewId(4)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        assert!(!client.objs[&4].zombie, "bind of newly announced v2 global must succeed");
        let sent2 = drain_messages(&mut up2_peer, |id| if id == 1 { disp } else { reg_iface });
        assert!(sent2.iter().any(|m| m.new_id() == Some(4) && m.uint(0) == 5 && m.uint(2) == 2));
    }

    #[test]
    fn null_buffer_commit_discards_all_toplevel_role_slots() {
        let (mut client, mut down_peer, mut up_peer, disp, reg_iface) = setup_live_with_registry();
        up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(1), Arg::Str(Some(b"wl_compositor".to_vec())), Arg::Uint(4)]));
        up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(2), Arg::Str(Some(b"xdg_wm_base".to_vec())), Arg::Uint(2)]));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();

        let comp = ifs::global(b"wl_compositor").unwrap();
        let wm = ifs::global(b"xdg_wm_base").unwrap();
        let surf_if = comp.requests[request(comp, "create_surface") as usize].child_interface.unwrap();
        let xdg_if = wm.requests[request(wm, "get_xdg_surface") as usize].child_interface.unwrap();
        let tl_if = xdg_if.requests[request(xdg_if, "get_toplevel") as usize].child_interface.unwrap();

        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(1), Arg::Str(Some(b"wl_compositor".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(2), Arg::Str(Some(b"xdg_wm_base".to_vec())), Arg::Uint(2), Arg::NewId(4)]));
        down_peer.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(5)]));
        down_peer.send(Msg::new(4, request(wm, "get_xdg_surface"), vec![Arg::NewId(6), Arg::Object(5)]));
        down_peer.send(Msg::new(6, request(xdg_if, "get_toplevel"), vec![Arg::NewId(7)]));
        // Set title and fullscreen before initial buffer: must survive initial commit.
        down_peer.send(Msg::new(7, request(tl_if, "set_title"), vec![Arg::Str(Some(b"demo".to_vec()))]));
        down_peer.send(Msg::new(7, request(tl_if, "set_fullscreen"), vec![Arg::Object(0)]));
        down_peer.send(Msg::new(5, request(surf_if, "commit"), vec![]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        assert!(client.objs[&7].slots.iter().any(|(s, ..)| *s == "fullscreen"), "pre-map fullscreen must stay recorded");
        assert!(client.objs[&7].slots.iter().any(|(s, ..)| *s == "set_title"), "pre-map set_title must stay recorded");

        // Simulate a mapped surface (buffer id 99 attached + committed), then
        // a null-buffer unmap commit: all xdg_toplevel role-reset slots must clear.
        if let Some(Extra::Surface(s)) = client.objs.get_mut(&5).map(|o| &mut o.x) {
            s.current.attachment = Some(Some(BufferId { id: 99, seq: 99 }));
        }
        down_peer.send(Msg::new(5, request(surf_if, "attach"), vec![Arg::Object(0), Arg::Int(0), Arg::Int(0)]));
        down_peer.send(Msg::new(5, request(surf_if, "commit"), vec![]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        assert!(client.objs[&7].slots.is_empty(), "null-buffer unmap must drop all stale xdg_toplevel role slots");
        let _ = disp;
    }

    /// A window's tag words (`private` keeps it out of what a time
    /// tracker records) come back with it when app_server restarts, sent
    /// on the program's tag manager, after an unmap and a map too, as
    /// app_server keeps a tag through an unmap.
    #[test]
    fn a_toplevel_keeps_its_tag_across_an_unmap_and_a_restart() {
        let (mut client, mut down_peer, mut up_peer, disp, reg_iface) = setup_live_with_registry();
        let globals: [(u32, &[u8], u32); 3] = [(1, b"wl_compositor", 4), (2, b"xdg_wm_base", 2), (3, b"xdg_toplevel_tag_manager_v1", 1)];
        for (name, iface, version) in globals {
            up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(name), Arg::Str(Some(iface.to_vec())), Arg::Uint(version)]));
        }
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();

        let comp = ifs::global(b"wl_compositor").unwrap();
        let wm = ifs::global(b"xdg_wm_base").unwrap();
        let tags = ifs::global(b"xdg_toplevel_tag_manager_v1").unwrap();
        let surf_if = comp.requests[request(comp, "create_surface") as usize].child_interface.unwrap();
        let xdg_if = wm.requests[request(wm, "get_xdg_surface") as usize].child_interface.unwrap();

        // Compositor 3, shell 4, tag manager 8; surface 5, xdg 6, toplevel 7.
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(1), Arg::Str(Some(b"wl_compositor".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(2), Arg::Str(Some(b"xdg_wm_base".to_vec())), Arg::Uint(2), Arg::NewId(4)]));
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(3), Arg::Str(Some(b"xdg_toplevel_tag_manager_v1".to_vec())), Arg::Uint(1), Arg::NewId(8)]));
        down_peer.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(5)]));
        down_peer.send(Msg::new(4, request(wm, "get_xdg_surface"), vec![Arg::NewId(6), Arg::Object(5)]));
        down_peer.send(Msg::new(6, request(xdg_if, "get_toplevel"), vec![Arg::NewId(7)]));
        down_peer.send(Msg::new(8, request(tags, "set_toplevel_tag"), vec![Arg::Object(7), Arg::Str(Some(b"private".to_vec()))]));
        down_peer.send(Msg::new(5, request(surf_if, "commit"), vec![]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();

        // Shown (buffer 99), then unmapped with a null buffer.
        if let Some(Extra::Surface(s)) = client.objs.get_mut(&5).map(|o| &mut o.x) {
            s.current.attachment = Some(Some(BufferId { id: 99, seq: 99 }));
        }
        down_peer.send(Msg::new(5, request(surf_if, "attach"), vec![Arg::Object(0), Arg::Int(0), Arg::Int(0)]));
        down_peer.send(Msg::new(5, request(surf_if, "commit"), vec![]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        client.up.as_mut().unwrap().flush().unwrap();
        let _ = drain_messages(&mut up_peer, |id| client.objs.get(&id).map_or(disp, |o| o.iface));

        let mut up2_peer = restart_with_globals(&mut client, 202, disp, reg_iface, &globals);
        let replayed = drain_messages(&mut up2_peer, |id| client.objs.get(&id).map(|o| o.iface).or_else(|| client.temps.get(&id).map(|t| t.0)).unwrap_or(disp));
        let made = replayed.iter().position(|m| m.new_id() == Some(7)).expect("the toplevel made again");
        let tagged = replayed.iter().position(|m| m.id == 8 && m.op == request(tags, "set_toplevel_tag")).expect("the toplevel's tag sent again");
        assert!(made < tagged, "the tag came before its toplevel");
        assert_eq!((replayed[tagged].uint(0), replayed[tagged].str(1)), (7, &b"private"[..]));
    }

    #[test]
    fn compositor_revoked_fullscreen_and_reused_output_id_are_safe_on_replay() {
        let (mut client, mut down_peer, mut up_peer, disp, reg_iface) = setup_live_with_registry();
        up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(1), Arg::Str(Some(b"wl_compositor".to_vec())), Arg::Uint(4)]));
        up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(2), Arg::Str(Some(b"xdg_wm_base".to_vec())), Arg::Uint(2)]));
        up_peer.send(Msg::new(2, event(reg_iface, "global"), vec![Arg::Uint(3), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4)]));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();

        let comp = ifs::global(b"wl_compositor").unwrap();
        let wm = ifs::global(b"xdg_wm_base").unwrap();
        let out_if = ifs::global(b"wl_output").unwrap();
        let surf_if = comp.requests[request(comp, "create_surface") as usize].child_interface.unwrap();
        let xdg_if = wm.requests[request(wm, "get_xdg_surface") as usize].child_interface.unwrap();
        let tl_if = xdg_if.requests[request(xdg_if, "get_toplevel") as usize].child_interface.unwrap();

        // Bind compositor(3), wm(4), output(8), create surface(5), xdg(6), toplevel(7).
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(1), Arg::Str(Some(b"wl_compositor".to_vec())), Arg::Uint(4), Arg::NewId(3)]));
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(2), Arg::Str(Some(b"xdg_wm_base".to_vec())), Arg::Uint(2), Arg::NewId(4)]));
        down_peer.send(Msg::new(2, request(reg_iface, "bind"), vec![Arg::Uint(3), Arg::Str(Some(b"wl_output".to_vec())), Arg::Uint(4), Arg::NewId(8)]));
        down_peer.send(Msg::new(3, request(comp, "create_surface"), vec![Arg::NewId(5)]));
        down_peer.send(Msg::new(4, request(wm, "get_xdg_surface"), vec![Arg::NewId(6), Arg::Object(5)]));
        down_peer.send(Msg::new(6, request(xdg_if, "get_toplevel"), vec![Arg::NewId(7)]));
        down_peer.send(Msg::new(7, request(tl_if, "set_fullscreen"), vec![Arg::Object(8)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();

        // Case A: Client releases wl_output(8) and reuses id 8 for a wl_region while
        // staying fullscreen. Preparing the saved set_fullscreen slot must null out
        // arg 0 rather than sending the unrelated wl_region object!
        down_peer.send(Msg::new(8, request(out_if, "release"), vec![]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        up_peer.send(Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(8)]));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        down_peer.send(Msg::new(3, request(comp, "create_region"), vec![Arg::NewId(8)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        let (_, saved_fs, obj_seq, _) = client.objs[&7].slots.iter().find(|(s, ..)| *s == "fullscreen").unwrap();
        let prepared = client.prepare(saved_fs.dup().unwrap(), &[], Some(*obj_seq)).expect("prepared set_fullscreen");
        assert_eq!(prepared.uint(0), 0, "released & reused output id must become null on replay");

        // Case B: Compositor revokes fullscreen (configure with empty states, serial 42)
        // and client acks it without sending unset_fullscreen -> saved fullscreen slot
        // must be dropped so a restart does not re-enter fullscreen.
        up_peer.send(Msg::new(7, event(tl_if, "configure"), vec![Arg::Int(700), Arg::Int(500), Arg::Array(vec![])]));
        up_peer.send(Msg::new(6, event(xdg_if, "configure"), vec![Arg::Uint(42)]));
        up_peer.flush().unwrap();
        client.up.as_mut().unwrap().fill().unwrap();
        client.read_server().unwrap();
        down_peer.send(Msg::new(6, request(xdg_if, "ack_configure"), vec![Arg::Uint(42)]));
        down_peer.flush().unwrap();
        client.down.fill().unwrap();
        client.read_client().unwrap();
        assert!(!client.objs[&7].slots.iter().any(|(s, ..)| *s == "fullscreen"), "compositor-revoked fullscreen ack must drop saved fullscreen slot");
        let _ = surf_if;
    }

    /// A program on app_server, with a compositor (3), a seat (4), a text
    /// input manager (5) and a data device manager (6) bound.
    struct Input {
        client: Client,
        down: Conn,
        up: Conn,
        /// What each of the program's ids is, as the program has it now.
        kinds: HashMap<u32, &'static Interface>,
        /// What the program has been told and not yet asked for.
        heard: Vec<Msg>,
    }

    impl Input {
        fn new() -> Input {
            let (client, down, up, disp, reg) = setup_live_with_registry();
            let mut p = Input { client, down, up, kinds: HashMap::from([(1, disp), (2, reg)]), heard: Vec::new() };
            let globals: [(&[u8], u32); 4] = [(b"wl_compositor", 4), (b"wl_seat", 7), (b"zwp_text_input_manager_v3", 1), (b"wl_data_device_manager", 3)];
            for ((iface, version), id) in globals.into_iter().zip(3..) {
                p.bind(iface, version, id);
            }
            p
        }

        /// app_server has a global, which the program binds as `id`.
        fn bind(&mut self, iface: &[u8], version: u32, id: u32) {
            let reg = self.kinds[&2];
            let global = || vec![Arg::Uint(id), Arg::Str(Some(iface.to_vec())), Arg::Uint(version)];
            self.server(vec![Msg::new(2, event(reg, "global"), global())]);
            self.program(vec![Msg::new(2, request(reg, "bind"), global().into_iter().chain([Arg::NewId(id)]).collect())]);
        }

        /// The program's requests, read by the proxy.
        fn program(&mut self, msgs: Vec<Msg>) {
            for m in msgs {
                if let Some(new) = m.new_id() {
                    let parent = self.kinds[&m.id];
                    let kind = match parent.name {
                        "wl_registry" => ifs::global(m.str(1)).unwrap(),
                        _ => parent.requests[m.op as usize].child_interface.unwrap(),
                    };
                    self.kinds.insert(new, kind);
                }
                self.down.send(m);
            }
            self.down.flush().unwrap();
            self.client.down.fill().unwrap();
            self.client.read_client().unwrap();
            self.hear();
        }

        /// app_server's events, read by the proxy.
        fn server(&mut self, msgs: Vec<Msg>) {
            for m in msgs {
                self.up.send(m);
            }
            self.up.flush().unwrap();
            self.client.up.as_mut().unwrap().fill().unwrap();
            self.client.read_server().unwrap();
            self.hear();
        }

        /// The program reads what the proxy told it, as it goes: an id it
        /// gives to another object later was still the first one's then.
        fn hear(&mut self) {
            self.client.down.flush().unwrap();
            let kinds = &self.kinds;
            let heard = drain_events(&mut self.down, |id| kinds[&id]);
            self.heard.extend(heard);
        }

        /// app_server goes: what the program is told then.
        fn restart(&mut self) -> Vec<Msg> {
            self.heard.clear();
            assert!(self.client.lost());
            self.hear();
            std::mem::take(&mut self.heard)
        }

        fn req(&self, id: u32, name: &str, args: Vec<Arg>) -> Msg {
            Msg::new(id, request(self.kinds[&id], name), args)
        }

        fn ev(&self, id: u32, name: &str, args: Vec<Arg>) -> Msg {
            Msg::new(id, event(self.kinds[&id], name), args)
        }

        /// The program makes `new`: a surface (`create_surface`) or a
        /// device of the seat (`get_pointer`, `get_keyboard`,
        /// `get_text_input`, `get_data_device`).
        fn make(&self, name: &str, new: u32) -> Msg {
            match name {
                "create_surface" => self.req(3, name, vec![Arg::NewId(new)]),
                "get_pointer" | "get_keyboard" => self.req(4, name, vec![Arg::NewId(new)]),
                "get_text_input" => self.req(5, name, vec![Arg::NewId(new), Arg::Object(4)]),
                _ => self.req(6, name, vec![Arg::NewId(new), Arg::Object(4)]),
            }
        }

        /// app_server's enter of device `dev` into `surface`.
        fn enter(&self, dev: u32, surface: u32) -> Msg {
            let args = match self.kinds[&dev].name {
                "wl_pointer" => vec![Arg::Uint(1), Arg::Object(surface), Arg::Fixed(0), Arg::Fixed(0)],
                "wl_keyboard" => vec![Arg::Uint(1), Arg::Object(surface), Arg::Array(Vec::new())],
                "zwp_text_input_v3" => vec![Arg::Object(surface)],
                // (A drag with no offer: one of the program's own, with no
                // data source.)
                _ => vec![Arg::Uint(1), Arg::Object(surface), Arg::Fixed(0), Arg::Fixed(0), Arg::Object(0)],
            };
            self.ev(dev, "enter", args)
        }

        fn delete_id(&self, id: u32) -> Msg {
            self.ev(1, "delete_id", vec![Arg::Uint(id)])
        }
    }

    /// A surface keeps showing a buffer the program has destroyed, whose id
    /// can be another object's by the time app_server restarts. Attached
    /// then, a region ended the program, and another buffer was the wrong
    /// picture.
    #[test]
    fn a_restart_does_not_attach_what_took_a_destroyed_buffers_id() {
        for reused in ["nothing", "wl_region", "wl_buffer"] {
            let (client, down, up, disp, reg) = setup_live_with_registry();
            let mut p = Input { client, down, up, kinds: HashMap::from([(1, disp), (2, reg)]), heard: Vec::new() };
            p.bind(b"wl_compositor", 4, 3);
            p.bind(b"wl_shm", 1, 4);
            let (fd, _) = UnixStream::pair().unwrap();
            p.program(vec![p.req(4, "create_pool", vec![Arg::NewId(5), Arg::Fd(fd.into()), Arg::Int(4096)])]);
            let buffer = |p: &Input| p.req(5, "create_buffer", vec![Arg::NewId(6), Arg::Int(0), Arg::Int(1), Arg::Int(1), Arg::Int(4), Arg::Uint(1)]);
            p.program(vec![buffer(&p), p.make("create_surface", 7)]);
            p.program(vec![p.req(7, "attach", vec![Arg::Object(6), Arg::Int(0), Arg::Int(0)]), p.req(7, "commit", vec![])]);
            if reused != "nothing" {
                p.program(vec![p.req(6, "destroy", vec![])]);
                p.server(vec![p.delete_id(6)]);
                let new = if reused == "wl_buffer" { buffer(&p) } else { p.req(3, "create_region", vec![Arg::NewId(6)]) };
                p.program(vec![new]);
                assert_eq!(p.kinds[&6].name, reused);
            }
            let mut next = restart_with_globals(&mut p.client, 102, disp, reg, &[(3, b"wl_compositor", 4), (4, b"wl_shm", 1)]);
            let pool = p.kinds[&5];
            let made = drain_messages(&mut next, |id| p.kinds.get(&id).copied().unwrap_or(pool));
            // The contents go once app_server has made the objects again.
            let barrier = made.iter().rfind(|m| m.id == 1 && m.op == request(disp, "sync")).unwrap().new_id().unwrap();
            next.send(Msg::new(barrier, event(disp.requests[0].child_interface.unwrap(), "done"), vec![Arg::Uint(0)]));
            next.flush().unwrap();
            p.client.up.as_mut().unwrap().fill().unwrap();
            p.client.read_server().unwrap();
            p.client.up.as_mut().unwrap().flush().unwrap();
            let replay = drain_messages(&mut next, |id| p.kinds[&id]);
            let of = |name: &str| replay.iter().filter(|m| m.id == 7 && m.op == request(p.kinds[&7], name)).count();
            assert_eq!((of("attach"), of("commit")), (usize::from(reused == "nothing"), 1), "{reused} has the buffer's id");
        }
    }

    #[test]
    fn a_shm_pool_replays_only_its_last_valid_size() {
        for bad in [0, -1, 6144] {
            let (client, down, up, disp, reg) = setup_live_with_registry();
            let mut p = Input { client, down, up, kinds: HashMap::from([(1, disp), (2, reg)]), heard: Vec::new() };
            p.bind(b"wl_shm", 1, 3);
            let (fd, _) = UnixStream::pair().unwrap();
            p.program(vec![p.req(3, "create_pool", vec![Arg::NewId(4), Arg::Fd(fd.into()), Arg::Int(4096)])]);
            p.program(vec![
                p.req(4, "resize", vec![Arg::Int(8192)]),
                p.req(4, "resize", vec![Arg::Int(bad)]),
                p.req(4, "create_buffer", vec![Arg::NewId(5), Arg::Int(4096), Arg::Int(1), Arg::Int(1), Arg::Int(4), Arg::Uint(1)]),
            ]);
            let pool = p.kinds[&4];
            let resizes = |msgs: &[Msg]| msgs.iter().filter(|m| m.id == 4 && m.op == request(pool, "resize")).map(|m| m.int(0)).collect::<Vec<_>>();
            p.client.up.as_mut().unwrap().flush().unwrap();
            let live = drain_messages(&mut p.up, |id| p.kinds[&id]);
            assert_eq!(resizes(&live), [8192, bad]);

            // Restart before the client hears the error. The buffer gets
            // a temporary pool of its own when the proxy recreates it.
            let mut next = restart_with_globals(&mut p.client, 102, disp, reg, &[(3, b"wl_shm", 1)]);
            let replay = drain_messages(&mut next, |id| p.kinds.get(&id).copied().unwrap_or(pool));
            let sizes = replay.iter().filter(|m| m.id == 3 && m.op == request(p.kinds[&3], "create_pool")).map(|m| m.int(2)).collect::<Vec<_>>();
            assert_eq!((sizes, resizes(&replay)), (vec![4096, 8192], vec![8192]));
        }
    }

    /// When app_server goes away, the program hears its input leave only
    /// surfaces it still has. A surface it destroyed while focused gets
    /// no leave from app_server, and once its delete_id has come,
    /// libwayland no longer knows the id: an event naming it is fatal
    /// ("unknown object (79), message leave(o)" ended Chrome at an
    /// upgrade, 2026-12-22). A drag over that surface still ends with
    /// its data device's leave, which names no surface. The program
    /// waits for that leave to end the drag and destroy its offer.
    #[test]
    fn input_leaves_at_a_restart_name_only_surfaces_the_program_has() {
        let mut p = Input::new();
        // Keyboard 7, text input 8, pointer 9, data devices 10, 11 and 12,
        // surface A 13.
        p.program(vec![
            p.make("get_keyboard", 7),
            p.make("get_text_input", 8),
            p.make("get_pointer", 9),
            p.make("get_data_device", 10),
            p.make("get_data_device", 11),
            p.make("get_data_device", 12),
            p.make("create_surface", 13),
        ]);

        // A has the keyboard, the text input and a drag (10). The program
        // destroys it, and app_server, with nothing left to name, sends
        // no leave.
        p.server(vec![p.enter(7, 13), p.enter(8, 13), p.enter(10, 13)]);
        p.program(vec![p.req(13, "destroy", vec![])]);
        // Two more drags come into A while its destroy is on its way, and
        // one of them leaves again before app_server goes.
        p.server(vec![p.enter(11, 13), p.enter(12, 13), p.ev(12, "leave", vec![]), p.delete_id(13)]);

        // B (14) is destroyed while app_server's pointer enter into it is
        // on its way.
        p.program(vec![p.make("create_surface", 14)]);
        p.program(vec![p.req(14, "destroy", vec![])]);
        p.server(vec![p.enter(9, 14), p.delete_id(14)]);

        // C (15) lives, and has the keyboard now.
        p.program(vec![p.make("create_surface", 15)]);
        p.server(vec![p.enter(7, 15)]);

        let told = p.restart();
        let named = |id: u32| told.iter().filter(|m| m.args.iter().any(|a| matches!(a, Arg::Object(o) if *o == id))).map(|m| (m.id, m.op)).collect::<Vec<_>>();
        assert_eq!(named(13), [], "an event named A, which the program destroyed");
        assert_eq!(named(14), [], "an event named B, which the program destroyed");
        assert_eq!(named(15), [(7, event(p.kinds[&7], "leave"))], "the keyboard leaves C, which the program still has");
        let to = |dev: u32| told.iter().filter(|m| m.id == dev).map(|m| m.op).collect::<Vec<_>>();
        let leave = event(p.kinds[&10], "leave");
        assert_eq!(to(10), [leave], "the drag over A, which the program destroyed, ends with its data device's leave");
        assert_eq!(to(11), [leave], "so does a drag whose enter came while A's destroy was on its way");
        assert_eq!(to(12), [] as [u16; 0], "a drag that has left heard a second leave");
    }

    /// A window whose keys were all its own hears that they no longer are
    /// as app_server goes. The next one says `active` where they are
    /// again, and nothing where the person refuses. (After a crash they
    /// are asked again.) The window went on taking Olo's keys for its own.
    #[test]
    fn keyboard_capture_ends_with_the_app_server_that_gave_it() {
        for phase in [Phase::Live, Phase::Configure] {
            let mut p = Input::new();
            p.bind(b"zwp_keyboard_shortcuts_inhibit_manager_v1", 1, 7);
            p.program(vec![p.make("create_surface", 8)]);
            p.program(vec![p.req(7, "inhibit_shortcuts", vec![Arg::NewId(9), Arg::Object(8), Arg::Object(4)])]);
            p.client.phase = phase;
            p.server(vec![p.ev(9, "active", vec![])]);
            let told: Vec<u16> = p.restart().iter().filter(|m| m.id == 9).map(|m| m.op).collect();
            assert_eq!(told, [event(p.kinds[&9], "inactive")]);
        }
    }

    /// When app_server goes away, only a device the program still has
    /// hears a leave. Once a released device's delete_id has come, the
    /// program can give its id to another object, which would hear the
    /// leave instead, naming a surface it never entered. If the released
    /// device was a drag over a surface the program has since destroyed,
    /// the leave names a surface libwayland no longer knows, which is
    /// fatal.
    #[test]
    fn leaves_at_a_restart_go_only_to_devices_the_program_still_has() {
        let mut p = Input::new();
        // Surfaces A 7 and B 8, data devices 9 and 10, pointer 11.
        p.program(vec![p.make("create_surface", 7), p.make("create_surface", 8), p.make("get_data_device", 9), p.make("get_data_device", 10), p.make("get_pointer", 11)]);

        // A drag over A stays noted when the program destroys A, until the
        // program releases the drag's data device. Once the device's
        // delete_id has come, the program gives its id to a text input.
        p.server(vec![p.enter(9, 7)]);
        p.program(vec![p.req(7, "destroy", vec![])]);
        p.server(vec![p.delete_id(7)]);
        p.program(vec![p.req(9, "release", vec![])]);
        p.server(vec![p.delete_id(9)]);
        p.program(vec![p.make("get_text_input", 9)]);

        // The program releases data device 10 and the pointer while
        // app_server's enters into B are on their way, then gives their
        // ids to a pointer and a keyboard.
        p.program(vec![p.req(10, "release", vec![]), p.req(11, "release", vec![])]);
        p.server(vec![p.enter(10, 8), p.enter(11, 8), p.delete_id(10), p.delete_id(11)]);
        p.program(vec![p.make("get_pointer", 10), p.make("get_keyboard", 11)]);

        let told: Vec<(u32, u16)> = p.restart().iter().filter(|m| (9..=11).contains(&m.id)).map(|m| (m.id, m.op)).collect();
        assert_eq!(told, [], "an object given a released device's id heard that device's leave");
    }

    /// app_server ends a connection that leaves too much of what it says
    /// unread, and the proxy can be busy with another program's replay. A
    /// program open for days had used thousands of ids, and lost its
    /// connection to the answers.
    #[test]
    fn a_replay_makes_a_programs_ids_a_few_at_a_time() {
        let mut p = Input::new();
        let disp = ifs::display();
        let answers = |ids: &[u32]| -> Vec<Msg> {
            let done = |id| Msg::new(id, event(Client::callback_iface(), "done"), vec![Arg::Uint(0)]);
            ids.iter().flat_map(|&id| [done(id), Msg::new(1, event(disp, "delete_id"), vec![Arg::Uint(id)])]).collect()
        };
        let used: Vec<u32> = (7..=5000).collect();
        for ids in used.chunks(500) {
            p.program(ids.iter().map(|&id| p.req(1, "sync", vec![Arg::NewId(id)])).collect());
            p.server(answers(ids));
        }

        p.restart();
        p.up = reconnect(&mut p.client, 202);
        let mut made: Vec<u32> = Vec::new();
        loop {
            p.client.up.as_mut().unwrap().flush().unwrap();
            let asked = drain_messages(&mut p.up, |_| disp);
            let ids: Vec<u32> = asked.iter().filter(|m| m.op == request(disp, "sync")).map(|m| m.new_id().unwrap()).collect();
            // A `done` and a `delete_id`, 12 bytes each.
            let unread = ids.len() * 24;
            assert!(unread <= 64 << 10, "{unread} bytes of answers to read at once");
            made.extend(&ids);
            if asked.iter().any(|m| m.op == request(disp, "get_registry")) {
                break;
            }
            assert!(!ids.is_empty(), "the replay stopped after id {:?}", made.last());
            p.server(answers(&ids));
        }
        // (The last is the replay's own, after the registry.)
        made.pop();
        assert!(made.into_iter().eq(2..=5000), "every id is made once, in order");
    }

    /// The app_server that drops a program in the middle of its replay is
    /// there for the next try. It was taken for the old one on its way
    /// out, and the program closed after 30 seconds of trying.
    #[test]
    fn a_program_dropped_during_its_replay_is_replayed_on_the_same_app_server() {
        let mut p = Input::new();
        let (disp, reg) = (ifs::display(), p.kinds[&2]);
        p.restart();
        drop(reconnect(&mut p.client, 202));
        assert!(p.client.lost());
        let since = p.client.down_since;

        let mut up = restart_with_globals(&mut p.client, 202, disp, reg, &[(1, b"wl_compositor", 4)]);
        let kinds = &p.kinds;
        let asked = drain_messages(&mut up, |id| kinds.get(&id).copied().unwrap_or(reg));
        assert!(asked.iter().any(|m| m.new_id() == Some(3)), "the program's compositor is bound again");

        // One that drops it every time has no longer than one that is away.
        assert!(p.client.lost());
        assert_eq!(p.client.down_since, since);
    }

    /// app_server says what a program did wrong and hangs up. Met in
    /// writing to it, that looked like a restart, and the error was never
    /// logged.
    #[test]
    fn an_error_is_heard_when_writing_finds_app_server_gone() {
        let mut p = Input::new();
        p.up.send(Msg::new(1, event(ifs::display(), "error"), vec![Arg::Object(3), Arg::Uint(0), Arg::Str(Some(b"invalid method".to_vec()))]));
        p.up.flush().unwrap();
        p.up = Conn::none();
        p.program(vec![p.make("create_surface", 7)]);
        assert!(crate::flush_upstream(&mut p.client).is_err(), "the program goes on after an error that ended it");
    }
}
