//! The display thread: the program's one connection to app_server, and
//! where its windows are drawn.
//!
//! On BeOS every window had two threads: the program's, which ran its
//! looper, and one in app_server, which drew what the program's sent it
//! and went on moving and showing the window while the program's was
//! busy. This thread is the second of those, kept on the program's side
//! (windows are Wayland surfaces: a program draws its own). It reads the
//! connection (input, sizes, frame callbacks) and hands each window's
//! looper what is its; it keeps what each window last showed (its
//! [`crate::stage::Stage`]: every view's drawing, where it is, what
//! scrolls) and draws frames from that, so a window goes on scrolling
//! and animating at the display's rate while its looper works.
//!
//! Nothing a program writes runs here: only the kit. Other threads reach
//! it with [`Display::post`], which never waits.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

use anyhow::Result;
use olo_app::Messenger;
use olo_sync::Mutex;

use crate::{
    HeadlessClient, LinuxClient, LinuxCommon, PlatformDisplay, PlatformWindow, TextSystem, WaylandClient, WindowId, WindowParams,
    stage::{Stage, WindowLink},
};

/// Something for the display thread to do.
pub(crate) type Command = Box<dyn FnOnce(&mut OnDisplay) + Send>;

/// What the display thread tells the program as a whole (its app
/// looper).
#[derive(Clone, Debug)]
pub(crate) enum DisplayEvent {
    /// A display came, went or changed.
    DisplaysChanged,
    /// The connection to app_server is gone (it restarted): the program
    /// starts again with its state.
    CompositorLost,
    /// What's on the clipboard changed.
    ClipboardChanged,
    /// The keyboard's layout changed.
    KeyboardLayoutChanged,
    /// What happened to the session lock (`lock_session`).
    SessionLock(crate::SessionLockEvent),
    /// Deskbar's Close All asked to close these windows of the program's
    /// as one act (`on_close_all_requested`).
    CloseAll(Vec<WindowId>),
    /// The session is about to end, or no longer is
    /// (`on_session_ending`).
    SessionEnd(crate::SessionEndEvent),
}

/// A session can end or app_server can restart before the app starts
/// listening. Keep those events in order for the first listener.
pub(crate) struct Events<T> {
    to: Option<T>,
    held: Vec<DisplayEvent>,
}

impl<T> Events<T> {
    fn tell(&mut self, event: DisplayEvent, send: impl Fn(&T, DisplayEvent)) {
        match (&self.to, event) {
            (Some(to), event) => send(to, event),
            (None, event @ (DisplayEvent::SessionEnd(_) | DisplayEvent::CompositorLost)) => self.held.push(event),
            // (Nobody yet: what the program reads as it starts covers the
            // rest.)
            (None, _) => {}
        }
    }

    fn set(&mut self, to: Option<T>, send: impl Fn(&T, DisplayEvent)) {
        self.to = to;
        if let Some(to) = &self.to {
            for event in self.held.drain(..) {
                send(to, event);
            }
        }
    }
}

pub(crate) enum Client {
    Wayland(WaylandClient),
    Headless(HeadlessClient),
}

impl Client {
    pub(crate) fn with_common<R>(&self, f: impl FnOnce(&mut LinuxCommon) -> R) -> R {
        match self {
            Client::Wayland(c) => c.with_common(f),
            Client::Headless(c) => c.with_common(f),
        }
    }

    pub(crate) fn open_window(&self, id: WindowId, params: WindowParams) -> Result<Box<dyn PlatformWindow>> {
        match self {
            Client::Wayland(c) => c.open_window(id, params),
            Client::Headless(c) => {
                let title: Option<&str> = params.titlebar.as_ref().and_then(|t| t.title.as_ref()).map(|t| t.as_ref());
                if let Some(title) = title.filter(|title| refused(title)) {
                    anyhow::bail!("the headless display refused the window “{title}”, as a test asked");
                }
                c.open_window(id, params)
            }
        }
    }

    pub(crate) fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        match self {
            Client::Wayland(c) => c.displays(),
            Client::Headless(c) => c.displays(),
        }
    }

    /// The Wayland client, when there's a compositor.
    pub(crate) fn wayland(&self) -> Option<&WaylandClient> {
        match self {
            Client::Wayland(c) => Some(c),
            Client::Headless(_) => None,
        }
    }

    fn run(&self) {
        match self {
            Client::Wayland(c) => LinuxClient::run(c),
            Client::Headless(c) => LinuxClient::run(c),
        }
    }
}

/// What lives on the display thread.
pub(crate) struct OnDisplay {
    pub(crate) client: Rc<Client>,
    pub(crate) stages: HashMap<WindowId, Rc<Stage>>,
    /// Each window open that closes with its parent
    /// (`WindowSpec::closes_with_parent`), and the parent it names now.
    pub(crate) follows: HashMap<WindowId, Follows>,
    /// Each window (not a popup) that belongs to the window it was opened
    /// from (`open_window_here`), and that window: its looper closes it
    /// as it ends its owner.
    pub(crate) owned_by: HashMap<WindowId, WindowId>,
}

/// A window that closes with the window it names as its parent: which
/// that is now, if any (set as it opened, and by
/// [`OnDisplay::give_parent`]), and whether its close is on its way.
pub(crate) struct Follows {
    parent: Option<WindowId>,
    looper: olo_app::LooperHandle,
    closing: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("the parent window has closed")]
pub(crate) struct ParentClosed;

impl OnDisplay {
    pub(crate) fn open_window(&mut self, id: WindowId, params: WindowParams, link: WindowLink) -> Result<crate::stage::Opened> {
        let (fullscreen, on) = (params.fullscreen, params.fullscreen_on.clone());
        // (It follows the window it names as it opens, if any: the one it
        // was opened from, or the one with the keyboard for one opened on
        // its own. With no display server to name it to, the one it was
        // opened from, while that is open here.)
        let follows = params.closes_with_parent.then(|| match self.client.wayland() {
            Some(c) => c.parent_for(&params),
            None => params.opener.filter(|opener| !params.no_parent && self.stages.get(opener).is_some_and(|stage| !stage.is_closed())),
        });
        // The owner may have closed while the dialog's looper started.
        // A dependent dialog must not outlive it, even for its first frame.
        if params.independent && follows == Some(None) {
            return Err(ParentClosed.into());
        }
        let owner =
            params.opener.filter(|_| !params.independent && !params.closes_with_parent && matches!(params.kind, crate::WindowKind::Normal | crate::WindowKind::Floating | crate::WindowKind::PopUp));
        let looper = link.looper.clone();
        let window = self.client.open_window(id, params)?;
        // (Asked for with its first commit: app_server gives it the
        // whole display as its first size. The spec said so and
        // nothing asked: Setup opened as a window.)
        if fullscreen {
            window.fill_display(on.as_deref());
        }
        let (stage, opened) = Stage::new(id, window, link);
        self.stages.insert(id, stage);
        if let Some(parent) = follows {
            self.follows.insert(id, Follows { parent, looper, closing: false });
        }
        if let Some(owner) = owner {
            self.owned_by.insert(id, owner);
        }
        Ok(opened)
    }

    /// Window `id` has gone from here: each window that closes with it as
    /// its parent now is closed (on its own looper), and is given no other
    /// parent after (`give_parent`). Decided here, in the order the display
    /// thread does things, so a parent given just before counts and one
    /// given after doesn't.
    pub(crate) fn window_gone(&mut self, id: WindowId) {
        self.follows.remove(&id);
        self.owned_by.remove(&id);
        self.close_with(id);
    }

    /// The windows that go with window `id`, whose surface has just gone:
    /// each that closes with it (`Follows`), its looper told to close it,
    /// and each it owns, which its looper closes as it ends `id`. Their
    /// surfaces go now, in this task, after `id`'s and each before the
    /// ones over it, without waiting for their loopers' turns: the display
    /// server is sent their ends right after `id`'s. Their loopers end the
    /// rest (`close_surface`, which finds the surface gone).
    fn close_with(&mut self, id: WindowId) {
        let mut going = Vec::new();
        for (&child, f) in self.follows.iter_mut().filter(|(_, f)| f.parent == Some(id) && !f.closing) {
            f.closing = true;
            tracing::info!(window = ?child, parent = ?id, "its parent closed: it closes too");
            f.looper.post(move |looper| {
                crate::window::with_window(looper, child, |cx| cx.close_window());
            });
            going.push(child);
        }
        going.extend(self.owned_by.iter().filter(|&(_, &owner)| owner == id).map(|(&child, _)| child));
        for child in going {
            self.owned_by.remove(&child);
            if let Some(stage) = self.stages.get(&child) {
                stage.close();
            }
            self.close_with(child);
        }
    }

    /// Window `child` names `parent` as its parent now, if both are open
    /// here and `child` isn't closing with the parent it had: a window that
    /// closes with its parent (`Follows`) closes with this one from now on,
    /// whether it named another or none. Only such a window is given
    /// another, and one naming `parent` already is left as it is
    /// (app_server would take a parent named again as a new one: no
    /// longer centred).
    pub(crate) fn give_parent(&mut self, child: WindowId, parent: WindowId) -> bool {
        let Some(f) = self.follows.get(&child) else { return false };
        if f.closing || !self.stages.get(&parent).is_some_and(|stage| !stage.is_closed()) {
            return false;
        }
        if f.parent == Some(parent) {
            return true;
        }
        let Some(c) = self.client.wayland() else { return false };
        if !c.set_parent(child, Some(parent)) {
            return false;
        }
        if let Some(f) = self.follows.get_mut(&child) {
            f.parent = Some(parent);
        }
        true
    }

    pub(crate) fn stage(&self, id: WindowId) -> Option<Rc<Stage>> {
        self.stages.get(&id).cloned()
    }

    /// A place of a group raised as one act that no window will take
    /// (its window closed, or failed to open, or its place was dropped).
    pub(crate) fn raise_group_skip(&self, at: crate::raise::RaiseAt) {
        if let Some(c) = self.client.wayland() {
            c.raise_group_skip(at);
        }
    }

    /// A place whose window was added (`PlatformWindow::raise_add`)
    /// settled now.
    pub(crate) fn raise_group_settled(&self, at: crate::raise::RaiseAt) {
        if let Some(c) = self.client.wayland() {
            c.raise_group_skip(at);
        }
    }

    /// How many places the group has: every window is named.
    pub(crate) fn raise_group_count(&self, group: u64, count: u32) {
        if let Some(c) = self.client.wayland() {
            c.raise_group_count(group, count);
        }
    }

    /// What the group of place `at` kept before any of its places
    /// reached the display thread (`RaisePlace::take`).
    pub(crate) fn raise_group_told(&self, at: crate::raise::RaiseAt, told: crate::raise::Told) {
        if let Some(c) = self.client.wayland() {
            c.raise_group_told(at, told);
        }
    }

    /// Every window goes (the program is quitting).
    pub(crate) fn close_all(&mut self) {
        self.stages.clear();
        self.follows.clear();
        self.owned_by.clear();
    }

    /// Ends the display thread's loop (the program is quitting).
    pub(crate) fn stop(&mut self) {
        self.client.with_common(|common| {
            common.quitting = true;
            common.signal.stop();
        });
    }

    /// Ends the display thread's loop, unless what's on the clipboard is
    /// the program's: then it runs on, with no windows, until that's
    /// gone (taken off, `clipboard::withdraw`, or something else copied),
    /// so what was copied can still be pasted after the program quit.
    /// Whether it runs on. Either way app_server no longer asks it before
    /// the session ends: its windows have gone.
    pub(crate) fn stop_or_linger(&mut self) -> bool {
        let lingers = match &*self.client {
            Client::Wayland(c) => LinuxClient::linger_for_clipboard(c),
            Client::Headless(_) => crate::app::test_linger(),
        };
        #[cfg(target_os = "linux")]
        let stops_itself = crate::platform::session_end_let_go(!lingers);
        #[cfg(not(target_os = "linux"))]
        let stops_itself = false;
        if !lingers && !stops_itself {
            self.stop();
        }
        lingers
    }
}

thread_local! {
    static ON_DISPLAY: RefCell<Option<OnDisplay>> = const { RefCell::new(None) };
}

/// The display thread, as other threads know it.
pub(crate) struct Display {
    commands: calloop::channel::Sender<Command>,
    ending: Mutex<Option<Ending>>,
    lost: AtomicBool,
    /// The program's text system (fonts, shaping, glyphs): one, shared by
    /// every window's looper.
    pub(crate) text_system: Arc<TextSystem>,
    /// Whether there's a compositor (not a headless run: tests, a
    /// service with no display).
    pub(crate) headless: bool,
    next_window: AtomicU64,
    events: Mutex<Events<Messenger<DisplayEvent>>>,
    /// Every display's bounds, as last heard.
    displays: Mutex<Vec<(Option<String>, crate::Bounds<crate::Pixels>, u64)>>,
}

static DISPLAY: OnceLock<Display> = OnceLock::new();

/// Quit waits for two different events. The compositor deadline only
/// applies until dispatch ends. Native cleanup must finish before exit.
struct Ending {
    interrupt: Box<dyn FnOnce() + Send>,
    stopped: mpsc::Receiver<()>,
    released: mpsc::Receiver<()>,
    thread: std::thread::JoinHandle<()>,
}

/// The titles of windows the headless display refuses, one window each
/// ([`refuse_headless_window`]).
static REFUSED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// For a test of what a program does when a window can't be made: the
/// next window titled `title` that the headless display is asked for is
/// refused, as a compositor that couldn't make it would refuse it, and
/// its view is never built. Each call refuses one window. A program with
/// a compositor is never refused one.
pub fn refuse_headless_window(title: impl Into<String>) {
    REFUSED.lock().unwrap_or_else(|e| e.into_inner()).push(title.into());
}

/// Whether a window titled `title` is one a test asked to refuse, taking
/// that one refusal if so.
fn refused(title: &str) -> bool {
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    let found = refused.iter().position(|t| t == title);
    found.map(|i| refused.remove(i)).is_some()
}

/// Whether this program runs an app (`run`, which says so as it
/// begins): only such a one has a compositor. Anything else that asks
/// for the display gets it without one, whatever `WAYLAND_DISPLAY`
/// says: a unit test measuring text, a service laying something out.
/// (Until 2026-11-20 every `cargo test` from a shell with the person's
/// `WAYLAND_DISPLAY` connected its test programs to their compositor
/// and made a GPU context there, every graphics driver on the computer
/// loaded with it: found when NVIDIA's, its card dead, crashed the
/// kit's tests as they exited.)
static RUNS: AtomicBool = AtomicBool::new(false);

/// The program is about to run an app: its display is the compositor's
/// (where there is one). Said first of all, before anything asks for
/// the display; one asked for already, and without a compositor only
/// for that, is a mistake in the program, said plainly rather than
/// left as a program that shows nothing.
pub(crate) fn runs_an_app() {
    RUNS.store(true, Ordering::Release);
}

pub(crate) fn app_display() -> &'static Display {
    let display = display();
    if display.headless && wants_wayland() {
        panic!("the display was asked for before the program's run(), so it has no compositor: call run() first (olo_interface::display)");
    }
    display
}

/// Whether the environment names a compositor to connect to (and
/// nothing asks for none, `OLO_HEADLESS`: the layout lint).
fn wants_wayland() -> bool {
    let named = std::env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty()).or_else(|| std::env::var_os("WAYLAND_SOCKET")).is_some();
    named && std::env::var_os("OLO_HEADLESS").is_none()
}

/// The display thread, started the first time it's asked for.
pub(crate) fn display() -> &'static Display {
    DISPLAY.get_or_init(Display::start)
}

impl Display {
    fn start() -> Display {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (left, stopped) = mpsc::channel();
        let (done, released) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("display".into())
            .spawn(move || {
                // Frames are drawn here: on a fast core at a high clock,
                // not where the scheduler puts a mostly idle thread; and
                // realtime while the program has the keyboard.
                crate::util_floor();
                crate::guard_ui_thread(crate::app::DISPLAY_RT_PRIORITY);
                let client = if RUNS.load(Ordering::Acquire) && wants_wayland() { Client::Wayland(WaylandClient::new()) } else { Client::Headless(HeadlessClient::new()) };
                let headless = matches!(client, Client::Headless(_));
                let (commands, receiver) = calloop::channel::channel::<Command>();
                let run = |command: Command| {
                    ON_DISPLAY.with(|d| {
                        // (Taken out while it runs: a command that ends
                        // in a callback asking for the display finds it
                        // busy rather than borrowed twice.)
                        let taken = d.borrow_mut().take();
                        if let Some(mut on) = taken {
                            command(&mut on);
                            *d.borrow_mut() = Some(on);
                        }
                    })
                };
                match &client {
                    Client::Wayland(c) => c.take_commands(receiver, run),
                    Client::Headless(c) => c.take_commands(receiver, run),
                }
                let text_system = Arc::new(TextSystem::new(client.with_common(|common| common.text_system.clone())));
                let early = client.with_common(|common| {
                    common.callbacks.displays_changed = Some(Box::new(|| {
                        // (Looked at once this turn is over: told of inside a Wayland roundtrip.)
                        display().post(|on| {
                            display().note_displays(on);
                            display().tell(DisplayEvent::DisplaysChanged);
                        });
                    }));
                    common.callbacks.compositor_lost = Some(Box::new(|| {
                        let display = display();
                        display.lost.store(true, Ordering::Release);
                        display.tell(DisplayEvent::CompositorLost);
                    }));
                    common.callbacks.clipboard_changed = Some(Box::new(|| {
                        // (Looked at once this turn is over: what told us may be in the middle of it.)
                        display().post(|on| {
                            crate::clipboard::refresh(on);
                            display().tell(DisplayEvent::ClipboardChanged);
                        });
                    }));
                    common.callbacks.keyboard_layout_change = Some(Box::new(|| display().tell(DisplayEvent::KeyboardLayoutChanged)));
                    // (Wayland's: macOS has no such request.)
                    #[cfg(target_os = "linux")]
                    {
                        common.callbacks.close_group = Some(Box::new(|ids| display().tell(DisplayEvent::CloseAll(ids))));
                        common.callbacks.session_end = Some(Box::new(|event| display().tell(DisplayEvent::SessionEnd(event))));
                        // (What came while the client connected, for
                        // whoever listens first.)
                        std::mem::take(&mut common.callbacks.session_end_early)
                    }
                    #[cfg(not(target_os = "linux"))]
                    Vec::new()
                });
                // (The displays there are as it starts, with it: whoever asks
                // first, a screen saver covering each, gets them all.)
                let displays: Vec<(Option<String>, crate::Bounds<crate::Pixels>, u64)> = client.displays().iter().map(|d| (d.name(), d.bounds(), d.arrival())).collect();
                let signal = client.with_common(|common| common.signal.clone());
                #[cfg(target_os = "linux")]
                let disconnect = client.wayland().map(WaylandClient::disconnect_on_timeout);
                let interrupt: Box<dyn FnOnce() + Send> = Box::new(move || {
                    signal.stop();
                    signal.wakeup();
                    #[cfg(target_os = "linux")]
                    if let Some(disconnect) = disconnect {
                        disconnect();
                    }
                });
                let _ = ready_tx.send((commands, text_system, headless, displays, early, interrupt));
                let client = Rc::new(client);
                ON_DISPLAY.with(|d| *d.borrow_mut() = Some(OnDisplay { client: client.clone(), stages: HashMap::new(), follows: HashMap::new(), owned_by: HashMap::new() }));
                client.run();
                let _ = left.send(());
                // What's left goes with the thread (windows first, then
                // the connection).
                ON_DISPLAY.with(|d| {
                    if let Some(mut on) = d.borrow_mut().take() {
                        on.stages.clear();
                    }
                });
                #[cfg(target_os = "linux")]
                let gpu = client.wayland().and_then(WaylandClient::take_display_gpu);
                drop(client);
                #[cfg(target_os = "linux")]
                if let Some(gpu) = gpu {
                    gpu.release_on_display();
                }
                let _ = done.send(());
            })
            .expect("no thread for the display");
        let (commands, text_system, headless, displays, held, interrupt) = ready_rx.recv().expect("the display thread ended as it began");
        let events = Mutex::new(Events { to: None, held: held.into_iter().map(DisplayEvent::SessionEnd).collect() });
        let ending = Mutex::new(Some(Ending { interrupt, stopped, released, thread }));
        Display { commands, ending, lost: AtomicBool::new(false), text_system, headless, next_window: AtomicU64::new(1), events, displays: Mutex::new(displays) }
    }

    /// Leave the compositor connection open while this app still owns the
    /// clipboard. Otherwise an unresponsive compositor has `most` to reply.
    pub(crate) fn wait_until_ended(&self, most: Option<std::time::Duration>) {
        let Some(Ending { interrupt, stopped, released, thread }) = self.ending.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let stuck = match most {
            Some(wait) => matches!(stopped.recv_timeout(wait), Err(mpsc::RecvTimeoutError::Timeout)),
            None => {
                let _ = stopped.recv();
                false
            }
        };
        if stuck {
            interrupt();
        } else {
            drop(interrupt);
        }
        // The Vulkan loader can unload libraries as it destroys the
        // instance. Running libc exit handlers in parallel can jump into
        // a library that was just unmapped. A hung driver leaves only
        // the kernel to finish after the kit has saved the app's state.
        const DRIVER_GUARD: std::time::Duration = std::time::Duration::from_secs(10);
        if matches!(released.recv_timeout(DRIVER_GUARD), Err(mpsc::RecvTimeoutError::Timeout)) {
            log::error!("the display did not finish shutting down in 10 seconds");
            // SAFETY: _exit takes no pointers and runs no exit callbacks.
            unsafe { libc::_exit(libc::EXIT_FAILURE) };
        }
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }

    /// Every display's bounds, in points, as last heard.
    pub(crate) fn displays(&self) -> Vec<crate::Bounds<crate::Pixels>> {
        self.displays.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(_, bounds, _)| *bounds).collect()
    }

    /// Every display's name (its output's: "eDP-1"), in [`Self::displays`]'
    /// order; None for one that has none yet.
    pub(crate) fn display_names(&self) -> Vec<Option<String>> {
        self.displays.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(name, _, _)| name.clone()).collect()
    }

    /// Every display's name and [`crate::PlatformDisplay::arrival`], in
    /// [`Self::displays`]' order.
    pub(crate) fn display_arrivals(&self) -> Vec<(Option<String>, u64)> {
        self.displays.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(name, _, arrival)| (name.clone(), *arrival)).collect()
    }

    /// Keeps what displays there are now (on the display thread).
    fn note_displays(&self, on: &OnDisplay) {
        let now: Vec<(Option<String>, crate::Bounds<crate::Pixels>, u64)> = on.client.displays().iter().map(|d| (d.name(), d.bounds(), d.arrival())).collect();
        *self.displays.lock().unwrap_or_else(|e| e.into_inner()) = now;
    }

    /// Has the display thread run `f`, after what it was already given.
    /// Never waits. (Dropped if the thread has ended.)
    pub(crate) fn post(&self, f: impl FnOnce(&mut OnDisplay) + Send + 'static) {
        self.try_post(f);
    }

    /// Has the display thread run `f` and waits for what it gives. For
    /// what a window can't go on without (opening it); None if the
    /// thread has ended. The display thread never waits for a looper, so
    /// this can't deadlock, but it's a round trip: not for every frame.
    pub(crate) fn ask<T: Send + 'static>(&self, f: impl FnOnce(&mut OnDisplay) -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |on| {
            let _ = tx.send(f(on));
        });
        rx.recv().ok()
    }

    /// A number for a new window.
    pub(crate) fn next_window_id(&self) -> WindowId {
        WindowId(self.next_window.fetch_add(1, Ordering::Relaxed))
    }

    /// Tell the listener if the session or compositor ended during startup.
    pub(crate) fn set_events(&self, to: Option<Messenger<DisplayEvent>>) {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).set(to, |to, event| {
            to.send(event);
        });
    }

    /// The program has quit, its looper ended: nobody hears any more what
    /// happens to it as a whole, and it agrees to the session's end.
    pub(crate) fn quit(&self) {
        self.set_events(None);
        #[cfg(target_os = "linux")]
        self.post(|_| crate::platform::session_end_quit());
    }

    fn tell(&self, event: DisplayEvent) {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).tell(event, |to, event| {
            to.send(event);
        });
    }

    /// Asks app_server to lock the session; what happens to the lock is
    /// told to the app's looper (with the displays there are then: the
    /// ones to cover).
    pub(crate) fn lock_session(&self) -> Result<()> {
        self.ask(|_| {
            crate::platform::lock_session_on_display(|event| {
                display().post(move |on| {
                    display().note_displays(on);
                    display().tell(DisplayEvent::SessionLock(event));
                });
            })
        })
        .unwrap_or_else(|| Err(anyhow::anyhow!("the display is gone")))
    }

    /// Ends the session lock: sent to app_server before this returns.
    pub(crate) fn unlock_session(&self) {
        let _ = self.ask(|_| crate::platform::unlock_session_on_display());
    }

    /// Opens a window: its surface made, its stage ready for what its
    /// looper commits. Waits for the display thread (a few milliseconds:
    /// the GPU's side of a window is made here).
    pub(crate) fn open_window(&self, id: WindowId, params: WindowParams, link: WindowLink) -> Result<crate::stage::Opened> {
        #[cfg(target_os = "linux")]
        let independent = (!params.closes_with_parent
            && (params.opener.is_none() || params.independent)
            && matches!(params.kind, crate::WindowKind::Normal | crate::WindowKind::Floating | crate::WindowKind::LayerShell))
        .then_some(params.bounds.size);
        if let Some(answer) = self.ask(move |on| on.open_window(id, params, link)) {
            return answer;
        }
        // A disconnect can interrupt startup after the app has handed
        // its drafts to the window builders. Let those views answer the
        // next save request even though there is no surface to draw on.
        #[cfg(target_os = "linux")]
        if let Some(size) = independent
            && self.lost.load(Ordering::Acquire)
            && crate::app::reconnects()
        {
            return Ok(crate::HeadlessWindow::waiting_for_reconnect(size));
        }
        anyhow::bail!("the display thread has ended")
    }

    /// Sends a command whose caller needs to know if the display has gone.
    pub(crate) fn try_post(&self, f: impl FnOnce(&mut OnDisplay) + Send + 'static) -> bool {
        self.commands.send(Box::new(f)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::{SessionEnd, SessionEndEvent};

    /// A cancelled logout and a subsequent restart during startup must
    /// reach the app in order once it starts listening.
    #[test]
    fn the_session_ending_before_the_program_listens_is_kept_for_it() {
        let mut events: Events<RefCell<Vec<DisplayEvent>>> = Events { to: None, held: Vec::new() };
        let send = |to: &RefCell<Vec<DisplayEvent>>, event| to.borrow_mut().push(event);
        events.tell(DisplayEvent::SessionEnd(SessionEndEvent::Ending { serial: 4, why: SessionEnd::LogOut }), send);
        events.tell(DisplayEvent::SessionEnd(SessionEndEvent::Cancelled { serial: 4 }), send);
        events.tell(DisplayEvent::CompositorLost, send);
        events.set(Some(RefCell::new(Vec::new())), send);
        let told = events.to.as_ref().unwrap().borrow();
        assert!(
            matches!(
                told.as_slice(),
                [
                    DisplayEvent::SessionEnd(SessionEndEvent::Ending { serial: 4, why: SessionEnd::LogOut }),
                    DisplayEvent::SessionEnd(SessionEndEvent::Cancelled { serial: 4 }),
                    DisplayEvent::CompositorLost
                ]
            ),
            "the program heard {told:?}"
        );
    }
}
