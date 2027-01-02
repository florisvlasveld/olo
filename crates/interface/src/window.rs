//! A window, on its looper's side: its views, its tree, and what it
//! does between being told something and showing what came of it.
//!
//! BeOS's `BWindow` was a looper with a tree of views. So is this. What
//! the window is told (input from the display thread, messages for its
//! views, timers) is taken one at a time; when the queue is dry the
//! window is *flushed*: views that changed say what they show now, the
//! tree is brought in line, what could have moved is laid out, what
//! changed is drawn, and the lot is committed to the window's stage on
//! the display thread, which shows it. A burst of messages is one
//! flush.

use smallvec::SmallVec;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use olo_app::Looper;
use rustc_hash::FxHashMap;
use slotmap::SlotMap;

use crate::{
    AvailableSpace, Bounds, Modifiers, MouseDownEvent, Pixels, PlatformWindow, Point, ScaledPixels, SharedString, Size, SvgRenderer, TextRendering, TextStyle, WindowId, WindowParams,
    WindowTextSystem,
    display::display,
    element::Motion,
    layout::Layout,
    painter::Gfx,
    point, px, size,
    stage::{Commit, Item, Layer, MotionRegion, Opened, PointerPlace, ScrollReport, WheelKind, WheelRegion, WindowEvent, WindowLink, WindowState},
    tree::{Node, NodeId, NodeKind, ViewId},
    view::{AnyView, Child, Cx, View, ViewSlot},
};

/// Color choices local to a window and the popups it opens. The kit
/// supplies contrast and the current look for unspecified roles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlColors {
    pub menu_highlight: Option<[u8; 3]>,
    pub focus_ring: Option<[u8; 3]>,
}

/// The window currently drawing or handling input on this thread.
pub fn control_colors() -> ControlColors {
    COLORS.get()
}

thread_local! {
    static COLORS: std::cell::Cell<ControlColors> = const {std::cell::Cell::new(ControlColors{menu_highlight:None,focus_ring:None})};
    static TEXT: std::cell::RefCell<Option<Arc<WindowTextSystem>>> = const { std::cell::RefCell::new(None) };
    static SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    static SIZE: std::cell::Cell<Size<Pixels>> = const { std::cell::Cell::new(Size { width: Pixels(0.), height: Pixels(0.) }) };
    /// Something asked the window's size since this was last cleared (a
    /// view's `body`, or what it built: it says what it shows again
    /// when the window is sized).
    static SIZE_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ACTIVE_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// When what the view saying what it shows says of the time stops
    /// being true (`holds_until`): the soonest, since this was cleared.
    static HOLDS_UNTIL: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// How many times the program's windows have asked to come forward
/// (`WindowCx::asked_forward`).
static ASKED_FORWARD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the view whose `body` is running says holds only until `at` (a
/// time said relative to now, "3 min ago", until the next minute): it
/// says what it shows again then, by itself, with no timer of its own;
/// one timer a view, for the soonest of what it said, and nothing while
/// nothing it says would change (Ben, 2026-11-15: times in Agent Screens'
/// sidebar, and other apps', moved on only when clicked). The kit's
/// `ago` says times so. (Said while painting rather than in `body`, it's
/// no one's: say it in `body`.)
pub fn holds_until(at: Instant) {
    HOLDS_UNTIL.with(|h| h.set(Some(h.get().map_or(at, |t| t.min(at)))));
}

/// The size of the window that's being worked on now, on this thread
/// (see [`scale_factor`]): its content, in points. A view whose `body`
/// asks (or builds something that does: a tool bar as long as its
/// window) says what it shows again when the window is sized.
pub fn viewport_size() -> Size<Pixels> {
    SIZE_READ.with(|r| r.set(true));
    SIZE.with(|s| s.get())
}

/// The scale of the window that's being worked on now, on this thread
/// (the one whose view is saying what it shows, or whose handler is
/// running): device pixels to a point. For what's built without the
/// window to hand (an element sized in whole device pixels). A window
/// whose scale changes has every view say what it shows again.
pub fn scale_factor() -> f32 {
    SCALE.with(|s| s.get())
}

/// The calling thread's text system: the program's fonts and glyphs
/// with this thread's own cache of shaped lines (every window on a
/// looper shares it, and so does text measured before anything is
/// drawn: a button sized for its label finds the label shaped already
/// when it draws it).
pub fn thread_text_system() -> Arc<WindowTextSystem> {
    TEXT.with(|t| t.borrow_mut().get_or_insert_with(|| Arc::new(WindowTextSystem::new(display().text_system.clone()))).clone())
}

/// Gives the calling thread a text system of its own, outside any app:
/// for a command that lays text out and prints what came of it, with no
/// window and no display ([`thread_text_system`] is it from now on).
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn set_standalone_text() {
    TEXT.with(|t| *t.borrow_mut() = Some(Arc::new(WindowTextSystem::new(crate::TextSystem::standalone()))));
}

/// The windows on a looper (most loopers have one; a window's menus and
/// tips are windows on its looper too).
#[derive(Default)]
pub(crate) struct Windows {
    map: HashMap<WindowId, Box<WindowCore>>,
    /// The menus in use, each with the window it belongs to. They are out
    /// of `map` until they have handled what they are at.
    menus: Vec<(WindowId, WindowId)>,
    /// Keys already sent to a window when a shortcut opened its dialog.
    opening: Option<(WindowId, WindowId)>,
    /// A popup can close before its last keystrokes reach the looper.
    closing: FxHashMap<WindowId, KeyReturn>,
    hooked: bool,
}

#[derive(Clone, Copy)]
enum KeyReturn {
    Menu(WindowId),
    Text(WindowId, TextTarget),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextTarget {
    node: NodeId,
    handle: Option<u64>,
}

/// Something to do when the next frame starts.
type NextFrame = Box<dyn FnOnce(&mut WindowCx)>;

pub(crate) struct WindowCore {
    pub(crate) id: WindowId,
    pub(crate) nodes: SlotMap<NodeId, Node>,
    pub(crate) views: SlotMap<ViewId, ViewSlot>,
    pub(crate) layout: Layout<NodeId>,
    pub(crate) root: Option<NodeId>,
    pub(crate) root_view: Option<ViewId>,
    /// The view the program knows the window by, if it isn't its first
    /// (a frame round it): what the window's handle reaches, and what
    /// is asked whether the window may close.
    pub(crate) main_view: Option<ViewId>,
    /// How many times it has committed (told the stage what it shows).
    pub(crate) commits: u64,
    /// The window it belongs to (a menu's, a tip's): it closes with it.
    pub(crate) owner: Option<WindowId>,
    /// The field that had the keyboard when the owner opened this window.
    owner_text: Option<TextTarget>,
    in_key_down: bool,
    /// A surface of the desktop's own (a layer's, the lock screen's):
    /// it stays with its display.
    pub(crate) shell: bool,
    /// Drawn where nothing shows it ([`WindowCx::draw_offscreen`]): no
    /// window of the app's to anyone who asks the app about its windows
    /// ([`each`]).
    pub(crate) offscreen: bool,
    /// Its size isn't the compositor's yet (a layer surface stretched
    /// across its output, opened a point square; a lock surface): not
    /// laid out or drawn until it is (`WindowEvent::Sized`). Laid out
    /// at a point square, everything in it was worked out and drawn
    /// once for nothing, and a terminal told its shell two columns.
    pub(crate) awaits_size: bool,
    /// A menu (a popup that takes the keyboard): its owner is as active
    /// as it was while this is open ([`WindowCx::is_window_active`]).
    pub(crate) menu: bool,
    pub(crate) gfx: Gfx,
    /// The window's content, in points.
    pub(crate) size: Size<Pixels>,
    /// The width a wrapping Frame gives to the views inside it.
    pub(crate) content_width: Option<Pixels>,
    pub(crate) title: SharedString,
    active_border: Option<[u8; 3]>,
    control_colors: ControlColors,
    pub(crate) surface_id: Option<u32>,
    /// The display it's on, in points, if that's known.
    pub(crate) display: Option<Bounds<Pixels>>,
    pub(crate) refresh_mhz: u32,
    pub(crate) dirty_views: Vec<ViewId>,
    pub(crate) paint_queue: Vec<NodeId>,
    /// Texts measured anew in the layout under way: drawn again.
    pub(crate) remeasured: Vec<NodeId>,
    /// Something that shows changed: there's a commit to make.
    pub(crate) needs_commit: bool,
    /// Everything that shows, in painting order, as last committed, and
    /// whether it's to be made again (what shows or where changed, not
    /// only what something drew).
    pub(crate) items: Vec<Item>,
    pub(crate) items_stale: bool,
    /// What scrolls, as last committed: the layers (the window first),
    /// where the wheel means something, each scroller's node, and what
    /// is drawn by a scroller (its bars).
    pub(crate) layers: Vec<Layer>,
    pub(crate) wheel: Vec<WheelRegion>,
    /// Where the pointer's moves matter, and whether every move in the
    /// window does (`Commit::motion`).
    pub(crate) motion: Arc<Vec<MotionRegion>>,
    pub(crate) all_motion: bool,
    pub(crate) scrollers: FxHashMap<u64, NodeId>,
    /// What's raised, in painting order, as last listed.
    pub(crate) raised: Vec<NodeId>,
    pub(crate) watchers: Vec<(u64, u8, NodeId)>,
    /// Scrollers that moved (and which ways), whose listeners and watchers haven't heard.
    pub(crate) scroll_changed: Vec<(u64, u8)>,
    /// Scrollers asked to go somewhere once layout is done.
    pub(crate) scroll_asks: Vec<crate::ScrollHandle>,
    /// What the pointer is over may have changed under it (something
    /// scrolled).
    pub(crate) hover_stale: bool,
    /// What heard the pointer come over something that has gone from
    /// under it since: told it left, as the hover is worked out again
    /// (a tip on a Deskbar tray item that went, with the pointer still
    /// where it was, stayed up for good).
    pub(crate) left_behind: Vec<crate::element::Listener<bool>>,
    /// The timers of views that ended (`Cx::every`'s), to be cancelled
    /// once there's a looper to hand (`with_window`): a caret's blink
    /// went on waking the window twice a second after its field's dialog
    /// had closed.
    pub(crate) ended_timers: Vec<olo_app::TimerId>,
    /// Nodes drawn by what can be seen of them.
    pub(crate) by_visible: Vec<NodeId>,
    /// The nodes whose drawings place another program's pictures
    /// (`Painter::place_external`), as they were last drawn.
    pub(crate) with_externals: Vec<NodeId>,
    /// The nodes whose drawings scroll themselves and say where they
    /// are (`Painter::note_scroll`).
    pub(crate) with_scrolls: Vec<NodeId>,
    /// Nodes that hold rows made as they come near what shows.
    pub(crate) row_nodes: Vec<NodeId>,
    /// Nodes layout moved or sized, whose listeners haven't heard.
    pub(crate) bounds_changed: Vec<NodeId>,
    /// Nothing is shown until then (`WindowCx::hold_commit`).
    pub(crate) commit_held: Option<Instant>,
    /// The size last asked of the display (`WindowCx::resize_window`),
    /// until the window is that size.
    pub(crate) size_asked: Option<Size<Pixels>>,
    /// How app_server holds the window.
    pub(crate) state: WindowState,
    /// Layout is to be worked out again though nothing in the tree says
    /// so (the window's size changed).
    pub(crate) relayout: bool,
    /// The next commit is to be drawn whole.
    pub(crate) everything: bool,
    /// When what's being worked on now was first taken.
    pub(crate) started: Option<Instant>,
    /// How long the looper has worked for this window since its last
    /// commit (every turn it took, `with_window`: input, its views'
    /// messages, laying out, painting), and when the turn it's in
    /// began: a frame's `ui` time in its mark. Its work, not how long
    /// ago it began: a new window waits for the compositor to say its
    /// size, a view kept for a frame (`invalidate_at_frame`) for the
    /// frame, and neither is the program's time (a menu's first frame
    /// read 9 to 17 ms, most of it app_server's answer on its way).
    pub(crate) busy: Duration,
    /// The last input from the stage taken (`WindowEvent::Input`'s
    /// number): what's committed says so (`Commit::answered`).
    pub(crate) answered: u64,
    /// Last input already on its way when this window tried to draw.
    flush_after: u64,
    pub(crate) entered: Instant,
    /// When it was made: a pointer it opened under may have been on its
    /// way to click what was there before (`dispatch::ClickGuard`).
    pub(crate) opened_at: Instant,
    /// The pointer has come into it at least once: a guard for a window
    /// that appeared under the pointer is set only then, not as it comes
    /// back after leaving.
    pub(crate) pointer_came: bool,
    /// The last click let go, or the window's opening under the pointer:
    /// what a guarded element's press is checked against.
    pub(crate) guarding: crate::dispatch::Guarding,
    pub(crate) mouse: Point<Pixels>,
    /// The number of the input `mouse` came with (0: one the looper made
    /// itself, `click_at`).
    pub(crate) mouse_from: u64,
    input_key: Option<crate::platform::PhysicalKey>,
    tablet_pressure: Option<f32>,
    compose_alt: crate::platform::AltKeys,
    pub(crate) captured_keys: Vec<(Option<u32>, String)>,
    key_cancel: Option<fn(&mut WindowCx)>,
    /// Where the pointer last moved, kept by the stage: moves that
    /// mattered nowhere weren't sent (`pointer_at`).
    pub(crate) pointer: Arc<PointerPlace>,
    /// The pointer is over the window (or files dragged from elsewhere
    /// are): until it has come, and once it has left, nothing in the
    /// window is under it, wherever it last was.
    pub(crate) pointer_in: bool,
    pub(crate) modifiers: Modifiers,
    /// What the pointer is over, topmost first.
    pub(crate) hovered: Vec<NodeId>,
    /// Files being dragged over the window, from somewhere else: handed
    /// to what they're dropped on (`InteractiveElement::on_drop`).
    pub(crate) dropping: Option<crate::ExternalPaths>,
    /// When the window last asked to come forward
    /// ([`WindowCx::asked_forward`]).
    pub(crate) asked_forward: u64,
    /// What's dragged over the window now (its types and what its
    /// source allows), and what the display thread was last told the
    /// window takes it as (`View::drop_over`).
    pub(crate) drop_offer: Option<crate::DropOffer>,
    pub(crate) drop_accept_sent: Option<Option<crate::platform::DropTarget>>,
    /// What a button went down on, until it's let go.
    pub(crate) pressed: Vec<(NodeId, MouseDownEvent)>,
    pub(crate) focus: Option<NodeId>,
    pub(crate) focus_change: Option<crate::dispatch::FocusChange>,
    /// Ancestors that draw focus on behalf of the keyboard target.
    pub(crate) focus_ancestors: SmallVec<[NodeId; 2]>,
    /// The target may have moved or become hidden. Check its path
    /// after the window has placed all its views.
    pub(crate) focus_path_stale: bool,
    pub(crate) ime_surrounding: Option<Arc<crate::ImeSurrounding>>,
    /// A view to be given the keyboard once it's in the tree.
    pub(crate) pending_focus: Option<ViewId>,
    /// An element (by its focus handle) to be given it once it is.
    pub(crate) pending_focus_handle: Option<u64>,
    /// What had the keyboard as it was taken out of the tree (by its
    /// focus handle): made again in the same pass, it has it still.
    pub(crate) lost_focus: Option<u64>,
    /// The reused node that had focus, and the handle to follow.
    pub(crate) moved_focus: Option<(NodeId, u64)>,
    /// An element to be given it once it's shown, if nothing has it
    /// then.
    pub(crate) fallback_focus: Option<u64>,
    /// What the platform was last told takes typing where the keyboard
    /// is, and what for (`tell_text_input`): None until told at all.
    pub(crate) text_input_told: Option<Option<(crate::tree::NodeId, crate::TextPurpose)>>,
    /// Nodes that hear the pointer anywhere in the window.
    pub(crate) window_listeners: Vec<NodeId>,
    /// The window has the keyboard.
    pub(crate) active: bool,
    pub(crate) closed: bool,
    /// The view will answer this close request after its pending work.
    deferred_close: bool,
    /// Signalled once the display server has seen the window close
    /// (`WindowCx::close_window_seen`).
    close_seen: Vec<std::sync::mpsc::Sender<()>>,
    /// Counted among the program's windows (`app::window_opened`): its
    /// going counts it out.
    counted: bool,
    /// Gone as a window goes ([`WindowCore::end`]): its drop has nothing
    /// left to take down.
    ended: bool,
    /// What's being handed round now may go on to the next that would
    /// take it, and what would happen by default may.
    pub(crate) propagate: bool,
    pub(crate) default_prevented: bool,
    /// The node whose handler is running now.
    pub(crate) current: Option<NodeId>,
    /// How many of its views are in use now (taken out of their slots
    /// while their handler or body runs): none can be read while it is.
    pub(crate) views_out: u32,
    pub(crate) next_frame: Vec<NextFrame>,
    /// What's done once the window has next drawn what changed
    /// (`WindowCx::after_flush`).
    pub(crate) after_flush: Vec<NextFrame>,
    /// What's done once every element a layout moved has heard where it
    /// went (`WindowCx::after_bounds`).
    pub(crate) after_bounds: Vec<NextFrame>,
    /// Views invalidated for the next frame (`Cx::invalidate_at_frame`),
    /// kept while the stage waits to draw one, and since when.
    pub(crate) at_frame: Vec<ViewId>,
    /// A view asked for its next frame as the last one was made, and the
    /// stage is to say when that frame starts. What's kept waits for it.
    frame_asked: bool,
    /// Sight watches marked since the last commit
    /// (`WindowCx::mark_sight`): they go with the next one.
    pub(crate) sight_marks: Vec<u64>,
    /// Its xdg-toplevel-tag words, as last set
    /// (`WindowSpec::toplevel_tag` at first), and those set since the
    /// last commit to go out after a frame of the next
    /// (`WindowCx::set_toplevel_tag_after_frame`).
    pub(crate) toplevel_tag: String,
    pub(crate) tag_after_frame: Option<String>,
    pub(crate) held_since: Option<Instant>,
    pub(crate) pace: Arc<crate::stage::FramePace>,
    /// When what moves with time is drawn again.
    pub(crate) clock: Clock,
    /// The pointer's shape, as last asked for since the pointer came
    /// in (None: not since, so what the compositor shows is whatever the
    /// window it came from asked for: a terminal's I-beam stayed over a
    /// new Deskbar, whose every part wants the arrow the kit took for
    /// granted, 2026-11-17).
    pub(crate) cursor: Option<crate::CursorStyle>,
    /// Scenes let go of, to record into again.
    pub(crate) recycled: Vec<crate::Scene>,
    /// What the kit keeps with the window, one of each type.
    pub(crate) kept: HashMap<std::any::TypeId, Box<dyn std::any::Any>>,
    /// What elements keep with the window by name (`keyed_state`).
    pub(crate) keyed: HashMap<(std::any::TypeId, SharedString), std::rc::Rc<dyn std::any::Any>>,
}

/// What `list_items` makes.
/// How long an offscreen window's drawing must go unchanged (no commit,
/// no resize) before it's drawn ([`WindowCx::draw_offscreen`]).
pub const OFFSCREEN_QUIET: Duration = Duration::from_millis(60);
/// The longest an offscreen window waits for what it shows to settle:
/// drawn then as it is.
pub const OFFSCREEN_DEADLINE: Duration = Duration::from_millis(1500);
/// The longest its frame takes to be read back, after the deadline.
pub const OFFSCREEN_READ: Duration = Duration::from_millis(1500);

/// An offscreen window's wait ([`WindowCx::draw_offscreen`]).
#[derive(Default)]
struct OffscreenWait {
    done: Option<Box<dyn FnOnce(Result<crate::OffscreenPicture, String>, &mut WindowCx)>>,
    opened: Option<Instant>,
    /// Its commits when last looked at.
    commits: u64,
    /// Its frame was asked for.
    asked: bool,
    /// What it shows waits for something (a picture made on a worker): it is drawn once
    /// that comes, or at the deadline ([`WindowCx::hold_offscreen`]).
    held: bool,
}

struct Listing {
    items: Vec<Item>,
    layers: Vec<Layer>,
    wheel: Vec<WheelRegion>,
    motion: Vec<MotionRegion>,
    scrollers: FxHashMap<u64, NodeId>,
    watchers: Vec<(u64, u8, NodeId)>,
    /// A raised pane can itself contain a raised list. Visit each
    /// level in drawing order, including lists discovered along the way.
    raised: SmallVec<[(NodeId, u32); 4]>,
}

/// A node's place in the list of what shows when the list doesn't reach
/// it (what holds it is hidden, or cut away whole): it shows nothing,
/// whatever it draws next.
const UNLISTED: u32 = u32::MAX - 1;
/// The most bytes each side of the caret the input method is told
/// (`WindowCx::set_ime_surrounding`): text-input-v3 takes 4,000 in all.
const SURROUNDING: usize = 256;

/// A window, as whatever is running on its looper is handed it: the
/// window's own state and the looper.
pub struct WindowCx<'a> {
    pub(crate) core: &'a mut WindowCore,
    pub(crate) looper: &'a mut Looper,
}

/// An element in a window's tree, by name: something to draw again
/// (`WindowCx::repaint_node`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeRef(pub(crate) NodeId);

/// A window on the calling looper, as another window there knows it
/// (the owner of a menu or a tip): reached at once, not by a message.
pub struct LocalWindow<V> {
    id: WindowId,
    _view: std::marker::PhantomData<fn() -> V>,
}

impl<V> Clone for LocalWindow<V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V> Copy for LocalWindow<V> {}

impl<V: View> LocalWindow<V> {
    pub fn id(&self) -> WindowId {
        self.id
    }

    /// The same window, its own view taken to be a `T` (what
    /// `WindowCx::set_main_view` named: a window whose first view is a
    /// frame round the view its opener knows it by).
    pub fn retyped<T: View>(self) -> LocalWindow<T> {
        LocalWindow { id: self.id, _view: std::marker::PhantomData }
    }

    /// The window as any thread may know it, `cx` being a window on the
    /// same looper. (Its [`WindowHandle::is_open`] says whether that
    /// looper runs, which another window there keeps running: a closed
    /// one is passed over by what is sent to it.)
    pub fn handle(&self, cx: &WindowCx) -> crate::WindowHandle<V> {
        crate::WindowHandle::on(self.id, cx.looper.handle())
    }

    /// The window `cx` is, whose own view is a `V`: for it to hand to a
    /// window it opens (a submenu, which closes its menu with it).
    pub fn of(cx: &WindowCx) -> LocalWindow<V> {
        LocalWindow { id: cx.core.id, _view: std::marker::PhantomData }
    }

    /// Does something with the window. None if it has closed.
    pub fn with<R>(&self, cx: &mut WindowCx, f: impl FnOnce(&mut WindowCx) -> R) -> Option<R> {
        with_window(cx.looper, self.id, f)
    }

    /// Reaches into the window's own view. None if it has closed.
    pub fn update<R>(&self, cx: &mut WindowCx, f: impl FnOnce(&mut V, &mut Cx<V>) -> R) -> Option<R> {
        with_window(cx.looper, self.id, |window| {
            let view = window.core.main_view.or(window.core.root_view)?;
            window.update_view(view, f)
        })
        .flatten()
    }

    pub fn close(&self, cx: &mut WindowCx) {
        self.with(cx, |window| window.close_window());
    }

    /// Call when a shortcut opens or raises a dialog on the same looper.
    /// Keys already queued behind the shortcut belong to the dialog.
    pub fn take_queued_keys(&self, cx: &mut WindowCx) {
        if !cx.core.in_key_down || cx.core.closed || cx.core.state.hidden {
            return;
        }
        let (from, to) = (cx.core.id, self.id);
        let Some(windows) = cx.looper.state_mut::<Windows>() else { return };
        let Some(child) = windows.map.get_mut(&to).filter(|w| w.owner == Some(from) && !w.closed && !w.state.hidden) else { return };
        child.owner_text = cx.core.focused_text();
        windows.opening = Some((from, to));
        // Let the display finish handing over this batch. If the window
        // manager declines the activation, later typing stays put.
        let handle = cx.looper.handle();
        display().post(move |_| {
            handle.post(move |looper| {
                if let Some(windows) = looper.state_mut::<Windows>()
                    && windows.opening == Some((from, to))
                {
                    windows.opening = None;
                }
            });
        });
    }

    /// Pass a key already queued for the opener to its new dialog while
    /// the keyboard changes hands. The two windows share one event queue.
    pub fn take_key(&self, cx: &mut WindowCx, event: impl crate::KeyEvent) -> bool {
        let input = WindowEvent::Input(event.to_platform_input(), 0, crate::platform::right_control_held(), cx.core.input_key.map(crate::platform::InputDetail::Key));
        if self.with(cx, |window| window.handle(input)).is_none() {
            return false;
        }
        cx.stop_propagation();
        true
    }

    /// Whether it's still open.
    pub fn is_open(&self, cx: &WindowCx) -> bool {
        cx.looper.state::<Windows>().is_some_and(|w| w.map.contains_key(&self.id))
    }
}

/// Does something with a window on this looper (not from inside
/// itself: a window that's taking something is out, and None comes
/// back).
pub(crate) fn with_window<R>(looper: &mut Looper, id: WindowId, f: impl FnOnce(&mut WindowCx) -> R) -> Option<R> {
    let windows = looper.state_mut::<Windows>()?;
    let mut core = windows.map.remove(&id)?;
    let menu = core.owner.filter(|_| core.menu);
    windows.menus.extend(menu.map(|owner| (id, owner)));
    let outer = (SCALE.with(|s| s.replace(core.gfx.scale_factor)), SIZE.with(|s| s.replace(core.size)));
    let previous = COLORS.replace(core.control_colors);
    core.entered = Instant::now();
    let result = f(&mut WindowCx { core: &mut core, looper });
    if let (Some(_), Some(windows)) = (menu, looper.state_mut::<Windows>()) {
        windows.menus.pop();
    }
    core.busy += core.entered.elapsed();
    COLORS.set(previous);
    SCALE.with(|s| s.set(outer.0));
    SIZE.with(|s| s.set(outer.1));
    for timer in core.ended_timers.drain(..) {
        looper.cancel(timer);
    }
    if core.closed {
        // Its own view hears it's going, while there's still a window
        // to hear it in.
        let mut cx = WindowCx { core: &mut core, looper };
        for view in [cx.core.root_view, cx.core.main_view].into_iter().flatten() {
            cx.with_any_view(view, |v, id, cx| v.window_closing(id, cx));
        }
        // A menu gone: its owner says what it shows again (it may no
        // longer be active: the menu was put away by a click elsewhere).
        if let (true, Some(owner)) = (core.menu, core.owner) {
            menu_gone(looper, owner);
        }
        core.end(looper);
    } else if let Some(windows) = looper.state_mut::<Windows>() {
        windows.map.insert(id, core);
    }
    Some(result)
}

/// A menu of window `owner`'s went: once what's running is done, the
/// views of it that show whether it's active say what they show again.
fn menu_gone(looper: &mut Looper, owner: WindowId) {
    looper.after(Duration::ZERO, move |looper| {
        with_window(looper, owner, |cx| {
            let by_it: Vec<ViewId> = cx.core.views.iter().filter(|(_, slot)| slot.reads_active).map(|(id, _)| id).collect();
            for view in by_it {
                cx.core.invalidate_view(view);
            }
        });
    });
}

/// When a window's drawings that move with time are drawn again
/// (`Painter::paint_again_within`): one clock for all of them, so they
/// move together. Each says, as it's drawn, how long until it would look
/// different (a graph: until its samples have moved a device pixel); the
/// clock ticks at the finest of those (a minute across 600 pixels is 10
/// frames a second, not 120 that would draw the same pixels), and each
/// tick draws all that asked. Graphs of many sizes ticking on their own
/// made a frame each (twelve small ones and a large one: twice the
/// frames). It's set going by the frame the drawings went in, so a
/// window that isn't shown (it gets no frames) has no clock; once
/// nothing asks, it stops.
///
/// Only what can be seen is drawn by it: one that asked and is out of
/// sight as it's drawn or at a tick (scrolled out of its list, though
/// its row is kept near what shows; in a tab page not chosen) is set
/// aside, not drawn, and drawn the moment it can be seen again
/// ([`WindowCore::check_visible`], at every scroll and after every
/// flush), when it asks again if it still moves. A working agent's
/// ring in a row scrolled away was drawn ten times a second for no one.
///
/// What it draws is drawn at the moment it last ticked
/// (`Painter::moment`), not at the time it's drawn: drawn again between
/// ticks for another reason, it's the same picture, and makes no frame.
pub(crate) struct Clock {
    /// The finest step asked before the last tick, and since.
    pace: f64,
    finest: f64,
    /// What asked since the last tick, and when the first of it did.
    nodes: Vec<NodeId>,
    asked_at: Option<Instant>,
    /// Waiting for the frame they were drawn in.
    waiting: bool,
    timer: Option<olo_app::TimerId>,
    /// What asked and is out of sight: drawn when it comes into sight,
    /// forgotten when it's gone.
    pub(crate) aside: Vec<NodeId>,
    /// When it last ticked (from the program's first clock): the moment
    /// all that moves with time is drawn at (`Painter::moment`).
    pub(crate) moment: Duration,
}

/// When the program's first window clock started: what every
/// [`Clock::moment`] is counted from, so a ring in one window and a ring
/// in another are at the same place at the same moment.
fn clocks_began() -> Instant {
    static BEGAN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BEGAN.get_or_init(Instant::now)
}

impl Clock {
    fn new() -> Clock {
        let moment = clocks_began().elapsed();
        Clock { pace: f64::MAX, finest: f64::MAX, nodes: Vec::new(), asked_at: None, waiting: false, timer: None, aside: Vec::new(), moment }
    }

    /// A node drawn just now is to be drawn again within `seconds`.
    pub(crate) fn ask(&mut self, node: NodeId, seconds: f64) {
        self.finest = self.finest.min(seconds);
        if !self.nodes.contains(&node) {
            self.nodes.push(node);
        }
        self.asked_at.get_or_insert_with(Instant::now);
    }

    /// A node that asked, out of sight: set aside until it's seen.
    pub(crate) fn set_aside(&mut self, node: NodeId) {
        if !self.aside.contains(&node) {
            self.aside.push(node);
        }
    }
}

/// Does something with a window on a looper, by its number (from a
/// timer or a deferred turn, which have only the looper). None if it
/// has closed, or is the one that's running now.
pub fn with_window_on<R>(looper: &mut Looper, id: WindowId, f: impl FnOnce(&mut WindowCx) -> R) -> Option<R> {
    with_window(looper, id, f)
}

/// Hands a window what the display thread sent it.
pub(crate) fn deliver(looper: &mut Looper, mut id: WindowId, mut event: WindowEvent) {
    use crate::PlatformInput as I;
    if let Some(windows) = looper.state_mut::<Windows>()
        && (windows.opening.is_some() || !windows.closing.is_empty())
    {
        match &mut event {
            WindowEvent::Active(_) | WindowEvent::Input(I::MouseDown(_) | I::CancelPendingKey, ..) | WindowEvent::State(WindowState { hidden: true, .. }) | WindowEvent::Ime(_) => {
                windows.opening = None;
                windows.closing.retain(|_, target| matches!(target, KeyReturn::Menu(_)));
            }
            WindowEvent::Input(I::KeyDown(_) | I::KeyUp(_), number, ..) => {
                if let Some((from, to)) = windows.opening
                    && from == id
                    && let Some(owner) = windows.map.get_mut(&from)
                {
                    // Only the original window can acknowledge this input.
                    owner.answered = owner.answered.max(*number);
                    *number = 0;
                    id = to;
                }
            }
            _ => {}
        }
        if let WindowEvent::Input(I::KeyDown(key), number, false, _) = &mut event
            && !key.is_held
        {
            if matches!(key.keystroke.key.as_str(), "escape" | "left") && !key.keystroke.modifiers.modified() {
                while let Some(KeyReturn::Menu(parent)) = windows.closing.get(&id) {
                    id = *parent;
                    *number = 0;
                }
            } else if let Some(&KeyReturn::Text(owner, node)) = windows.closing.get(&id)
                && !key.keystroke.composing
                && let Some(text) = crate::dispatch::typed_by(&key.keystroke)
            {
                with_window(looper, owner, |cx| {
                    if cx.core.focused_text() == Some(node) {
                        cx.dispatch_ime(crate::ImeInput::InsertText(text));
                    }
                });
                return;
            }
        }
    }
    with_window(looper, id, |cx| cx.handle(event));
}

/// Has `f` run on a view (a message for it, most often).
pub(crate) fn deliver_to_view<V: View>(looper: &mut Looper, window: WindowId, view: ViewId, f: impl FnOnce(&mut V, &mut Cx<V>)) {
    with_window(looper, window, |cx| {
        cx.update_view(view, f);
    });
}

/// [`deliver_to_view`], for a view that may not be a `V` (nothing,
/// then).
pub(crate) fn deliver_to_view_if<V: View>(looper: &mut Looper, window: WindowId, view: ViewId, f: impl FnOnce(&mut V, &mut Cx<V>)) {
    with_window(looper, window, |cx| {
        if cx.read_view::<V>(view).is_some() {
            cx.update_view(view, f);
        }
    });
}

/// Opens a window on this looper, around the view `build` makes.
pub(crate) fn open<V: View>(
    looper: &mut Looper,
    id: WindowId,
    params: WindowParams,
    title: SharedString,
    build: impl FnOnce(&mut Cx<V>) -> V,
    count: Option<crate::app::Asked>,
) -> anyhow::Result<WindowId> {
    let display = display();
    let link = WindowLink { looper: looper.handle(), id };
    let shell = params.layer_shell.is_some() || matches!(params.kind, crate::WindowKind::LayerShell | crate::WindowKind::SessionLock);
    let offscreen = matches!(params.kind, crate::WindowKind::Offscreen { .. });
    let tag = params.toplevel_tag.clone().unwrap_or_default();
    let asked = Instant::now();
    let opened = display.open_window(id, params, link)?;
    if crate::stats::frame_phases() {
        eprintln!("window made in {:.3} ms (its surface and renderer, on the display thread: the looper waited)", asked.elapsed().as_secs_f64() * 1000.0);
    }
    let building = Instant::now();
    let mut core = Box::new(WindowCore::new(id, opened, title));
    core.shell = shell;
    core.offscreen = offscreen;
    core.toplevel_tag = tag;
    install(looper, core, building, build, count);
    Ok(id)
}

fn install<V: View>(looper: &mut Looper, mut core: Box<WindowCore>, building: Instant, build: impl FnOnce(&mut Cx<V>) -> V, count: Option<crate::app::Asked>) {
    {
        let mut cx = WindowCx { core: &mut core, looper };
        let root = cx.new_view(build);
        let view = root.id();
        // (The window owns its own view: it ends with the window.)
        std::mem::forget(root);
        cx.core.root_view = Some(view);
        let node = cx.core.create(crate::Element::new(crate::element::Kind::View(view)), view, None);
        cx.core.root = Some(node);
    }
    // (Making its view is its first frame's work.)
    core.busy = building.elapsed();
    // A window whose looper was started for it has counted since it
    // was asked for, and takes that count over (`app::Asked`). A window
    // opened on a looper that already runs is counted here: it is asked
    // for and built in one turn of that looper.
    core.counted = true;
    match count {
        Some(asked) => asked.taken(),
        None => crate::app::window_opened(),
    }
    if looper.state::<Windows>().is_none() {
        looper.set_state(Windows::default());
    }
    let windows = looper.state_mut::<Windows>().expect("set above");
    windows.map.insert(core.id, core);
    if !windows.hooked {
        windows.hooked = true;
        looper.on_idle(flush_all);
    }
}

/// Does something with every window on a looper; `shown` alone, those
/// that may be seen: never one drawn offscreen
/// ([`WindowCx::draw_offscreen`]). (What is done to every window, a look
/// changed or a picture come, is done to a drawing too, so it is drawn as
/// it says; but nobody sees it, and it is no window of the app's to
/// whoever asks about them: its tree, its review, the windows kept over an
/// upgrade. Reviewed as one, a pin's drawing for its agent was found at
/// fault under each tab the layout lint walked; and each review drew it
/// again, so it settled only between two reviews, or at its deadline.
/// What its own review finds goes to whoever asked for the drawing.)
pub(crate) fn each(looper: &mut Looper, shown: bool, mut f: impl FnMut(&mut WindowCx)) {
    let ids: Vec<WindowId> = looper.state::<Windows>().map(|w| w.map.iter().filter(|(_, core)| !(shown && core.offscreen)).map(|(id, _)| *id).collect()).unwrap_or_default();
    for id in ids {
        with_window(looper, id, &mut f);
    }
}

/// How many windows are on a looper.
pub(crate) fn count(looper: &Looper) -> usize {
    looper.state::<Windows>().map_or(0, |w| w.map.len())
}

/// How long what's invalidated for the next frame is kept when no frame
/// is asked for (the window isn't shown).
const HELD_AT_MOST: Duration = Duration::from_secs(1);

/// Every window on the looper shows what changed (the looper's queue is
/// dry).
fn flush_all(looper: &mut Looper) {
    // Views let go of by their owners end first.
    for (window, view) in crate::view::take_dropped() {
        with_window(looper, window, |cx| cx.core.end_view(view));
    }
    let ids: Vec<WindowId> = looper.state::<Windows>().map(|w| w.map.keys().copied().collect()).unwrap_or_default();
    for id in ids {
        with_window(looper, id, |cx| cx.flush());
    }
}

#[derive(Clone, Copy)]
enum TreeScope {
    Agents,
    Drawing,
}

impl TreeScope {
    fn skips(self, node: &Node) -> bool {
        node.style.visibility == crate::Visibility::Hidden || matches!(self, Self::Agents) && (node.agent_hidden || node.view_agent_hidden)
    }
}

impl WindowCore {
    /// The looper took what it was sent and has nothing for the stage to
    /// show for it (now): a frame the stage kept back for its answer
    /// (`stage::INPUT_HOLD`) is drawn. Nothing is sent unless one is.
    fn nothing_for_the_stage(&mut self) {
        if self.pace.holding.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let (id, upto) = (self.id, self.answered);
            display().post(move |on| {
                if let Some(stage) = on.stage(id) {
                    stage.input_answered(upto);
                }
            });
        }
    }

    fn new(id: WindowId, opened: Opened, title: SharedString) -> WindowCore {
        let text_system = thread_text_system();
        let gfx = Gfx {
            scale_factor: opened.scale,
            rem_size: px(16.),
            text_rendering: opened.text_rendering,
            text_system,
            sprite_atlas: opened.atlas,
            svg_renderer: SvgRenderer::new(Arc::new(())),
            glyph_memo: FxHashMap::default(),
            outlines: Default::default(),
            text_style: TextStyle::default(),
            ext: None,
        };
        WindowCore {
            id,
            nodes: SlotMap::with_key(),
            views: SlotMap::with_key(),
            layout: Layout::new(),
            root: None,
            root_view: None,
            main_view: None,
            commits: 0,
            owner: None,
            owner_text: None,
            in_key_down: false,
            shell: false,
            offscreen: false,
            awaits_size: opened.awaits_size,
            menu: false,
            gfx,
            size: opened.size,
            content_width: None,
            title,
            active_border: None,
            control_colors: ControlColors::default(),
            surface_id: opened.surface_id,
            display: opened.display,
            refresh_mhz: opened.refresh_mhz,
            dirty_views: Vec::new(),
            paint_queue: Vec::new(),
            remeasured: Vec::new(),
            needs_commit: true,
            items: Vec::new(),
            items_stale: true,
            layers: Vec::new(),
            raised: Vec::new(),
            wheel: Vec::new(),
            motion: Arc::default(),
            all_motion: false,
            scrollers: FxHashMap::default(),
            watchers: Vec::new(),
            scroll_changed: Vec::new(),
            scroll_asks: Vec::new(),
            hover_stale: false,
            left_behind: Vec::new(),
            ended_timers: Vec::new(),
            by_visible: Vec::new(),
            with_externals: Vec::new(),
            with_scrolls: Vec::new(),
            row_nodes: Vec::new(),
            bounds_changed: Vec::new(),
            commit_held: None,
            size_asked: None,
            state: WindowState::default(),
            relayout: true,
            everything: true,
            started: Some(Instant::now()),
            busy: Duration::ZERO,
            answered: 0,
            flush_after: 0,
            entered: Instant::now(),
            opened_at: Instant::now(),
            pointer_came: false,
            guarding: Default::default(),
            mouse: Point::default(),
            mouse_from: 0,
            input_key: None,
            tablet_pressure: None,
            compose_alt: Default::default(),
            captured_keys: Vec::new(),
            key_cancel: None,
            pointer: opened.pointer,
            pointer_in: false,
            modifiers: Modifiers::default(),
            hovered: Vec::new(),
            dropping: None,
            asked_forward: 0,
            drop_offer: None,
            drop_accept_sent: None,
            pressed: Vec::new(),
            focus: None,
            focus_change: None,
            focus_ancestors: SmallVec::new(),
            focus_path_stale: false,
            ime_surrounding: None,
            pending_focus: None,
            pending_focus_handle: None,
            lost_focus: None,
            moved_focus: None,
            fallback_focus: None,
            text_input_told: None,
            window_listeners: Vec::new(),
            active: false,
            closed: false,
            deferred_close: false,
            close_seen: Vec::new(),
            counted: false,
            ended: false,
            propagate: true,
            default_prevented: false,
            current: None,
            views_out: 0,
            next_frame: Vec::new(),
            after_flush: Vec::new(),
            after_bounds: Vec::new(),
            at_frame: Vec::new(),
            frame_asked: false,
            sight_marks: Vec::new(),
            toplevel_tag: String::new(),
            tag_after_frame: None,
            held_since: None,
            pace: opened.pace,
            clock: Clock::new(),
            cursor: None,
            recycled: Vec::new(),
            kept: HashMap::new(),
            keyed: HashMap::new(),
        }
    }

    pub(crate) fn invalidate_view(&mut self, view: ViewId) {
        if let Some(slot) = self.views.get_mut(view)
            && !slot.dirty
        {
            slot.dirty = true;
            self.dirty_views.push(view);
        }
    }

    /// What `view` shows changed, and is wanted in the next frame drawn,
    /// no sooner (`Cx::invalidate_at_frame`).
    pub(crate) fn invalidate_view_at_frame(&mut self, view: ViewId) {
        if self.views.get(view).is_some_and(|slot| !slot.dirty) && !self.at_frame.contains(&view) {
            self.at_frame.push(view);
        }
    }

    /// What was kept for the next frame is laid out and drawn now, if a
    /// frame can be drawn now (`due`: the stage says so, or the window is
    /// about to be read), or it has been kept long enough; else the stage
    /// is told there is something. The stage of a window out of sight is
    /// told nothing, since it can't draw a frame.
    fn release_at_frame(&mut self, due: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        if self.at_frame.is_empty() {
            return;
        }
        let pace = &self.pace;
        let now = due
            || pace.unpaced
            // (Something else is laid out now: what's kept goes with
            // it, not a frame behind it.)
            || !self.dirty_views.is_empty()
            // (A window that isn't shown is never asked for a frame, and
            // what watches it, an agent reading it, isn't left with what
            // it showed then for ever.)
            || self.held_since.is_some_and(|since| since.elapsed() >= HELD_AT_MOST)
            // (A window out of sight waits for that second whatever its
            // stage says. The stage can't draw there, and clears `waiting`
            // after every commit. With `held` set it would also ask for
            // what's kept after each frame it failed to draw.)
            || (!self.state.hidden
                // (A view asked in its own `body`, and the stage says when
                // the frame it asked for starts. The stage clears `waiting`
                // before that if it has nothing to draw, and then any
                // message would have the view made again too soon.)
                && !self.frame_asked
                && (!pace.waiting.load(SeqCst) || {
                    pace.held.store(true, SeqCst);
                    // (The stage began a frame just then, and never saw
                    // that: taken back, unless it did after all and asks.)
                    !pace.waiting.load(SeqCst) && pace.held.swap(false, SeqCst)
                }));
        if now {
            self.held_since = None;
            self.frame_asked = false;
            for view in std::mem::take(&mut self.at_frame) {
                self.invalidate_view(view);
            }
        } else {
            self.held_since.get_or_insert_with(Instant::now);
        }
    }

    /// A view's owner let go of it: it and what it showed are gone.
    fn end_view(&mut self, view: ViewId) {
        let Some(slot) = self.views.remove(view) else { return };
        self.ended_timers.extend(slot.timers.iter().copied().chain(slot.wakes.map(|(_, t)| t)));
        if let Some(root) = slot.root
            && let Some(node) = self.nodes.get_mut(root)
        {
            node.view_root = None;
            let parent = node.parent;
            if let Some(parent) = parent
                && let Some(p) = self.nodes.get_mut(parent)
            {
                p.children.retain(|c| *c != root);
                let layouts: Vec<_> = p.children.clone().iter().map(|c| self.nodes[*c].layout).collect();
                let layout = self.nodes[parent].layout;
                self.layout.set_children(layout, &layouts);
            }
            self.destroy(root);
        }
        // (Dropping the view drops the children it owned: they end at
        // the next flush.)
        drop(slot);
    }

    /// A popup can return ordinary text only to the same visible field.
    fn focused_text(&self) -> Option<TextTarget> {
        if self.closed || self.state.hidden || self.pending_focus.is_some() || self.pending_focus_handle.is_some() {
            return None;
        }
        let id = self.focus?;
        let field = self.nodes.get(id)?.inter.as_ref()?;
        (!field.disabled && field.text_input.is_some() && field.text_purpose == crate::TextPurpose::Normal && self.is_shown(id)).then_some(TextTarget { node: id, handle: field.focus_handle })
    }

    fn node_for_focus(&self, handle: u64) -> Option<NodeId> {
        self.nodes.iter().find(|(id, n)| n.inter.as_ref().is_some_and(|i| i.focus_handle == Some(handle) && !i.disabled) && self.is_shown(*id)).map(|(id, _)| id)
    }

    /// The first node under `id` (or it) that can have the keyboard, among
    /// what's shown: none if it or what holds it is hidden (a tab's page
    /// not chosen is laid out all the same), and none in a hidden part of
    /// it. A view asked to take
    /// the keyboard (`focus_view`, then while it waits) takes it only
    /// there: a field turned on in a page not showing took the keyboard
    /// from the window's fallback, and keys went to it unseen (Astra's
    /// review, 2026-11-29).
    pub(crate) fn first_focusable_shown(&self, id: NodeId) -> Option<NodeId> {
        fn within(core: &WindowCore, id: NodeId) -> Option<NodeId> {
            let node = core.nodes.get(id)?;
            if node.style.visibility == crate::Visibility::Hidden {
                return None;
            }
            if node.inter.as_ref().is_some_and(|i| i.focusable && !i.disabled) {
                return Some(id);
            }
            node.children.iter().find_map(|child| within(core, *child))
        }
        if !self.is_shown(id) {
            return None;
        }
        within(self, id)
    }

    /// Whether a node is in what the window shows (not in a view that
    /// isn't placed anywhere now).
    pub(crate) fn is_attached(&self, id: NodeId) -> bool {
        let mut at = Some(id);
        while let Some(id) = at {
            if Some(id) == self.root {
                return true;
            }
            at = self.nodes.get(id).and_then(|n| n.parent);
        }
        false
    }

    /// In the window and shown: attached, and nothing holding it hidden
    /// (`invisible`), as a tab view's pages not chosen are. What is hidden
    /// is no tab stop, takes no click and hears no key of the window's.
    pub(crate) fn is_shown(&self, id: NodeId) -> bool {
        let mut at = Some(id);
        while let Some(id) = at {
            let Some(node) = self.nodes.get(id) else { return false };
            if node.style.visibility == crate::Visibility::Hidden {
                return false;
            }
            if Some(id) == self.root {
                return true;
            }
            at = node.parent;
        }
        false
    }

    /// The tree as layout left it, to stderr (`OLO_DUMP_LAYOUT=1`): each
    /// node's kind, where it is in what holds it and in the window (in
    /// points), and the size and position its style asks for. For when
    /// something is in the wrong place and the agent tree doesn't say
    /// why.
    fn dump(&self, id: NodeId, depth: usize) {
        let node = &self.nodes[id];
        let (rel, _) = self.layout.placed(node.layout, self.gfx.scale_factor);
        let kind = match &node.kind {
            NodeKind::Group if node.view_root.is_some() => "view".to_owned(),
            NodeKind::Group => "group".to_owned(),
            NodeKind::Text(t) => format!("text {:?}", t.text.chars().take(24).collect::<String>()),
            NodeKind::Canvas(_) => "canvas".to_owned(),
        };
        let (at, style) = (node.bounds.origin, &node.style);
        eprintln!(
            "{:indent$}{kind}: {},{} {}x{}, at {},{}; asks {:?} x {:?}, {:?}{}",
            "",
            rel.origin.x.0,
            rel.origin.y.0,
            rel.size.width.0,
            rel.size.height.0,
            at.x.0,
            at.y.0,
            style.size.width,
            style.size.height,
            style.position,
            if node.scroll.is_some() { ", scrolls" } else { "" },
            indent = depth * 2
        );
        for child in &node.children {
            self.dump(*child, depth + 1);
        }
    }

    /// Works out where everything under `id` is, from what layout made
    /// of it. What it and all it holds reach.
    fn place(&mut self, id: NodeId, parent_origin: Point<Pixels>) -> Bounds<Pixels> {
        let scale = self.gfx.scale_factor;
        let Some(node) = self.nodes.get_mut(id) else { return Bounds::default() };
        let (rel, content) = self.layout.placed(node.layout, scale);
        let bounds = Bounds { origin: parent_origin + rel.origin, size: rel.size };
        let moved = bounds != node.bounds;
        let resized = bounds.size != node.bounds.size;
        node.bounds = bounds;
        node.content_size = content;
        // (Whatever draws, not only what has a drawing kept: one made
        // with no room, a field in a window not yet given its size, is
        // empty, and there's something to draw once there's room.)
        let mut repaint = resized && node.paints();
        if !repaint && let Some(inset) = node.notes.as_ref().and_then(|notes| notes.left_padding) {
            repaint = self.layout.left_padding(node.layout) != inset;
        }
        if moved && !repaint {
            // What it drew is moved with it, if that's by whole device
            // pixels (it nearly always is: layout lands on them).
            let off = |a: Pixels, b: Pixels| {
                let d = (a.0 - b.0) * scale;
                (d - d.round()).abs() > 0.01
            };
            // A drawing of the app's own, by whole points too: what it
            // rounds to a point (a check box's square, its middle less
            // 6.5 points) comes out a pixel elsewhere drawn afresh half
            // a point along at 2×, and moved, it stayed a pixel off its
            // label until something drew it again.
            let off_points = |a: Pixels, b: Pixels| {
                let d = a.0 - b.0;
                (d - d.round()).abs() > 0.01
            };
            let drawn = matches!(node.kind, NodeKind::Canvas(_));
            repaint = off(bounds.origin.x, node.painted_at.x)
                || off(bounds.origin.y, node.painted_at.y)
                || (drawn && (off_points(bounds.origin.x, node.painted_at.x) || off_points(bounds.origin.y, node.painted_at.y)));
        }
        if moved {
            // (And the pointer may be over something else now.)
            self.reshaped();
            self.hover_stale = true;
            if self.nodes[id].inter.as_ref().is_some_and(|i| !i.bounds_listeners.is_empty()) {
                self.bounds_changed.push(id);
            }
        }
        if repaint {
            self.mark_paint(id);
        }
        let mut reach = bounds;
        let count = self.nodes[id].children.len();
        for i in 0..count {
            let child = self.nodes[id].children[i];
            let theirs = self.place(child, bounds.origin);
            if !theirs.is_empty() {
                reach = reach.union(&theirs);
            }
        }
        if self.nodes[id].scroll.is_some() {
            self.measure_scroll(id);
        }
        // The parent can only show what passes through this node's clip.
        // An invisible page still takes up its space in layout.
        let node = &mut self.nodes[id];
        if node.scroll.is_some() || node.style.overflow.x != crate::Overflow::Visible || node.style.overflow.y != crate::Overflow::Visible {
            reach = bounds;
        }
        node.reach = reach;
        if node.style.visibility == crate::Visibility::Hidden { Bounds::default() } else { reach }
    }

    /// Count visible content that extends past its row or column, while
    /// keeping the row's own bounds for scrolling to an item.
    fn measure_scroll(&mut self, id: NodeId) {
        let node = &self.nodes[id];
        let Some(handle) = node.scroll.clone() else { return };
        let bounds = node.bounds;
        let mut children = handle.0.children.borrow_mut();
        children.clear();
        let (mut low, mut high) = (point(Pixels::MAX, Pixels::MAX), Point::default());
        for child in &node.children {
            let Some(child) = self.nodes.get(*child) else { continue };
            if child.style.visibility == crate::Visibility::Visible {
                low = low.min(&child.bounds.origin);
                high = high.max(&child.reach.bottom_right());
            }
            children.push(Bounds { origin: child.bounds.origin - bounds.origin, size: child.bounds.size });
        }
        drop(children);
        let content: Size<Pixels> = if low.x == Pixels::MAX { bounds.size } else { size(high.x - low.x, high.y - low.y) };
        let padding = node.style.padding.to_pixels(bounds.size.into(), self.gfx.rem_size);
        let round = |v: Pixels| px((v.0 * 100.0).round() / 100.0).max(px(0.));
        let mut max = size(round(content.width + padding.left + padding.right - bounds.size.width), round(content.height + padding.top + padding.bottom - bounds.size.height));
        if node.style.overflow.x != crate::Overflow::Scroll {
            max.width = px(0.);
        }
        if node.style.overflow.y != crate::Overflow::Scroll {
            max.height = px(0.);
        }
        let changed = handle.0.max.get() != max || handle.0.bounds.get() != bounds;
        handle.0.max.set(max);
        handle.0.bounds.set(bounds);
        let at = handle.offset();
        let within = point(at.x.clamp(-max.width, px(0.)), at.y.clamp(-max.height, px(0.)));
        if within != at {
            handle.put(within);
        }
        let ways = crate::scroll::moved(at, within) | if changed { crate::scroll::ENDS } else { 0 };
        if ways != 0 {
            self.scroll_moved(handle.id(), ways);
        }
    }

    /// A scroller moved, or its ends did: the stage is told, and what
    /// hears of it or draws by it does at the next flush.
    pub(crate) fn scroll_moved(&mut self, id: u64, ways: u8) {
        self.reshaped();
        self.hover_stale = true;
        self.note_scrolled(id, ways);
    }

    /// What hears of scroller `id` is to hear it changed (`ways`).
    pub(crate) fn note_scrolled(&mut self, id: u64, ways: u8) {
        match self.scroll_changed.iter_mut().find(|(changed, _)| *changed == id) {
            Some((_, was)) => *was |= ways,
            None => self.scroll_changed.push((id, ways)),
        }
    }

    /// A scroller was asked to go somewhere once it's laid out.
    pub(crate) fn scroll_asked(&mut self, handle: crate::ScrollHandle) {
        self.needs_commit = true;
        if !self.scroll_asks.contains(&handle) {
            self.scroll_asks.push(handle);
        }
    }

    /// Makes the list of everything that shows, in painting order, for
    /// the stage (and notes where each node's drawings are in it), with
    /// what scrolls: its layers, and where the wheel means something.
    fn list_items(&mut self) {
        let scale = self.gfx.scale_factor;
        let window = Bounds { origin: point(ScaledPixels(0.), ScaledPixels(0.)), size: size(ScaledPixels(self.size.width.0 * scale), ScaledPixels(self.size.height.0 * scale)) };
        let mut listing = Listing {
            items: std::mem::take(&mut self.items),
            layers: std::mem::take(&mut self.layers),
            wheel: std::mem::take(&mut self.wheel),
            motion: Vec::new(),
            scrollers: std::mem::take(&mut self.scrollers),
            watchers: std::mem::take(&mut self.watchers),
            raised: SmallVec::new(),
        };
        listing.items.clear();
        listing.layers.clear();
        listing.wheel.clear();
        listing.scrollers.clear();
        listing.watchers.clear();
        listing.layers.push(Layer {
            id: 0,
            rows: None,
            parent: 0,
            viewport: window,
            max: Size::default(),
            view: self.size,
            axes: (false, false),
            at: Default::default(),
            set: false,
            raised: false,
            raised_child: 0,
        });
        // (What the listing doesn't reach, held by something hidden or
        // cut away whole, is in no place in it: a place kept from the
        // list before was another node's in this one, and its next
        // drawing went there. Full screen, the Viewer's hidden menu bar
        // took its video's place.)
        self.raised.clear();
        for (_, node) in self.nodes.iter_mut() {
            node.slots = [UNLISTED; 2];
            node.has_raised = false;
            if node.inter.as_ref().is_some_and(|i| i.raised)
                && let Some(parent) = node.parent
            {
                self.raised.push(parent);
            }
        }
        // Only branches leading to a raised element need to be
        // visited through an empty clip. Hidden pages still stay hidden.
        for id in self.raised.drain(..) {
            let mut parent = Some(id);
            while let Some(id) = parent {
                let Some(node) = self.nodes.get_mut(id) else { break };
                if node.has_raised {
                    break;
                }
                node.has_raised = true;
                parent = node.parent;
            }
        }
        if let Some(root) = self.root {
            let sides = Some((window.left(), window.right()));
            self.collect(root, Some(window), 0, sides, &mut listing);
            // What's raised, over the rest, cut by the window alone: in
            // something that scrolls, in a layer that moves with it.
            while let Some(&(id, layer)) = listing.raised.get(self.raised.len()) {
                self.raised.push(id);
                if layer == 0 {
                    self.collect(id, Some(window), 0, sides, &mut listing);
                    continue;
                }
                let index = listing.layers.len() as u32;
                listing.layers.push(Layer {
                    id: 0,
                    rows: None,
                    parent: layer,
                    viewport: window,
                    max: Size::default(),
                    view: self.size,
                    axes: (false, false),
                    at: Default::default(),
                    set: false,
                    raised: true,
                    raised_child: 0,
                });
                self.collect(id, None, index, None, &mut listing);
            }
        }
        let Listing { items, layers, wheel, motion, scrollers, watchers, .. } = listing;
        (self.items, self.layers, self.wheel, self.scrollers, self.watchers) = (items, layers, wheel, scrollers, watchers);
        // (The same list as the stage has is kept as it is: which region
        // the pointer is in isn't found afresh for nothing.)
        if *self.motion != motion {
            self.motion = Arc::new(motion);
        }
        let nodes = &self.nodes;
        self.all_motion = self.window_listeners.iter().any(|id| nodes.get(*id).and_then(|n| n.inter.as_ref()).is_some_and(|i| i.all_motion) && self.is_shown(*id));
        self.items_stale = false;
    }

    /// Lists node `id` and its children. The local `clip` moves with the
    /// layer, while its viewport stays put. `sides` says where text is cut
    /// (none: not known here, in a layer that scrolls across).
    fn collect(&mut self, id: NodeId, clip: Option<Bounds<ScaledPixels>>, layer: u32, sides: Option<(ScaledPixels, ScaledPixels)>, out: &mut Listing) {
        let clipped = |rect: Bounds<ScaledPixels>| match clip {
            None => rect,
            Some(mask) if layer == 0 => rect.intersect(&mask),
            Some(mask) => crate::painter::intersect_clips(&rect, &mask),
        };
        let scale = self.gfx.scale_factor;
        let rem = self.gfx.rem_size;
        let Some(node) = self.nodes.get_mut(id) else { return };
        if node.style.visibility == crate::Visibility::Hidden {
            return;
        }
        node.slots = [u32::MAX; 2];
        if node.inter.as_ref().is_some_and(|i| i.raised) && self.raised.last() != Some(&id) {
            out.raised.push((id, layer));
            return;
        }
        if let Some(inter) = &node.inter {
            // What takes the wheel itself, or lets nothing under it
            // have the pointer: the stage leaves the wheel there alone.
            if !inter.scroll_wheel.is_empty() || inter.occlude {
                let rect = clipped(node.bounds.scale(scale));
                if !rect.is_empty() {
                    let kind = if inter.direct_wheel { WheelKind::Direct } else { WheelKind::Taker };
                    out.wheel.push(WheelRegion { layer, rect, kind });
                }
            }
            out.watchers.extend(inter.watches.iter().map(|(watched, ways)| (*watched, *ways, id)));
        }
        let by = point(ScaledPixels(((node.bounds.origin.x.0 - node.painted_at.x.0) * scale).round()), ScaledPixels(((node.bounds.origin.y.0 - node.painted_at.y.0) * scale).round()));
        // Where the pointer's moves matter: over what follows it, and at
        // the edges of what its coming and going changes (hover, the
        // pointer's shape, a cut text's tip).
        {
            let mut region = |rect: Bounds<ScaledPixels>, every: Motion| {
                let rect = clipped(rect);
                if !rect.is_empty() {
                    out.motion.push(MotionRegion { layer, rect, every });
                }
            };
            match node.inter.as_ref().map_or(Motion::None, |i| i.motion()) {
                Motion::None if node.style.mouse_cursor.is_some() => region(node.bounds.scale(scale), Motion::Edge),
                Motion::None => {}
                motion => region(node.bounds.scale(scale), motion),
            }
            if let Some(notes) = &node.notes {
                // (Noted where it was painted; moved as the node has been.)
                let placed = |b: &Bounds<Pixels>| {
                    let b = b.scale(scale);
                    Bounds { origin: b.origin + by, size: b.size }
                };
                for b in notes.cursors.iter().map(|(b, _)| b).chain(&notes.edges) {
                    region(placed(b), Motion::Edge);
                }
                // A text cut short, or one cut by what it's in at a side
                // (as `cut_texts` finds them, with a pixel's grace).
                let grace = ScaledPixels(scale);
                for (b, _, if_cut) in &notes.cuts {
                    let b = placed(b);
                    let cut = !*if_cut || sides.is_none_or(|(left, right)| b.left() < left - grace || b.right() > right + grace);
                    if cut {
                        region(b, Motion::Edge);
                    }
                }
            }
        }
        let shows = |list: &Arc<crate::stage::Recording>| list.shows(by, clip);
        if let Some(list) = &node.behind
            && shows(list)
        {
            node.slots[0] = out.items.len() as u32;
            out.items.push(Item { list: list.clone(), by, clip, layer });
        }
        let count = node.children.len();
        if count > 0 {
            let has_raised = node.has_raised;
            let (inner, sides) = match node.style.overflow_mask(node.bounds, rem, scale) {
                Some(mask) => {
                    let mask = mask.scale(scale).bounds;
                    (Some(clipped(mask)), sides.map(|(l, r)| (l.max(mask.left()), r.min(mask.right()))))
                }
                None => (clip, sides),
            };
            // What scrolls is a layer of its own: everything in it is
            // listed where it's laid out, all of it, and the stage shows
            // it from wherever it's scrolled to.
            let (inner, within, sides) = match (&node.scroll, inner) {
                (Some(handle), Some(inner)) if has_raised || !inner.is_empty() => {
                    let index = out.layers.len() as u32;
                    let scrolls = (node.style.overflow.x == crate::Overflow::Scroll, node.style.overflow.y == crate::Overflow::Scroll);
                    let (at, set) = ((handle.offset(), handle.0.epoch.get()), handle.0.set.take());
                    let rows = handle.0.rows.borrow().clone();
                    out.layers.push(Layer {
                        id: handle.id(),
                        rows,
                        parent: layer,
                        viewport: inner,
                        max: handle.max_offset(),
                        view: node.bounds.size,
                        axes: scrolls,
                        at,
                        set,
                        raised: false,
                        raised_child: 0,
                    });
                    out.wheel.push(WheelRegion { layer, rect: inner, kind: WheelKind::Scroller(index) });
                    out.scrollers.insert(handle.id(), id);
                    // (Scrolled across, what its sides cut changes as it
                    // scrolls, here: every text counts as cut. Else its
                    // view's sides are where they are.)
                    let sides = if scrolls.0 { None } else { sides.map(|(l, r)| (l.max(inner.left()), r.min(inner.right()))) };
                    (None, index, sides)
                }
                _ => (inner, layer, sides),
            };
            if has_raised || inner.is_none_or(|b| !b.is_empty()) {
                for i in 0..count {
                    let child = self.nodes[id].children[i];
                    self.collect(child, inner, within, sides, out);
                }
            }
        }
        let node = &mut self.nodes[id];
        if let Some(list) = &node.over
            && shows(list)
        {
            node.slots[1] = out.items.len() as u32;
            out.items.push(Item { list: list.clone(), by, clip, layer });
        }
    }

    /// A node drew again and nothing else about it changed: its place in
    /// the list of what shows takes the new drawing. False if the list
    /// has to be made again (it now draws something where it drew
    /// nothing, or the other way).
    fn patch_items(&mut self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(id) else { return true };
        // (Not reached by the list: whatever it draws, it doesn't show.)
        if node.slots == [UNLISTED; 2] {
            return true;
        }
        for (slot, list) in [(node.slots[0], &node.behind), (node.slots[1], &node.over)] {
            match (self.items.get_mut(slot as usize), list) {
                (Some(item), Some(list)) => {
                    item.list = list.clone();
                    item.by = Point::default();
                }
                (None, None) => {}
                // (Drawn where nothing was, or nothing where something
                // was; or it was clipped away whole before.)
                _ => return false,
            }
        }
        true
    }

    /// What agents read under a node: `shift` is how far it shows from
    /// where it's laid out (what holds it scrolled), `clip` what can be
    /// seen there, in the window.
    fn agent_nodes(&self, scope: TreeScope, id: NodeId, clip: Bounds<Pixels>, shift: Point<Pixels>, out: &mut Vec<crate::agent::Node>) {
        let Some(node) = self.nodes.get(id) else { return };
        if scope.skips(node) {
            return;
        }
        let clip = self.clip_at(node, clip);
        // (`agent_sources` walks as this does: keep the two in step.)
        let shown = |b: Bounds<Pixels>| Bounds { origin: b.origin + shift, size: b.size };
        // What it is itself, if it says.
        if let Some(inter) = &node.inter
            && let Some(agent) = &inter.agent
        {
            out.push(crate::agent::Node {
                role: agent.role,
                name: agent.name.clone(),
                value: agent.value.clone(),
                detail: None,
                bounds: inset_across(shown(node.bounds), agent.inset),
                enabled: !inter.disabled,
                clickable: !inter.disabled && agent.clickable.unwrap_or(!inter.click.is_empty() || !inter.mouse_down.is_empty()),
                focused: node.focused,
                checked: agent.checked,
                selected: agent.selected,
                row: agent.row,
                rows: agent.rows,
                busy: agent.busy,
                minimized: false,
                clip: Some(clip),
            });
        }
        // What its drawing said it holds, moved as the drawing is.
        if let Some(notes) = &node.notes {
            let moved = point(node.bounds.origin.x - node.painted_at.x, node.bounds.origin.y - node.painted_at.y) + shift;
            for noted in &notes.agent {
                let mut noted = noted.clone();
                noted.bounds.origin = noted.bounds.origin + moved;
                noted.clip = Some(noted.clip.map_or(clip, |c| Bounds { origin: c.origin + moved, size: c.size }.intersect(&clip)));
                out.push(noted);
            }
        }
        let inner = match node.style.overflow_mask(node.bounds, self.gfx.rem_size, self.gfx.scale_factor) {
            Some(mask) => clip.intersect(&shown(mask.bounds)),
            None => clip,
        };
        let shift = match &node.scroll {
            Some(handle) => shift + handle.drawn_offset(self.gfx.scale_factor),
            None => shift,
        };
        let first = out.len();
        for child in &node.children {
            self.agent_nodes(scope, *child, inner, shift, out);
        }
        if let Some(label) = node.inter.as_ref().and_then(|i| i.field_label.as_ref())
            && let Some(field) = out[first..].iter_mut().find(|n| matches!(n.role, "TextInput" | "PasswordInput" | "MultilineTextInput"))
            && field.name.as_ref().is_none_or(|name| name.trim().is_empty())
        {
            field.name = Some(label.clone());
        }
    }

    /// The element each of `agent_nodes`' nodes comes from, in the same
    /// order: an element that says what it is, or the drawing that said
    /// it holds the thing.
    fn agent_sources(&self, scope: TreeScope, id: NodeId, out: &mut Vec<NodeId>) {
        let Some(node) = self.nodes.get(id) else { return };
        if scope.skips(node) {
            return;
        }
        if node.inter.as_ref().is_some_and(|i| i.agent.is_some()) {
            out.push(id);
        }
        if let Some(notes) = &node.notes {
            out.extend(std::iter::repeat_n(id, notes.agent.len()));
        }
        for child in &node.children {
            self.agent_sources(scope, *child, out);
        }
    }

    /// Where the pointer is: where it last moved, as the stage keeps it
    /// (moves that mattered nowhere weren't sent), unless input from
    /// after that has placed it since (a press: where it was pressed).
    pub(crate) fn pointer_at(&self) -> Point<Pixels> {
        if !self.pointer_in {
            return self.mouse;
        }
        self.pointer.since(self.mouse_from).unwrap_or(self.mouse)
    }

    /// What can be seen where a node is, in the window: `clip`, what holds
    /// it leaves, or the whole window for what's raised.
    fn clip_at(&self, node: &crate::tree::Node, clip: Bounds<Pixels>) -> Bounds<Pixels> {
        if node.inter.as_ref().is_some_and(|i| i.raised) { Bounds { origin: Point::default(), size: self.size } } else { clip }
    }

    /// The texts that don't show in full under a node, where what
    /// shows of each is in the window: `clip` is what can be seen there.
    fn cut_texts(&self, scope: TreeScope, id: NodeId, clip: Bounds<Pixels>, shift: Point<Pixels>, out: &mut Vec<(Bounds<Pixels>, SharedString)>) {
        let Some(node) = self.nodes.get(id) else { return };
        if scope.skips(node) {
            return;
        }
        let clip = self.clip_at(node, clip);
        if let Some(notes) = &node.notes {
            let moved = point(node.bounds.origin.x - node.painted_at.x, node.bounds.origin.y - node.painted_at.y) + shift;
            for (b, full, if_cut) in &notes.cuts {
                let b = Bounds { origin: b.origin + moved, size: b.size };
                let seen = b.intersect(&clip);
                if !seen.has_device_pixels(self.gfx.scale_factor) {
                    continue;
                }
                // (A pixel's grace: a label flush against its clip
                // isn't cut.)
                if *if_cut && !(b.left() < clip.left() - px(1.0) || b.right() > clip.right() + px(1.0)) {
                    continue;
                }
                out.push((seen, full.clone()));
            }
        }
        let shown = |b: Bounds<Pixels>| Bounds { origin: b.origin + shift, size: b.size };
        let inner = match node.style.overflow_mask(node.bounds, self.gfx.rem_size, self.gfx.scale_factor) {
            Some(mask) => clip.intersect(&shown(mask.bounds)),
            None => clip,
        };
        let shift = match &node.scroll {
            Some(handle) => shift + handle.drawn_offset(self.gfx.scale_factor),
            None => shift,
        };
        for child in &node.children {
            self.cut_texts(scope, *child, inner, shift, out);
        }
    }

    /// The window is gone: what it held goes, and the program hears.
    fn end(mut self: Box<Self>, looper: &mut Looper) {
        let id = self.id;
        // What belonged to it (its menus, its tips) goes with it.
        if let Some(windows) = looper.state_mut::<Windows>() {
            for core in windows.map.values_mut().filter(|core| core.owner == Some(id)) {
                core.closed = true;
            }
        }
        close_surface(id);
        // (Posted after the surface's own going, and the display thread
        // runs what it is sent in order.)
        for seen in self.close_seen.drain(..) {
            surface_seen_gone(seen);
        }
        // Its views' timers stop with it (on a looper it shares with
        // the window it belongs to, nothing else would stop them).
        for timer in self.views.values().flat_map(|slot| slot.timers.iter().copied().chain(slot.wakes.map(|(_, t)| t))).chain(self.ended_timers.drain(..)).collect::<Vec<_>>() {
            looper.cancel(timer);
        }
        // (Views first: what they own may want the tree.)
        self.views.clear();
        self.nodes.clear();
        crate::app::window_closed();
        self.ended = true;
    }
}

/// A window gone some other way than its end ([`WindowCore::end`]): its
/// looper's thread ended under it (unwound by a panic in a view's
/// handler), or its looper quit with it open (every window's does as the
/// program quits). Its surface goes and it is counted out, as at its end,
/// so a window whose thread is gone never stays on the screen, dead to
/// its close box and Deskbar's Close, and a program whose last window it
/// was ends rather than running on with nothing that answers
/// (olo-armada's window stayed so for 74 seconds, 2026-12-10). The
/// person is told by the crash report the panic left: Olo Doctor's
/// "… crashed", which opens Logs on it.
impl Drop for WindowCore {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        close_surface(self.id);
        if self.counted {
            crate::app::window_closed();
        }
    }
}

/// The display has created a tip but its looper has yet to claim it.
struct PendingTip(Option<WindowId>);

impl Drop for PendingTip {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            close_surface(id);
        }
    }
}

/// The window's surface goes (sent to the display thread).
fn close_surface(id: WindowId) {
    display().post(move |on| {
        if let Some(stage) = on.stages.remove(&id) {
            stage.close();
        }
        on.window_gone(id);
    });
}

/// Signals `seen` once the display server has answered a round trip
/// queued after the latest display-thread work (such as
/// `close_surface`), or once that work runs when headless.
fn surface_seen_gone(seen: std::sync::mpsc::Sender<()>) {
    display().post(move |on| match on.client.wayland() {
        Some(client) => client.after_input(seen),
        None => {
            let _ = seen.send(());
        }
    });
}

impl<'a> WindowCx<'a> {
    /// Takes what the display thread sent.
    fn handle(&mut self, event: WindowEvent) {
        self.core.started.get_or_insert_with(Instant::now);
        match event {
            WindowEvent::Input(input, number, command, detail) => {
                self.core.answered = self.core.answered.max(number);
                use crate::PlatformInput as I;
                if matches!(input, I::MouseMove(_) | I::PointerArrived(_) | I::MouseDown(_) | I::MouseUp(_) | I::MouseExited(_) | I::ScrollWheel(_) | I::Pinch(_) | I::FileDrop(_)) {
                    self.core.mouse_from = number;
                }
                // A popup or a field opened by the previous click can
                // have the keyboard before its first draw installs the
                // listeners. Keep presses and releases in order without
                // drawing again for a field that stays disabled.
                let waiting = (self.core.pending_focus.is_some() || self.core.pending_focus_handle.is_some()) && (self.core.needs_commit || !self.core.dirty_views.is_empty());
                let before_draw = (self.core.commits == 0 || waiting) && matches!(input, I::KeyDown(_) | I::KeyUp(_) | I::ModifiersChanged(_) | I::CancelPendingKey);
                let dispatch = move |cx: &mut WindowCx| {
                    if !cx.core.closed {
                        crate::platform::taking_input(command);
                        use crate::platform::InputDetail;
                        match detail {
                            Some(InputDetail::Key(key)) => cx.core.input_key = Some(key),
                            Some(InputDetail::Pen(pressure)) => cx.core.tablet_pressure = pressure,
                            None => {}
                        }
                        cx.core.in_key_down = matches!(input, I::KeyDown(_));
                        cx.dispatch_input(input);
                        cx.core.in_key_down = false;
                        cx.core.input_key = None;
                        cx.core.tablet_pressure = None;
                    } else if (cx.core.menu || cx.core.owner_text.is_some()) && matches!(input, I::KeyDown(_)) {
                        // Two keys waited for the same first draw. Let the
                        // window finish closing before going up a level.
                        let id = cx.core.id;
                        cx.looper.defer(move |looper| deliver(looper, id, WindowEvent::Input(input, 0, command, detail)));
                    }
                };
                if before_draw {
                    self.flush_then(dispatch);
                } else {
                    dispatch(self);
                }
            }
            WindowEvent::Ime(ime) => self.dispatch_ime(ime),
            WindowEvent::Drawn(drawn) => self.offscreen_drawn(drawn),
            WindowEvent::Resized { size, scale } => self.resized(size, scale),
            // (Laid out and drawn as the looper goes idle, `flush_all`.)
            WindowEvent::Sized => self.core.awaits_size = false,
            WindowEvent::Active(active) => {
                self.core.active = active;
                if !active {
                    self.cancel_pending_key();
                }
                let by_it: Vec<ViewId> = self.core.views.iter().filter(|(_, slot)| slot.reads_active).map(|(id, _)| id).collect();
                for view in by_it {
                    self.core.invalidate_view(view);
                }
                if let Some(view) = self.core.main_view.or(self.core.root_view) {
                    self.with_any_view(view, |view, id, cx| view.window_activated(id, active, cx));
                }
                // Then the elements anywhere in it that asked
                // (`on_window_activated`), such as a screen's pane in
                // another app's window, whose own view isn't told.
                self.tell_window_activated(active);
            }
            WindowEvent::Hovered(hovered) => {
                if !hovered {
                    self.pointer_left();
                }
            }
            WindowEvent::Moved => {}
            WindowEvent::Display(display, refresh_mhz) => {
                let changed = std::mem::replace(&mut self.core.refresh_mhz, refresh_mhz) != refresh_mhz;
                // (On another display: the window's first view lays out by
                // it, a kit's frame fitting the room there.)
                if (std::mem::replace(&mut self.core.display, display) != display || changed)
                    && let Some(root) = self.core.root_view
                {
                    self.core.invalidate_view(root);
                }
            }
            WindowEvent::CloseRequested => {
                self.core.deferred_close = false;
                let may = match self.core.main_view.or(self.core.root_view) {
                    Some(view) => self.with_any_view(view, |v, id, cx| v.close_requested(id, cx)).unwrap_or(true),
                    None => true,
                };
                if may {
                    self.close_window();
                } else if !self.core.deferred_close {
                    crate::app::close_refused();
                }
            }
            WindowEvent::Closed => self.close_window(),
            WindowEvent::TextRendering(rendering) => {
                if self.core.gfx.text_rendering != rendering {
                    self.core.gfx.text_rendering = rendering;
                    self.refresh();
                }
            }
            WindowEvent::Frame => {
                for f in std::mem::take(&mut self.core.next_frame) {
                    f(self);
                }
                // (What's kept for a frame goes with what animates.)
                self.core.release_at_frame(true);
            }
            // (Drawn as the queue runs dry: `flush`.)
            WindowEvent::FrameDue => self.core.release_at_frame(true),
            WindowEvent::Scrolled(report) => self.scrolled(report),
            WindowEvent::State(state) => {
                let before = std::mem::replace(&mut self.core.state, state);
                let held_changed = before.held_as() != state.held_as();
                if held_changed || before.resizing != state.resizing {
                    // Only size readers need the start or end of a drag
                    // or glide. The frame also follows the held sides.
                    let frame = self.core.root_view.filter(|_| held_changed);
                    let by_it: Vec<ViewId> = self.core.views.iter().filter(|(_, slot)| slot.reads_size).map(|(id, _)| id).chain(frame).collect();
                    for view in by_it {
                        self.core.invalidate_view(view);
                    }
                }
                // (Out of sight or back, nothing is laid out again: the
                // window's own view is told, and stops or starts what
                // only shows.)
                if before.hidden != state.hidden
                    && let Some(view) = self.core.main_view.or(self.core.root_view)
                {
                    self.with_any_view(view, |view, id, cx| view.window_shown(id, !state.hidden, cx));
                }
                if before.captures_keyboard != state.captures_keyboard
                    && let Some(view) = self.core.main_view.or(self.core.root_view)
                {
                    self.with_any_view(view, |view, id, cx| view.keyboard_captured(id, state.captures_keyboard, cx));
                }
            }
        }
    }

    /// What hears where layout put it hears.
    fn tell_bounds(&mut self) {
        for id in std::mem::take(&mut self.core.bounds_changed) {
            let Some(listeners) = self.core.nodes.get(id).and_then(|n| n.inter.as_ref()).map(|i| i.bounds_listeners.clone()) else { continue };
            let bounds = self.core.window_bounds(id);
            self.core.current = Some(id);
            for listener in listeners {
                listener(&bounds, self);
            }
            self.core.current = None;
        }
        // (What they queued. What those queue waits until listeners are
        // next told.)
        for f in std::mem::take(&mut self.core.after_bounds) {
            f(self);
        }
    }

    /// The stage says where the scrollers are (the wheel or the
    /// touchpad moved one, or an end let go).
    fn scrolled(&mut self, report: Vec<ScrollReport>) {
        let mut any = false;
        for (id, offset, shown, epoch) in report {
            let Some(handle) = self.core.scrollers.get(&id).and_then(|node| self.core.nodes.get(*node)).and_then(|n| n.scroll.clone()) else { continue };
            // (From before the looper last moved it itself: stale.)
            if epoch != handle.0.epoch.get() {
                continue;
            }
            any |= handle.0.shown.replace(shown) != shown;
            let ways = crate::scroll::moved(handle.0.offset.replace(offset), offset);
            if ways != 0 {
                any = true;
                self.core.note_scrolled(id, ways);
            }
        }
        if any {
            self.core.hover_stale = true;
            self.tell_scrolled();
            self.core.update_rows();
            self.core.check_visible();
            if std::mem::take(&mut self.core.hover_stale) {
                self.hover_again();
            }
        }
    }

    /// What hears of a scroller that moved hears, and what's drawn by it
    /// is drawn again.
    fn tell_scrolled(&mut self) {
        while !self.core.scroll_changed.is_empty() {
            for (id, ways) in std::mem::take(&mut self.core.scroll_changed) {
                let watching: Vec<NodeId> = if self.core.items_stale {
                    self.core
                        .nodes
                        .iter()
                        .filter(|(nid, n)| n.inter.as_ref().is_some_and(|i| i.watches.iter().any(|(watched, which)| *watched == id && which & ways != 0)) && self.core.is_shown(*nid))
                        .map(|(nid, _)| nid)
                        .collect()
                } else {
                    self.core.watchers.iter().filter(|(watched, which, _)| *watched == id && which & ways != 0).map(|(_, _, node)| *node).collect()
                };
                for node in watching {
                    self.core.mark_paint(node);
                    // What hears of a scroller it doesn't hold.
                    let hearing: Vec<_> =
                        self.core.nodes.get(node).and_then(|n| n.inter.as_ref()).map(|i| i.scroll_of_listeners.iter().filter(|(h, _)| h.id() == id).cloned().collect()).unwrap_or_default();
                    self.core.current = Some(node);
                    for (handle, listener) in hearing {
                        listener(&handle.offset(), self);
                    }
                    self.core.current = None;
                }
                // (A scroller laid out for the first time this turn isn't
                // listed yet, and its ends just came to be: found by its
                // handle, so what hears of it does. A bar that shows only
                // while there is something to scroll came, else, only
                // once its view was scrolled.)
                let is = |n: &Node| n.scroll.as_ref().is_some_and(|h| h.id() == id);
                let listed = self.core.scrollers.get(&id).copied().filter(|node| self.core.nodes.get(*node).is_some_and(is));
                let Some(node) = listed.or_else(|| self.core.nodes.iter().find(|(_, n)| is(n)).map(|(node, _)| node)) else { continue };
                let Some((offset, listeners)) = self.core.nodes.get(node).and_then(|n| Some((n.scroll.as_ref()?.offset(), n.inter.as_ref()?.scroll_listeners.clone()))) else { continue };
                self.core.current = Some(node);
                for listener in listeners {
                    listener(&offset, self);
                }
                self.core.current = None;
            }
        }
    }

    fn resized(&mut self, size: Size<Pixels>, scale: f32) {
        let core = &mut *self.core;
        if core.gfx.scale_factor != scale {
            core.gfx.scale_factor = scale;
            core.gfx.glyph_memo.clear();
            // Every length is in device pixels to layout: all of it is
            // said again at the new scale, and drawn again.
            let rem = core.gfx.rem_size;
            for (_, node) in core.nodes.iter_mut() {
                // (What's scrolled stays on device pixels: an offset that
                // was on the old scale's grid is a fraction of a pixel
                // on the new one's, and every row with it.)
                if let Some(handle) = &node.scroll {
                    handle.snap(scale);
                }
                core.layout.set_style(node.layout, &node.style, rem, scale);
                if let NodeKind::Text(text) = &mut node.kind {
                    text.laid = None;
                    core.layout.mark_dirty(node.layout);
                }
            }
            self.refresh();
        }
        let core = &mut *self.core;
        // (What was asked for has come: within a device pixel of it, as
        // the display rounds a size to its pixels.)
        if core.size_asked.is_some_and(|a| (f32::from(a.width - size.width)).abs() * scale < 1.0 && (f32::from(a.height - size.height)).abs() * scale < 1.0) {
            core.size_asked = None;
        }
        if core.size != size {
            core.size = size;
            SIZE.with(|s| s.set(size));
            core.relayout = true;
            core.reshaped();
            // (Views that show by the window's size say again.)
            let sized: Vec<ViewId> = core.views.iter().filter(|(_, slot)| slot.reads_size).map(|(id, _)| id).collect();
            for view in sized {
                core.invalidate_view(view);
            }
        }
    }

    /// The frame that what moves with time was drawn in is showing: the
    /// clock is set for its next tick (what's left of the finest step
    /// asked, a 240th of a second to a minute).
    fn wind_clock(&mut self) {
        let clock = &mut self.core.clock;
        clock.waiting = false;
        if clock.nodes.is_empty() || clock.timer.is_some() {
            return;
        }
        let finest = clock.pace.min(clock.finest);
        let step = finest.clamp(1.0 / 240.0, 60.0);
        let since = clock.asked_at.map_or(0.0, |at| at.elapsed().as_secs_f64());
        if finest <= 0.0 || step <= since {
            // (Due already, or asked for every frame, a screen saver's
            // drawing: it's drawn for the next as this one starts (the
            // display's, `WindowEvent::Frame`), with no timer between.
            // Timed from the frame instead, a 240th of a second on, it
            // was drawn mid-frame, and again at the frame if it hadn't
            // changed.)
            return self.tick_clock();
        }
        let id = self.core.id;
        let timer = self.looper.after(Duration::from_secs_f64((step - since).max(0.0)), move |looper| {
            with_window(looper, id, |cx| cx.tick_clock());
        });
        self.core.clock.timer = Some(timer);
    }

    /// The clock ticks: all that asked is drawn again (and asks again as
    /// it is, if it still moves), but for what can't be seen now: that is
    /// set aside until it can ([`Clock`]).
    pub(crate) fn tick_clock(&mut self) {
        let clock = &mut self.core.clock;
        clock.timer = None;
        clock.asked_at = None;
        clock.moment = clocks_began().elapsed();
        clock.pace = std::mem::replace(&mut clock.finest, f64::MAX);
        for id in std::mem::take(&mut clock.nodes) {
            if !self.core.nodes.contains_key(id) {
                continue;
            }
            if self.core.in_sight(id) {
                self.core.mark_paint(id);
            } else {
                self.core.clock.set_aside(id);
            }
        }
    }

    /// What was drawn while something it shows was still coming (a
    /// picture being decoded: `Painter::paint_unfinished`) is drawn
    /// again: it has come.
    pub fn repaint_unfinished(&mut self) {
        let waiting: Vec<NodeId> = self.core.nodes.iter().filter(|(_, n)| n.notes.as_ref().is_some_and(|notes| notes.unfinished)).map(|(id, _)| id).collect();
        for id in waiting {
            self.core.mark_paint(id);
        }
    }

    /// Everything is drawn again (the look changed: the theme, the
    /// scale, how text is drawn). Not for one thing changing: that's
    /// its view's [`Cx::invalidate`].
    pub fn refresh(&mut self) {
        let core = &mut *self.core;
        core.gfx.glyph_memo.clear();
        core.everything = true;
        core.reshaped();
        let views: Vec<ViewId> = core.views.keys().collect();
        for view in views {
            core.invalidate_view(view);
        }
        if let Some(root) = core.root {
            core.mark_subtree(root, true);
        }
    }

    /// Shows what changed: views say what they show, the tree follows,
    /// layout and drawing catch up, and the stage is told.
    fn flush(&mut self) -> bool {
        if self.core.closed || self.core.awaits_size {
            return false;
        }
        // A view in use is out of its place (`update_view`): its body
        // can't be made nor its canvases drawn. Passed over, both were
        // marked as done, and the window kept what it showed before for
        // good. It is drawn once the view is back: when the looper's
        // queue is next dry, or by what `flush_then` keeps.
        if self.core.views_out > 0 {
            return false;
        }
        // A busy looper tries to draw between messages. Keep the hit
        // targets for input already queued, or a press can select the
        // row moving into place. On a retry, a second press can already
        // be waiting behind the first release. Keep its targets too,
        // without extending the wait for a continuous scroll.
        if self.core.flush_after == 0 {
            self.core.flush_after = self.core.pace.targeted.load(std::sync::atomic::Ordering::Acquire);
        } else if self.core.answered < self.core.pace.last_action.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        if self.core.answered < self.core.flush_after {
            return false;
        }
        self.core.flush_after = 0;
        self.flush_once();
        // (Asked for in what it drew, too: done now, not a flush later.)
        for f in std::mem::take(&mut self.core.after_flush) {
            f(self);
        }
        true
    }

    fn flush_once(&mut self) {
        // What's kept for the next frame, if one can be drawn now (or a
        // sight watch was marked: the frame it marks shows the views as
        // they are now, those kept for a frame too).
        let marked = !self.core.sight_marks.is_empty();
        self.core.release_at_frame(marked);
        let flushing = Instant::now();
        let phases = crate::stats::frame_phases();
        let mut turns = 0;
        let mut rounds = 0;
        let mut bodies_done = Duration::ZERO;
        loop {
            rounds += 1;
            // What hears of scrolling hears (it may have more to show).
            self.tell_scrolled();
            if std::mem::take(&mut self.core.hover_stale) {
                self.hover_again();
            }
            // What changed says what it shows now.
            let bodies = Instant::now();
            while let Some(view) = self.core.dirty_views.pop() {
                turns += 1;
                if turns > 100_000 {
                    tracing::error!("a view invalidates itself in its own body, for ever");
                    break;
                }
                let Some(slot) = self.core.views.get_mut(view) else { continue };
                slot.dirty = false;
                let Some(root) = slot.root else { continue };
                let attached = self.core.is_attached(root);
                self.core.views[view].missed = !attached;
                if !attached {
                    // (Not shown now: it says what it shows when it's
                    // placed again, or what it's in is, `place_view`.)
                    continue;
                }
                let Some(mut boxed) = self.core.views[view].view.take() else { continue };
                self.core.views_out += 1;
                SIZE_READ.with(|r| r.set(false));
                ACTIVE_READ.with(|r| r.set(false));
                HOLDS_UNTIL.with(|h| h.set(None));
                let began = Instant::now();
                let mut element = boxed.body(view, self);
                let holds = HOLDS_UNTIL.with(|h| h.take());
                // (Which view's, when one takes a while: `OLO_FRAME_PHASES`.)
                let said = began.elapsed();
                let slow = (crate::stats::frame_phases() && said >= Duration::from_millis(1)).then(|| boxed.type_name());
                self.core.views_out -= 1;
                if let Some(slot) = self.core.views.get_mut(view) {
                    slot.view = Some(boxed);
                    slot.reads_size = SIZE_READ.with(|r| r.get());
                    slot.reads_active = ACTIVE_READ.with(|r| r.get());
                }
                self.wake_view_at(view, holds);
                if matches!(element.kind, crate::element::Kind::View(_)) {
                    // (A view that is only another view: held in a box
                    // of its own, as the node is this view's.)
                    use crate::{ParentElement as _, Styled as _};
                    element = crate::div().size_full().child(element);
                }
                if self.core.nodes.contains_key(root) {
                    self.core.reconcile(root, element, view);
                }
                if let Some(name) = slow {
                    eprintln!("body of {name}: {:.3} ms, and {:.3} putting it in the tree", said.as_secs_f64() * 1000.0, (began.elapsed() - said).as_secs_f64() * 1000.0);
                }
            }
            // A view can move between parents in one pass. Wait until
            // its final parent and the visible tab are known.
            if std::mem::take(&mut self.core.focus_path_stale) {
                if self.core.focus.is_some_and(|id| !self.core.is_shown(id)) {
                    self.focus_node(None);
                } else {
                    self.core.sync_focus_path();
                }
            }
            // The keyboard to a view that asked for it before it could
            // take it: once what takes it is there. Built with nothing
            // that does (a field turned off), it waits, not made again
            // for it: asked again each pass, a field turned off was made
            // eight times a flush, at every flush, and the window's own
            // fallback never had the keyboard (Neon's review,
            // 2026-11-29).
            if let Some(view) = self.core.pending_focus {
                match self.core.views.get(view).map(|v| v.root) {
                    // (Gone.)
                    None => self.core.pending_focus = None,
                    // (Not made yet: its first `body` is to come.)
                    Some(None) => {}
                    Some(Some(root)) => {
                        if let Some(node) = self.core.first_focusable_shown(root) {
                            self.core.pending_focus = None;
                            self.focus_node(Some(node));
                        }
                    }
                }
            }
            // (Asked for before what takes it was there, a view's element
            // not yet made by its first `body`: kept until it is. Taken
            // and dropped when it wasn't there yet, Rescue's terminal had
            // the keyboard on some starts and not on others.)
            if let Some(handle) = self.core.pending_focus_handle
                && let Some(node) = self.core.node_for_focus(handle)
            {
                self.core.pending_focus_handle = None;
                self.focus_node(Some(node));
            }
            // The list can move when a banner takes its old place.
            // Follow the list unless something else asked for focus.
            // A row that creates a fresh handle on each draw keeps focus.
            if let Some((place, handle)) = self.core.moved_focus.take()
                && self.core.focus.is_none_or(|at| at == place)
            {
                let made = self.core.node_for_focus(handle);
                let renewed = self.core.nodes.get(place).is_some_and(|n| n.inter.as_ref().is_some_and(|i| i.focus_handle.is_some()));
                if made.is_some() || !renewed {
                    let waiting = (self.core.pending_focus, self.core.pending_focus_handle);
                    self.focus_node(made);
                    (self.core.pending_focus, self.core.pending_focus_handle) = waiting;
                }
            }
            // (What had the keyboard, made again in this pass in another
            // place among what holds it, has it still: by its focus handle,
            // the same thing. A line shown again over the Vault's list, as
            // a confirmation closed, re-made the list, and the keyboard
            // given back to it was gone before the next key: Armada's focus
            // check, 2026-12-08. Gone for good, nothing has it, as before.)
            if let Some(handle) = self.core.lost_focus.take()
                && self.core.focus.is_none()
                && let Some(node) = self.core.node_for_focus(handle)
            {
                // (Kept only until what was asked for the keyboard and isn't
                // made yet is: that still takes it then.)
                let waiting = (self.core.pending_focus, self.core.pending_focus_handle);
                self.focus_node(Some(node));
                (self.core.pending_focus, self.core.pending_focus_handle) = waiting;
            }
            // (Nothing has the keyboard: what takes it then does, unless a
            // view not made yet is to have it. One made, waiting for what
            // takes it to be turned on, still has it then: kept waiting,
            // not dropped as a focus given on purpose drops it.)
            let waits_for_body = self.core.pending_focus.is_some_and(|view| self.core.views.get(view).is_some_and(|v| v.root.is_none()));
            if self.core.focus.is_none()
                && !waits_for_body
                && let Some(handle) = self.core.fallback_focus
                && let Some(node) = self.core.node_for_focus(handle)
            {
                let waiting = (self.core.pending_focus, self.core.pending_focus_handle);
                self.focus_node(Some(node));
                (self.core.pending_focus, self.core.pending_focus_handle) = waiting;
            }
            // (What takes typing, made again or turned off or on: the
            // input method told.)
            self.tell_text_input();
            bodies_done += bodies.elapsed();
            let core = &mut *self.core;
            // Where everything goes.
            if let Some(root) = core.root {
                let root_layout = core.nodes[root].layout;
                if core.relayout || core.layout.is_dirty(root_layout) {
                    core.relayout = false;
                    let available = size(AvailableSpace::Definite(core.size.width), AvailableSpace::Definite(core.size.height));
                    let scale = core.gfx.scale_factor;
                    let mut layout = std::mem::replace(&mut core.layout, Layout::new());
                    layout.compute(root_layout, available, scale, |node, known, available| core.measure(node, known, available));
                    core.layout = layout;
                    core.place(root, Point::default());
                    if crate::stats::dump_layout() {
                        eprintln!("layout at {:?}", core.size);
                        core.dump(root, 1);
                    }
                    for id in std::mem::take(&mut core.remeasured) {
                        core.mark_paint(id);
                    }
                }
            }
            // What hears where layout put it hears (and may have more
            // to say: round again).
            let told = !core.bounds_changed.is_empty();
            if told {
                self.tell_bounds();
            }
            let core = &mut *self.core;
            // What was asked to scroll somewhere once it was laid out.
            for handle in std::mem::take(&mut core.scroll_asks) {
                let ways = handle.settle(core.gfx.scale_factor);
                if ways != 0 {
                    core.scroll_moved(handle.id(), ways);
                }
            }
            // Rows that came near what shows are made (and laid out,
            // the next time round).
            let rows = core.update_rows();
            // (Scrolling that something heard of may have changed what a
            // view shows: round again, until it's all said.)
            let layout_stale = core.relayout || core.root.is_some_and(|root| core.layout.is_dirty(core.nodes[root].layout));
            if (core.scroll_changed.is_empty() && core.dirty_views.is_empty() && !core.hover_stale && !core.focus_path_stale && !rows && !(told && layout_stale)) || rounds >= 8 {
                break;
            }
        }
        let core = &mut *self.core;
        core.check_visible();
        let layout_done = flushing.elapsed();
        let bodies_done = bodies_done.min(layout_done);
        // What changed is drawn.
        let mut drew = 0;
        let mut recorded: Vec<NodeId> = Vec::new();
        while !core.paint_queue.is_empty() {
            for id in std::mem::take(&mut core.paint_queue) {
                if core.nodes.get(id).is_some_and(|n| n.paint_dirty) {
                    if core.is_attached(id) {
                        core.record(id);
                        recorded.push(id);
                        drew += 1;
                    } else {
                        // (Drawn when it's shown again.)
                        core.nodes[id].paint_dirty = false;
                        core.nodes[id].behind = None;
                        core.nodes[id].over = None;
                    }
                }
            }
        }
        if drew > 0 {
            core.gfx.text_system.finish_frame();
        }
        // The pointer's shapes changed under it as it was drawn
        // (`Tree::record`): its shape there now, and what it's over (no
        // move tells the window, if none crosses an edge). What that
        // changes is said and drawn at the next frame.
        if std::mem::take(&mut core.hover_stale) {
            self.hover_again();
            let core = &mut *self.core;
            if !core.dirty_views.is_empty() || !core.paint_queue.is_empty() {
                core.hover_stale = true;
                core.next_frame.push(Box::new(|_| {}));
                core.needs_commit = true;
            }
        }
        let core = &mut *self.core;
        // What moves with time is drawn again in a while, counted from
        // the frame this drawing goes in.
        if !core.clock.nodes.is_empty() && core.clock.timer.is_none() && !core.clock.waiting {
            core.clock.waiting = true;
            core.next_frame.push(Box::new(|cx| cx.wind_clock()));
            core.needs_commit = true;
        }
        // A view asked for its next frame as this one was made, usually in
        // its `body`, which is too late for the look at what's kept above.
        // The stage is asked for that frame even if this one shows nothing
        // new, so the view is made again then and no sooner. A window out
        // of sight or with no display gets no frames, and keeps this as it
        // keeps the rest.
        if core.held_since.is_none() && !core.at_frame.is_empty() {
            core.held_since = Some(Instant::now());
            core.frame_asked = !core.state.hidden && !core.pace.unpaced;
            core.needs_commit |= core.frame_asked;
        }
        let paint_done = flushing.elapsed();
        if !core.needs_commit {
            // (Nothing to show came of it: no frame's work.)
            core.started = None;
            core.busy = Duration::ZERO;
            core.entered = Instant::now();
            core.nothing_for_the_stage();
            return;
        }
        // Held back (a window being sized to fit what it shows isn't
        // shown at the size it's leaving): committed when it's let go,
        // or the wait is over.
        if let Some(until) = core.commit_held {
            if Instant::now() < until {
                // Recording cleared the paint queue. When the hold ends,
                // rebuild the list from those recordings.
                core.items_stale |= !recorded.is_empty();
                core.nothing_for_the_stage();
                return;
            }
            core.commit_held = None;
        }
        core.needs_commit = false;
        if !core.items_stale {
            // Only drawings changed: each takes its place in the list.
            for id in &recorded {
                if !core.patch_items(*id) {
                    core.items_stale = true;
                    break;
                }
            }
        }
        if core.items_stale {
            core.list_items();
        }
        let items = core.items.clone();
        if phases {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            let work = crate::stats::FRAME_WORK.take();
            eprintln!(
                "flush {:.3} ms: bodies {:.3} ({turns}), layout {:.3}, paint {:.3} ({drew} of {} nodes), items {:.3} ({}); shaped {} lines in {:.2} ms, drew {} glyphs in {:.2} ms, found {} lines' glyphs in {:.2} ms",
                ms(flushing.elapsed()),
                ms(bodies_done),
                ms(layout_done - bodies_done),
                ms(paint_done - layout_done),
                core.nodes.len(),
                ms(flushing.elapsed() - paint_done),
                items.len(),
                work[0].0,
                work[0].1,
                work[1].0,
                work[1].1,
                work[2].0,
                work[2].1,
            );
        }
        let scale = core.gfx.scale_factor;
        let (layers, wheel, motion) = (core.layers.clone(), core.wheel.clone(), core.motion.clone());
        // (Told once where the looper put a scroller: after that the
        // stage's own word stands.)
        for layer in &mut core.layers {
            layer.set = false;
        }
        core.commits += 1;
        core.started = None;
        // Where other programs' pictures show now: where each was drawn,
        // moved as its node has been since (laid out elsewhere, scrolled).
        // A view taken out of the tree keeps its node and its last drawing
        // for when it is placed again, and a tab view keeps its other pages
        // hidden. The pictures of both are left out, so the platform hides
        // them, and their nodes stay listed to show them again later.
        let mut externals = Vec::new();
        if !core.with_externals.is_empty() {
            let nodes = std::mem::take(&mut core.with_externals);
            for id in nodes {
                let Some(node) = core.nodes.get(id) else { continue };
                let Some(notes) = node.notes.as_ref().filter(|n| !n.externals.is_empty()) else { continue };
                if !core.is_shown(id) {
                    core.with_externals.push(id);
                    continue;
                }
                let shift = core.shift_at(id);
                let moved = crate::point(node.bounds.origin.x - node.painted_at.x + shift.x, node.bounds.origin.y - node.painted_at.y + shift.y);
                externals.extend(notes.externals.iter().map(|&picture| crate::ExternalPlacement { bounds: picture.bounds + moved, ..picture }));
                core.with_externals.push(id);
            }
        }
        // Where what scrolls itself is, for the frames' marks.
        let mut noted = Vec::new();
        if !core.with_scrolls.is_empty() {
            let nodes = &core.nodes;
            core.with_scrolls.retain(|id| match nodes.get(*id).and_then(|n| n.notes.as_ref()).and_then(|n| n.scrolled) {
                Some(at) => {
                    noted.push(at);
                    true
                }
                None => false,
            });
        }
        let commit = Commit {
            size: core.size,
            scale,
            items,
            layers,
            wheel,
            motion,
            all_motion: core.all_motion,
            work: {
                // (What this turn has taken so far, and the turns before
                // it since the last commit; the rest of this turn is the
                // next commit's.)
                let work = std::mem::take(&mut core.busy) + core.entered.elapsed();
                core.entered = Instant::now();
                work
            },
            everything: std::mem::take(&mut core.everything),
            animating: !core.next_frame.is_empty() || core.frame_asked,
            externals,
            noted,
            answered: core.answered,
            marks: std::mem::take(&mut core.sight_marks),
            tag: core.tag_after_frame.take(),
        };
        let id = core.id;
        // (On its way to be drawn: what's invalidated for a frame from
        // here on is for the one after it.)
        core.pace.waiting.store(true, std::sync::atomic::Ordering::SeqCst);
        display().post(move |on| {
            if let Some(stage) = on.stage(id) {
                stage.commit(commit);
            }
        });
    }

    // ---- Views ----

    /// Makes a view in this window; whoever keeps the [`Child`] owns it.
    pub fn new_view<T: View>(&mut self, build: impl FnOnce(&mut Cx<T>) -> T) -> Child<T> {
        let id = self.core.views.insert(ViewSlot {
            keyed: None,
            view: None,
            root: None,
            dirty: false,
            missed: false,
            reads_size: false,
            reads_active: false,
            subscribers: Vec::new(),
            timers: Vec::new(),
            wakes: None,
        });
        let view = build(&mut Cx::new(self, id));
        if let Some(slot) = self.core.views.get_mut(id) {
            slot.view = Some(Box::new(view));
        }
        Child::new(id, self.core.id)
    }

    /// Reaches into a view. None if it's gone, or is the one that's
    /// running now.
    pub(crate) fn update_view<V: View, R>(&mut self, id: ViewId, f: impl FnOnce(&mut V, &mut Cx<V>) -> R) -> Option<R> {
        let mut boxed = self.core.views.get_mut(id)?.view.take()?;
        self.core.views_out += 1;
        let result = boxed.as_any_mut().downcast_mut::<V>().map(|view| f(view, &mut Cx::new(self, id)));
        self.core.views_out -= 1;
        debug_assert!(result.is_some(), "a view taken for another type");
        if let Some(slot) = self.core.views.get_mut(id) {
            slot.view = Some(boxed);
        }
        result
    }

    /// Reaches into a view of whatever type it is.
    pub(crate) fn with_any_view<R>(&mut self, id: ViewId, f: impl FnOnce(&mut dyn AnyView, ViewId, &mut WindowCx) -> R) -> Option<R> {
        let mut boxed = self.core.views.get_mut(id)?.view.take()?;
        self.core.views_out += 1;
        let result = f(boxed.as_mut(), id, self);
        self.core.views_out -= 1;
        if let Some(slot) = self.core.views.get_mut(id) {
            slot.view = Some(boxed);
        }
        Some(result)
    }

    pub(crate) fn read_view<V: View>(&self, id: ViewId) -> Option<&V> {
        self.core.views.get(id)?.view.as_ref()?.as_any().downcast_ref()
    }

    /// Reads the window's outermost view when it has type `V`.
    pub fn root_view<V: View>(&self) -> Option<&V> {
        self.read_view(self.core.root_view?)
    }

    /// Reaches into the window's own view (the one its handle reaches:
    /// what `set_main_view` named, else the outermost) when it has type
    /// `V`, at once: for what runs as a flush ends (`after_flush`), which
    /// `LocalWindow::update` can't reach as it runs in the window.
    pub fn update_main_view<V: View, R>(&mut self, f: impl FnOnce(&mut V, &mut Cx<V>) -> R) -> Option<R> {
        let view = self.core.main_view.or(self.core.root_view)?;
        // (Asked for another type: nothing, the view left in its place.)
        self.read_view::<V>(view)?;
        self.update_view(view, f)
    }

    /// The window's own view says what it shows again (something
    /// outside the window it shows changed: what may be pasted).
    pub fn invalidate_main_view(&mut self) {
        if let Some(view) = self.core.main_view.or(self.core.root_view) {
            self.core.invalidate_view(view);
        }
    }

    /// Names the view the program knows the window by (see
    /// `main_view`): what its `WindowHandle` reaches.
    pub fn set_main_view<V: View>(&mut self, view: &Child<V>) {
        self.core.main_view = Some(view.id());
    }

    /// Tell the views inside a Frame how much width it gives them when
    /// it scrolls. None gives them the window's full width again.
    pub fn set_content_width(&mut self, width: Option<Pixels>) {
        if self.core.content_width == width {
            return;
        }
        self.core.content_width = width;
        let root = self.core.root_view;
        let readers: Vec<_> = self.core.views.iter().filter(|(id, slot)| Some(*id) != root && slot.reads_size).map(|(id, _)| id).collect();
        for id in readers {
            self.core.invalidate_view(id);
        }
    }

    /// Gives the window's own view a command by name (a menu's, the
    /// palette's, an agent's). Whether it was taken.
    pub fn command(&mut self, command: &str) -> bool {
        match self.core.main_view.or(self.core.root_view) {
            Some(view) => self.with_any_view(view, |v, id, cx| v.command(id, command, cx)).unwrap_or(false),
            None => false,
        }
    }

    // ---- The keyboard ----

    /// Gives the keyboard to the first thing in a view that takes it
    /// (once it's shown, if it isn't yet).
    pub(crate) fn focus_view(&mut self, view: ViewId) {
        let found = self.core.views.get(view).and_then(|v| v.root).and_then(|root| self.core.first_focusable_shown(root));
        match found {
            Some(node) => self.focus_node(Some(node)),
            None => {
                // (The last to ask gets it: one waiting by its handle doesn't, any more.)
                self.core.pending_focus = Some(view);
                self.core.pending_focus_handle = None;
                self.core.invalidate_view(view);
            }
        }
    }

    /// Gives the keyboard to the element a focus handle names (once
    /// it's shown, if it isn't yet).
    pub(crate) fn focus_handle(&mut self, handle: u64) {
        let found = self.core.node_for_focus(handle);
        match found {
            Some(node) => self.focus_node(Some(node)),
            None => {
                // (The last to ask gets it. A view that asked before it, shown in the same
                // pass, took it: Armada's messages, opened at one from Activity, left the
                // keyboard with the bar under them.)
                self.core.pending_focus_handle = Some(handle);
                self.core.pending_focus = None;
                self.core.needs_commit = true;
            }
        }
    }

    /// The element a focus handle names gets the keyboard once it's
    /// shown, if nothing has it then.
    pub(crate) fn focus_handle_if_none(&mut self, handle: u64) {
        self.core.fallback_focus = Some(handle);
        self.core.needs_commit = true;
    }

    /// Whether nothing was given the keyboard: none has it, or the
    /// window's fallback does.
    pub(crate) fn keyboard_free(&self) -> bool {
        let handle = |id| self.core.nodes.get(id).and_then(|n| n.inter.as_ref()).and_then(|i| i.focus_handle);
        self.core.focus.is_none_or(|id| self.core.fallback_focus.is_some() && handle(id) == self.core.fallback_focus)
    }

    /// Whether the keyboard is with the element a focus handle names
    /// (or, `within`, something in it).
    pub(crate) fn handle_has_focus(&self, handle: u64, within: bool) -> bool {
        let mut at = self.core.focus;
        while let Some(id) = at {
            let Some(node) = self.core.nodes.get(id) else { break };
            if node.inter.as_ref().is_some_and(|i| i.focus_handle == Some(handle)) {
                return true;
            }
            if !within {
                break;
            }
            at = node.parent;
        }
        false
    }

    /// Whether the keyboard is with a view or something in it.
    pub(crate) fn view_has_focus(&self, view: ViewId) -> bool {
        let Some(root) = self.core.views.get(view).and_then(|v| v.root) else { return false };
        let mut at = self.core.focus;
        while let Some(id) = at {
            if id == root {
                return true;
            }
            at = self.core.nodes.get(id).and_then(|n| n.parent);
        }
        false
    }

    /// Whether the window has a default button now (Return, when what
    /// has the keyboard lets it go on, clicks it).
    pub fn has_default_button(&self) -> bool {
        self.core.focus.is_none_or(|id| !self.core.local_return(id)) && self.core.window_default_button().is_some()
    }

    /// Tip pressure from 0 to 1 during a pen event. A mouse or a tool
    /// without a pressure axis returns None.
    pub fn tablet_pressure(&self) -> Option<f32> {
        self.core.tablet_pressure
    }

    /// The evdev key number during a Wayland key event. Use it for a
    /// physical key position such as a web page's KeyboardEvent.code.
    /// Input method commits and synthetic kit events have no hardware key.
    pub fn physical_keycode(&self) -> Option<u32> {
        self.core.input_key.map(|key| key.code)
    }

    /// The two Control keys as delivered with this press. On an Olo
    /// keyboard with a separate command key, that key arrives as right
    /// Control and either physical Control arrives as left Control.
    pub fn both_controls_held(&self) -> bool {
        self.core.input_key.is_some_and(|key| key.both_controls)
    }

    /// Physical (Control, Shift) for this terminal command press and
    /// its repeats. Older compositors supply only the translated key.
    pub fn terminal_command_modifiers(&self) -> Option<(bool, bool)> {
        self.core.input_key.and_then(|key| key.terminal_command)
    }

    /// Let either Alt key participate in text composition on this window.
    /// Both default to off. Shortcuts still see the Alt modifier.
    pub fn set_alt_composition(&mut self, left: bool, right: bool) {
        let compose = crate::platform::AltKeys { left, right };
        if self.core.compose_alt != compose {
            self.core.compose_alt = compose;
            self.on_display(move |window| window.set_alt_composition(compose));
        }
    }

    /// Whether this key can use Alt for text after checking shortcuts.
    /// Without a hardware key, both sides must be enabled.
    pub fn alt_as_text(&self) -> bool {
        self.core.input_key.map_or(self.core.compose_alt.left && self.core.compose_alt.right, |key| key.alt_as_text)
    }

    /// Take this press through its repeats and release, even if a shortcut
    /// hands the keyboard to another view. Call during key-down capture.
    pub fn capture_press(&mut self, event: &crate::KeyDownEvent) {
        let code = self.physical_keycode();
        self.core.captured_keys.push((code, if code.is_some() { String::new() } else { event.keystroke.key.clone() }));
        self.stop_propagation();
    }

    /// Forget a pending key sequence if its view loses the keyboard,
    /// the input method takes over or the window closes.
    pub fn on_key_cancel(&mut self, cancel: Option<fn(&mut WindowCx)>) {
        self.core.key_cancel = cancel;
    }

    pub(crate) fn cancel_pending_key(&mut self) {
        if let Some(cancel) = self.core.key_cancel.take() {
            cancel(self);
        }
    }

    /// Tell the input method the focused field ended its composition.
    /// The field keeps the keyboard for the next character.
    pub fn stop_ime(&mut self) {
        self.on_display(|window| window.stop_ime());
    }

    /// Tells the input method where the text being typed is (its caret,
    /// in the window): its window opens beside it.
    pub fn set_ime_position(&mut self, bounds: Bounds<Pixels>) {
        self.on_display(move |window| window.update_ime_position(bounds));
    }

    /// Tells the input method the text around the caret of the element
    /// with the keyboard, the caret's byte offset in it, and the other
    /// end of the selection's (the caret's own when nothing is selected).
    /// At most 256 bytes on each side of the caret are sent; a selection
    /// reaching further ends where they do. A field for words calls this
    /// as its caret moves, while it has the keyboard, so app_server's
    /// accents can check that a held letter went in, and that nothing is
    /// selected after it. A password field never calls it, nor does one
    /// holding a secret the person has shown.
    pub fn set_ime_surrounding(&mut self, text: &str, caret: usize, anchor: usize) {
        let caret = caret.min(text.len());
        let mut start = caret.saturating_sub(SURROUNDING);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let mut end = caret.saturating_add(SURROUNDING).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.set_ime_surrounding_text(Some((&text[start..end], caret - start, anchor.clamp(start, end) - start)));
    }

    /// Offers the input method the text around the caret, excluding any
    /// preedit. Cursor and anchor are byte offsets in this UTF-8 slice.
    /// Wayland accepts at most 4000 bytes. Pass None for a protected field
    /// or a view that cannot replace surrounding text. A change of focus
    /// clears the offer.
    pub fn set_ime_surrounding_text(&mut self, context: Option<(&str, usize, usize)>) {
        let context = context.filter(|&(text, cursor, anchor)| text.len() <= 4000 && text.is_char_boundary(cursor) && text.is_char_boundary(anchor) && !text.contains('\0'));
        if self.core.ime_surrounding.as_ref().map(|c| (c.text.as_str(), c.cursor, c.anchor)) == context {
            return;
        }
        let next = context.map(|(text, cursor, anchor)| Arc::new(crate::ImeSurrounding { text: text.to_owned(), cursor, anchor }));
        self.core.ime_surrounding = next.clone();
        self.on_display(move |window| window.update_ime_surrounding(next));
    }

    // ---- Windows on this looper ----

    /// Opens a window on this window's own looper, around the view
    /// `build` makes: what belongs to this window and is told things by
    /// it at once (a menu, a tip, an alert), where a window of its own
    /// work gets a looper of its own (`open_window`).
    /// Olo: `build`'s view laid out and drawn where nothing shows it, in
    /// a window `size` points large (its view may resize it, as a window
    /// that fits what it shows does) at `scale`, and read back as a PNG:
    /// handed to `done` in that window's own context (what it laid out
    /// can be read there: [`Self::cut_texts`], [`Self::agent_nodes`]),
    /// which then closes. It is drawn once what it shows has settled (no
    /// commit and no resize for [`OFFSCREEN_QUIET`]), or at
    /// [`OFFSCREEN_DEADLINE`] as it is then; a frame not read back by
    /// then is `Err`, in words, as is one where there's no GPU (a
    /// program with no display: laid out all the same). Drawn by the
    /// display thread with the windows' own pipelines and glyphs into a
    /// texture of its own; the GPU's copy is waited for and the PNG made
    /// on a worker, so no window's frame waits for it, and nothing the
    /// window on screen draws is touched.
    pub fn draw_offscreen<V: View>(
        &mut self,
        size: Size<Pixels>,
        scale: f32,
        build: impl FnOnce(&mut Cx<V>) -> V,
        done: impl FnOnce(Result<crate::OffscreenPicture, String>, &mut WindowCx) + 'static,
    ) -> Option<WindowId> {
        let mut spec = crate::WindowSpec::new("", f32::from(size.width), f32::from(size.height));
        spec.kind = crate::WindowKind::Offscreen { scale_hundredths: (scale.clamp(0.5, 4.0) * 100.0).round() as u16 };
        spec.focus = false;
        spec.resizable = false;
        let window = self.open_window_here(spec, build)?;
        let id = window.id;
        with_window(self.looper, id, |cx| {
            let wait = cx.window_state::<OffscreenWait>();
            wait.done = Some(Box::new(done));
            wait.opened = Some(Instant::now());
            wait.commits = u64::MAX;
            cx.offscreen_check();
        });
        Some(id)
    }

    /// An offscreen window: drawn now if what it shows has settled, else
    /// looked at again in a moment ([`Self::draw_offscreen`]).
    fn offscreen_check(&mut self) {
        let commits = self.core.commits;
        let pending = self.resize_pending() || self.core.needs_commit || !self.core.dirty_views.is_empty();
        let id = self.core.id;
        let (go, left) = {
            let wait = self.window_state::<OffscreenWait>();
            if wait.done.is_none() || wait.asked {
                return;
            }
            let pending = pending || wait.held;
            let waited = wait.opened.map_or(Duration::ZERO, |at| at.elapsed());
            let go = (!pending && wait.commits == commits) || waited >= OFFSCREEN_DEADLINE;
            wait.commits = commits;
            wait.asked = go;
            (go, (OFFSCREEN_DEADLINE + OFFSCREEN_READ).saturating_sub(waited))
        };
        if !go {
            self.looper.after(OFFSCREEN_QUIET, move |looper| {
                with_window(looper, id, |cx| cx.offscreen_check());
            });
            return;
        }
        display().post(move |on| {
            if let Some(stage) = on.stage(id) {
                stage.capture();
            }
        });
        // (A frame that's never read back ends at the deadline.)
        self.looper.after(left, move |looper| {
            with_window(looper, id, |cx| cx.offscreen_drawn(Err(format!("it was not drawn within {:.1} s", (OFFSCREEN_DEADLINE + OFFSCREEN_READ).as_secs_f32()))));
        });
    }

    /// In a window drawn offscreen ([`Self::draw_offscreen`]): what it
    /// shows waits for something on its way (a picture made on a worker),
    /// so it isn't drawn yet; `false` once it has come. Bounded all the
    /// same: it is drawn at the deadline, held or not. Nothing elsewhere.
    pub fn hold_offscreen(&mut self, held: bool) {
        if let Some(wait) = self.core.kept.get_mut(&std::any::TypeId::of::<OffscreenWait>()).and_then(|kept| kept.downcast_mut::<OffscreenWait>()) {
            wait.held = held;
        }
    }

    /// An offscreen window's frame came back (or why not): its `done`
    /// hears it, once, and the window closes.
    fn offscreen_drawn(&mut self, drawn: Result<crate::OffscreenPicture, String>) {
        let Some(done) = self.window_state::<OffscreenWait>().done.take() else { return };
        done(drawn, self);
        self.close_window();
    }

    /// Start a text tip without making its owner wait for a surface.
    /// On this looper, `ready` gets the handle if the tip opened and
    /// the owner is still shown.
    /// It can decline the tip or give its current contents and size.
    /// Returning None means the display is gone and no reply will come.
    pub fn open_text_tip<V: View>(
        &mut self,
        anchor: Bounds<Pixels>,
        place: crate::TipPlace,
        initial: (f32, f32),
        ready: impl FnOnce(&mut Looper, Option<LocalWindow<V>>) -> Option<(V, (f32, f32))> + Send + 'static,
    ) -> Option<WindowId> {
        let parent = self.core.id;
        let id = display().next_window_id();
        let kind = crate::WindowKind::Tip { parent, anchor, place, takes_pointer: false };
        let mut params = crate::WindowSpec { kind, focus: false, ..crate::WindowSpec::new("", initial.0, initial.1) }.params();
        params.opener = Some(parent);
        let looper = self.looper.handle();
        display()
            .try_post(move |on| {
                let link = WindowLink { looper: looper.clone(), id };
                let opened = on.open_window(id, params, link).map(|window| (window, PendingTip(Some(id))));
                // Queue the reply before the display dispatches the new
                // window's events. A dropped reply must close its surface too.
                looper.post(move |looper| {
                    let owner = looper.state::<Windows>().and_then(|w| w.map.get(&parent)).is_some_and(|c| !c.closed && !c.state.hidden);
                    let (opened, mut pending) = match opened {
                        Ok(opened) if owner => opened,
                        other => {
                            if let Err(e) = other {
                                tracing::warn!("could not open a tip: {e:#}");
                            }
                            ready(looper, None);
                            return;
                        }
                    };
                    let tip = LocalWindow { id, _view: std::marker::PhantomData };
                    let Some((view, (w, h))) = ready(looper, Some(tip)) else { return };
                    let building = Instant::now();
                    let mut core = Box::new(WindowCore::new(id, opened, "".into()));
                    pending.0 = None;
                    core.owner = Some(parent);
                    install(
                        looper,
                        core,
                        building,
                        |cx| {
                            if (w, h) != initial {
                                cx.resize_window(size(px(w), px(h)));
                            }
                            view
                        },
                        None,
                    );
                });
            })
            .then_some(id)
    }

    pub fn open_window_here<V: View>(&mut self, spec: crate::WindowSpec, build: impl FnOnce(&mut Cx<V>) -> V) -> Option<LocalWindow<V>> {
        let id = display().next_window_id();
        let title = spec.title.clone();
        let menu = spec.focus && matches!(spec.kind, crate::WindowKind::Popup { .. });
        // (One that closes with its parent belongs to no window here: the
        // display thread closes it with the parent it names by then.)
        let owned = !spec.closes_with_parent;
        let asked = Instant::now();
        // (Its parent, where it takes one, is this window: `WindowParams::opener`.)
        let mut params = spec.params();
        params.opener = Some(self.core.id);
        let opened = open(self.looper, id, params, title, build, None);
        // (Making a window isn't this window's work for its next frame:
        // most of it is the display thread making a surface and a
        // renderer while the looper waits, and the rest the new window's
        // own first view. A menu's opening read as a slow frame of the
        // window under it.)
        self.core.entered += asked.elapsed();
        match opened {
            Ok(id) => {
                let owner = self.core.id;
                if let Some(windows) = self.looper.state_mut::<Windows>() {
                    if spec.focus {
                        // Old keys must leave a replacement popup alone.
                        windows.opening = None;
                        windows.closing.retain(|_, target| match target {
                            KeyReturn::Menu(parent) => *parent != owner,
                            KeyReturn::Text(..) => false,
                        });
                    }
                    if let Some(core) = windows.map.get_mut(&id) {
                        core.owner = owned.then_some(owner);
                        core.owner_text = self.core.focused_text();
                        core.menu = menu;
                        if menu {
                            core.control_colors = self.core.control_colors;
                        }
                    }
                }
                Some(LocalWindow { id, _view: std::marker::PhantomData })
            }
            Err(e) => {
                tracing::warn!("a window couldn't be opened: {e:#}");
                None
            }
        }
    }

    /// Nothing more of the window is shown for `wait` at most, or until
    /// [`Self::release_commit`]: what it's becoming (another size, with
    /// what it asked for as it opened) is shown whole, not on its way.
    pub fn hold_commit(&mut self, wait: Duration) {
        let until = Instant::now() + wait;
        if self.core.commit_held.is_none_or(|held| held < until) {
            self.core.commit_held = Some(until);
        }
        // (Shown when the wait is over, whatever came.)
        let id = self.core.id;
        self.looper.after(wait + Duration::from_millis(1), move |looper| {
            with_window(looper, id, |cx| {
                if cx.core.commit_held.is_some_and(|held| held <= Instant::now()) {
                    cx.release_commit();
                }
            });
        });
    }

    /// Whether what the window is becoming is being held back
    /// ([`Self::hold_commit`]): what's laid out isn't what's shown.
    pub fn commit_is_held(&self) -> bool {
        self.core.commit_held.is_some()
    }

    /// What was held back is shown ([`Self::hold_commit`]).
    pub fn release_commit(&mut self) {
        if self.core.commit_held.take().is_some() {
            self.core.needs_commit = true;
        }
    }

    /// Its frames are held back now ([`Self::hold_commit`]): something it
    /// asked for (a window that fits what it shows, a new size) is still
    /// to come. The layout lint waits on it, not on time.
    pub fn commit_held(&self) -> bool {
        self.core.commit_held.is_some_and(|until| Instant::now() < until)
    }

    /// How app_server holds the window and whether the window is
    /// changing size. Views that ask follow changes to both.
    pub fn held_state(&self) -> WindowState {
        SIZE_READ.with(|r| r.set(true));
        self.core.state
    }

    /// Whether the window is full screen (as app_server last said). (A
    /// view whose `body` asks says what it shows again when that
    /// changes, as for [`Self::viewport_size`].)
    pub fn is_fullscreen(&self) -> bool {
        SIZE_READ.with(|r| r.set(true));
        self.core.state.fullscreen
    }

    /// Asks for the window full screen, or back: `is_fullscreen` and the
    /// view's next `body` follow once app_server has done it.
    pub fn toggle_fullscreen(&self) {
        self.on_display(|window| window.toggle_fullscreen());
    }

    /// Asks for the window full screen on the display named `name`
    /// ([`crate::display_names`]), moved there if it fills another; for
    /// None, or a display that has gone, the one it is on.
    pub fn fill_display(&self, name: Option<String>) {
        self.on_display(move |window| window.fill_display(name.as_deref()));
    }

    /// Asks for the window at its own size again, whether or not it is
    /// full screen yet: asked for a moment ago, it isn't
    /// ([`Self::toggle_fullscreen`] would ask for it once more).
    pub fn leave_full_screen(&self) {
        self.on_display(|window| window.leave_full_screen());
    }

    /// Keeps the screen from dimming, locking or sleeping while the
    /// window shows (a playing video), until called with `false` or the
    /// window closes.
    pub fn set_keep_awake(&self, on: bool) {
        self.on_display(move |window| window.set_keep_awake(on));
    }

    /// Asks for every key while the window is in front, Olo's shortcuts
    /// too (a remote desktop, a virtual machine), or stops asking. The
    /// person is asked once for each run of the program, and can take the
    /// keyboard back at any time, so its view hears when the keys are its
    /// own ([`View::keyboard_captured`]) and [`Self::captures_keyboard`]
    /// says whether they are now. They come as pressed: ⌘C as Super and C,
    /// not the Ctrl+C that a window otherwise gets. A window with nowhere
    /// to send such keys doesn't ask.
    pub fn set_keyboard_capture(&self, on: bool) {
        self.on_display(move |window| window.set_keyboard_capture(on));
    }

    /// Whether every key is the window's own now
    /// ([`Self::set_keyboard_capture`]).
    pub fn captures_keyboard(&self) -> bool {
        self.core.state.captures_keyboard
    }

    /// Draws the window in `gamut` from its next frame (Display P3 while
    /// it shows a photo wider than sRGB; HDR10, an HDR video): its sRGB
    /// colours converted as drawn, pictures in that space as they are.
    /// With `only_on_hdr`, only if the window is on a display whose HDR
    /// is on. Whether it does (the compositor must take the window's
    /// colours, wp_color_management_v1): asked of the display thread, so
    /// called when what's shown changes, not as it's drawn.
    pub fn set_gamut(&mut self, gamut: crate::Gamut, only_on_hdr: bool) -> bool {
        let id = self.core.id;
        let drawn =
            display().ask(move |on| on.stage(id).and_then(|stage| stage.with_window(|window| (!only_on_hdr || window.on_hdr_display()) && window.set_gamut(gamut))).unwrap_or(false)).unwrap_or(false);
        self.refresh();
        drawn
    }

    /// A handle another program's window can name to open over this
    /// one (xdg-foreign: Quick Look over a file panel), handed to `done`
    /// once the compositor says it, on the display thread; None if
    /// windows can't be exported.
    pub fn export_handle(&self, done: impl FnOnce(Option<String>) + Send + 'static) {
        self.on_display(move |window| window.export_handle(Box::new(done)));
    }

    /// A layer surface's margins from the edges it's anchored to (top,
    /// right, bottom, left; points): how one is moved (the camera bubble,
    /// dragged).
    pub fn set_layer_margin(&self, margin: (i32, i32, i32, i32)) {
        self.on_display(move |window| window.set_layer_margin(margin));
    }

    /// Ask the display thread to route pointer events to these rectangles
    /// in surface points. `None` restores the whole window. An empty list
    /// lets every click through. Rectangles must be finite with positive
    /// dimensions. Wayland rounds their edges out to whole points.
    /// Set the region again when opening a new surface after a reconnect.
    pub fn set_input_region(&self, region: Option<Vec<Bounds<Pixels>>>) {
        self.on_display(move |window| window.set_input_region(region));
    }

    /// A layer surface moved to other edges (top, bottom, left, right
    /// anchored) and given another exclusive zone (the points it keeps
    /// from windows along the edge it's on): Deskbar moved to another
    /// corner or edge of its display, without being opened again.
    pub fn set_layer_place(&self, anchor: (bool, bool, bool, bool), exclusive_zone: i32) {
        self.on_display(move |window| window.set_layer_place(anchor, exclusive_zone));
    }

    /// A layer surface takes the keyboard, or doesn't (a strip of
    /// banners takes it only while one has a field to type in).
    pub fn set_layer_keyboard(&self, keyboard: crate::LayerKeyboard) {
        self.on_display(move |window| window.set_layer_keyboard(keyboard));
    }

    /// An activation token made for this window (xdg-activation: what
    /// lets another program bring its window forward because the person
    /// clicked here), handed to `done` on the display thread; None if
    /// the compositor gives none.
    pub fn activation_token(&self, done: impl FnOnce(Option<String>) + Send + 'static) {
        self.on_display(move |window| window.activation_token(Box::new(done)));
    }

    /// Drags `drag` out of the window to another app or a folder
    /// (Wayland's data device), while the press that began it is down.
    /// What comes back resolves, when the drag is over, to what it was
    /// dropped as (None: cancelled).
    pub fn start_drag(&mut self, drag: crate::OutgoingDrag) -> futures::channel::oneshot::Receiver<Option<crate::DragAction>> {
        // The press that began it is the drag's now: the display takes its
        // release (the drag ends where it's let go of, and the window isn't
        // told), so nothing here stays pressed waiting for it. Kept, the
        // next release over what was pressed clicked it: a banner's picture
        // dragged out and let go of, then a press on its Delete taken off
        // it onto the card, opened the card.
        self.release_presses();
        let (done, over) = futures::channel::oneshot::channel();
        self.on_display(move |window| window.start_drag(drag, done));
        over
    }

    /// Cancel the window's pending clicks without activating any control.
    /// Use this when a drag or another window takes the release.
    pub fn release_presses(&mut self) {
        for (id, _) in std::mem::take(&mut self.core.pressed) {
            if let Some(node) = self.core.nodes.get_mut(id)
                && node.pressed
            {
                node.pressed = false;
                self.core.state_changed(id);
            }
        }
    }

    /// Whether anything is held pressed in the window (its release to
    /// come): for a test that a drag took its press with it.
    #[doc(hidden)]
    pub fn presses_held(&self) -> usize {
        self.core.pressed.len()
    }

    /// What the input method was last told of the element with the
    /// keyboard: what the element is for (None where it takes no typing),
    /// and the text around its caret, if it is offered any. For a test
    /// that a secret stays out of it.
    #[doc(hidden)]
    pub fn input_method_told(&self) -> (Option<crate::TextPurpose>, Option<String>) {
        (self.core.text_input_told.flatten().map(|(_, purpose)| purpose), self.core.ime_surrounding.as_ref().map(|c| c.text.clone()))
    }

    /// The window's clock ticks now, in a window with no display: it
    /// gets no frames, so its clock never goes by itself. What asked to
    /// be drawn again (`Painter::paint_again_within`) is, where it can be
    /// seen. For a test of something that moves with time.
    #[doc(hidden)]
    pub fn headless_tick(&mut self) {
        self.tick_clock();
    }

    /// How soon what was drawn since the clock last ticked asked to be
    /// drawn again (`Painter::paint_again_within`), in seconds; None
    /// where nothing did. For a test that what moves with time asks,
    /// and what doesn't rests, with no time let pass.
    #[doc(hidden)]
    pub fn headless_paint_asked(&self) -> Option<f64> {
        let finest = self.core.clock.finest;
        (finest < f64::MAX).then_some(finest)
    }

    /// How soon a view says what it shows again by itself, what it said
    /// of the time no longer true (`holds_until`); None where none will.
    /// For a test of a time said relative to now, with no time let pass.
    #[doc(hidden)]
    pub fn headless_wakes_within(&self) -> Option<Duration> {
        let now = Instant::now();
        self.core.views.values().filter_map(|v| v.wakes.map(|(at, _)| at.saturating_duration_since(now))).min()
    }

    /// A window with no display (a headless run: the layout lint's
    /// tests) takes this scale, as if a compositor gave it.
    #[doc(hidden)]
    pub fn set_headless_scale(&self, scale: f32) {
        self.on_display(move |window| window.set_headless_scale(scale));
    }

    /// A click at `at` (in the window), as if the person made it there,
    /// once what's running now is done: for showing someone where
    /// something is (a control on a tab that isn't showing: its tab is
    /// chosen as a click would choose it, `olo_kit::spotlight`). The
    /// pointer itself isn't moved, and what's under it is found again
    /// when it next moves.
    pub fn click_at(&mut self, at: Point<Pixels>) {
        let id = self.core.id;
        let (button, modifiers) = (crate::MouseButton::Left, crate::Modifiers::default());
        for input in [
            crate::PlatformInput::MouseMove(crate::MouseMoveEvent { position: at, pressed_button: None, modifiers }),
            crate::PlatformInput::MouseDown(crate::MouseDownEvent { button, position: at, modifiers, click_count: 1, first_mouse: false }),
            crate::PlatformInput::MouseUp(crate::MouseUpEvent { button, position: at, modifiers, click_count: 1 }),
        ] {
            self.looper.defer(move |looper| deliver(looper, id, WindowEvent::Input(input, 0, false, None)));
        }
    }

    /// A window with no display made the one the person is using (or
    /// no longer), as a compositor says it: told to it, and to its view
    /// (`View::window_activated`), as it is on a display.
    #[doc(hidden)]
    pub fn headless_active(&self, active: bool) {
        self.on_display(move |window| window.headless_active(active));
    }

    /// A window with no display put out of sight (minimized, on a
    /// workspace not shown) or back, as a compositor says it: told to it,
    /// and to its view (`View::window_shown`), as it is on a display.
    #[doc(hidden)]
    pub fn headless_suspended(&self, suspended: bool) {
        let id = self.core.id;
        display().post(move |on| {
            if let Some(stage) = on.stage(id) {
                stage.with_window(|window| window.headless_suspended(suspended));
                stage.tell_state();
            }
        });
    }

    /// Give a headless window the size and state a compositor would
    /// send in one configure, including an intermediate step of a glide.
    #[doc(hidden)]
    pub fn headless_configure(&self, size: Size<Pixels>, state: WindowState) {
        let id = self.core.id;
        display().post(move |on| {
            if let Some(stage) = on.stage(id)
                && let Some(Some(scale)) = stage.with_window(|w| w.headless_configure(size, state))
            {
                stage.resized(size, scale);
            }
        });
    }

    /// Clicks at `at` on a headless display. The window's looper replies
    /// after the release. A subsequent query then follows any messages
    /// the click handlers sent to the window.
    #[doc(hidden)]
    pub fn headless_click(&self, at: Point<Pixels>) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let looper = self.looper.handle();
        self.on_display(move |window| {
            let (button, modifiers) = (crate::MouseButton::Left, crate::Modifiers::default());
            window.headless_input(crate::PlatformInput::MouseMove(crate::MouseMoveEvent { position: at, pressed_button: None, modifiers }));
            window.headless_input(crate::PlatformInput::MouseDown(crate::MouseDownEvent { button, position: at, modifiers, click_count: 1, first_mouse: false }));
            window.headless_input(crate::PlatformInput::MouseUp(crate::MouseUpEvent { button, position: at, modifiers, click_count: 1 }));
            looper.post(move |_| {
                let _ = tx.send(());
            });
        });
        rx
    }

    /// The pointer moved to `at` (with `button` and `modifiers` held) over a window with
    /// no display, as if the person moved it: through the display
    /// thread, which sends the looper only the moves that matter. The
    /// receiver hears once it has decided (what it sent is on the
    /// looper's queue by then).
    #[doc(hidden)]
    pub fn headless_move(&self, at: Point<Pixels>, button: Option<crate::MouseButton>, modifiers: Modifiers) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            window.headless_input(crate::PlatformInput::MouseMove(crate::MouseMoveEvent { position: at, pressed_button: button, modifiers }));
            let _ = tx.send(());
        });
        rx
    }

    /// What a drag-and-drop tells a window (something dragged over it,
    /// moved, dropped, gone), told to a window with no display as the
    /// platform tells it: through the display thread, as
    /// [`Self::headless_move`]'s moves are, the receiver hearing once it's
    /// on the looper's queue.
    #[doc(hidden)]
    pub fn headless_drop(&self, event: crate::FileDropEvent) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            window.headless_input(crate::PlatformInput::FileDrop(event));
            let _ = tx.send(());
        });
        rx
    }

    /// A press (`down`) or release of `button` at `at`, over a window with
    /// no display, as if the person made it: through the display thread
    /// as [`Self::headless_move`]'s moves are, the receiver hearing once
    /// it's on the looper's queue.
    #[doc(hidden)]
    pub fn headless_button(&self, at: Point<Pixels>, button: crate::MouseButton, down: bool) -> std::sync::mpsc::Receiver<()> {
        self.headless_button_with(at, button, down, Modifiers::default())
    }

    /// [`Self::headless_button`] with `modifiers` held: a Shift-click, a ⌘-click (`platform`)
    /// or a Ctrl-click, as a list reads them off the press.
    #[doc(hidden)]
    pub fn headless_button_with(&self, at: Point<Pixels>, button: crate::MouseButton, down: bool, modifiers: Modifiers) -> std::sync::mpsc::Receiver<()> {
        self.headless_clicks(at, button, down, modifiers, 1)
    }

    /// [`Self::headless_button_with`] as press `clicks` of a quick run, its release too: 2
    /// for a double click's second press, which a list opens its row at the release of.
    #[doc(hidden)]
    pub fn headless_clicks(&self, at: Point<Pixels>, button: crate::MouseButton, down: bool, modifiers: Modifiers, clicks: usize) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            window.headless_input(if down {
                crate::PlatformInput::MouseDown(crate::MouseDownEvent { button, position: at, modifiers, click_count: clicks, first_mouse: false })
            } else {
                crate::PlatformInput::MouseUp(crate::MouseUpEvent { button, position: at, modifiers, click_count: clicks })
            });
            let _ = tx.send(());
        });
        rx
    }

    /// Sends a single press, repeat or release through the headless
    /// display. The receiver hears once the event reaches the looper queue.
    #[doc(hidden)]
    pub fn headless_key_event(&self, event: impl crate::KeyEvent + Send) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            window.headless_input(event.to_platform_input());
            let _ = tx.send(());
        });
        rx
    }

    /// A key pressed and let go over a window with no display, as if the
    /// person typed it (`keystroke` as [`crate::Keystroke::parse`] reads
    /// it: "tab", "space", "shift-tab"): through the display thread, as a
    /// button's is. The receiver hears once both are on the looper's
    /// queue; never, for words that aren't a keystroke.
    #[doc(hidden)]
    pub fn headless_key(&self, keystroke: &str) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let Ok(keystroke) = crate::Keystroke::parse(keystroke) else { return rx };
        self.on_display(move |window| {
            window.headless_input(crate::PlatformInput::KeyDown(crate::KeyDownEvent { keystroke: keystroke.clone(), is_held: false }));
            window.headless_input(crate::PlatformInput::KeyUp(crate::KeyUpEvent { keystroke }));
            let _ = tx.send(());
        });
        rx
    }

    /// [`WindowCx::headless_key`] made with the right Ctrl held: the
    /// command key (⌘) as app_server sends it to one of Olo's terminals
    /// (⌘C as "ctrl-shift-c"), which a terminal tells from its program's
    /// own Ctrl by it ([`crate::right_control_held`]).
    #[doc(hidden)]
    pub fn headless_command_key(&self, keystroke: &str) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let Ok(keystroke) = crate::Keystroke::parse(keystroke) else { return rx };
        self.on_display(move |window| {
            let held = |on: bool| crate::platform::RIGHT_CONTROL.store(on, std::sync::atomic::Ordering::Relaxed);
            held(true);
            window.headless_input(crate::PlatformInput::KeyDown(crate::KeyDownEvent { keystroke: keystroke.clone(), is_held: false }));
            window.headless_input(crate::PlatformInput::KeyUp(crate::KeyUpEvent { keystroke }));
            held(false);
            let _ = tx.send(());
        });
        rx
    }

    /// The wheel turned `delta` points (down: positive) with the pointer
    /// at `at`, over a window with no display, as if the person turned
    /// it: through the display thread, which scrolls what's under it
    /// itself and tells the looper where it got to. The receiver hears
    /// once it has (what it sent is on the looper's queue by then).
    #[doc(hidden)]
    pub fn headless_wheel(&self, at: Point<Pixels>, delta: Point<Pixels>) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            let delta = crate::ScrollDelta::Pixels(crate::point(-delta.x, -delta.y));
            window.headless_input(crate::PlatformInput::ScrollWheel(crate::ScrollWheelEvent { position: at, delta, ..Default::default() }));
            let _ = tx.send(());
        });
        rx
    }

    /// Where a window with no display was last told its external
    /// pictures show (`Painter::place_external`), as a compositor would
    /// be told: those not listed are hidden. Read on the display thread,
    /// after what it was sent before.
    #[doc(hidden)]
    pub fn headless_externals(&self) -> std::sync::mpsc::Receiver<Vec<(u64, Bounds<Pixels>)>> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            let _ = tx.send(window.placed_externals());
        });
        rx
    }

    /// How many times a window with no display was asked to come forward
    /// (`activate_window`, a raise), as a compositor would be asked. Read
    /// on the display thread, after what it was sent before.
    #[doc(hidden)]
    pub fn headless_activations(&self) -> std::sync::mpsc::Receiver<u64> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.on_display(move |window| {
            let _ = tx.send(window.activations());
        });
        rx
    }

    /// Shows `buffer` as the picture `key` (another program's memory on
    /// the GPU, an Agent Screen's frame), in place of the one before,
    /// where a drawing placed it (`Painter::place_external`), at once,
    /// with no frame of this window's. The buffer it replaces is
    /// released (`ExternalBuffer::released`) once the compositor is done
    /// with it. None lets `key` go with its buffers.
    pub fn set_external_buffer(&self, key: u64, buffer: Option<crate::ExternalBuffer>) {
        self.on_display(move |window| window.set_external_buffer(key, buffer));
    }

    /// Show a checked bitmap or dma-buf where `Painter::place_external`
    /// placed it. Use `set_external_buffer(key, None)` to retire the surface.
    pub fn present_external(&self, key: u64, frame: crate::ExternalFrame) {
        self.on_display(move |window| window.present_external(key, frame));
    }

    /// Stops a timer (`Cx::every`, `Cx::after_do`): it doesn't fire
    /// again, or at all.
    /// View `view`'s body again at `at` (what it said of the time holds
    /// until then, `holds_until`): its one such timer moved there, or
    /// gone with None; kept if it's for that time already.
    fn wake_view_at(&mut self, view: ViewId, at: Option<Instant>) {
        let Some(slot) = self.core.views.get_mut(view) else { return };
        if slot.wakes.map(|(t, _)| t) == at {
            return;
        }
        if let Some((_, timer)) = slot.wakes.take() {
            self.looper.cancel(timer);
        }
        let Some(at) = at else { return };
        let window = self.core.id;
        let timer = self.looper.after(at.saturating_duration_since(Instant::now()), move |looper| {
            with_window(looper, window, |cx| {
                if let Some(slot) = cx.core.views.get_mut(view) {
                    slot.wakes = None;
                }
                cx.core.invalidate_view(view);
            });
        });
        if let Some(slot) = self.core.views.get_mut(view) {
            slot.wakes = Some((at, timer));
        }
    }

    pub fn cancel(&mut self, timer: olo_app::TimerId) {
        self.looper.cancel(timer);
    }

    /// Whether files are being dragged over the window from somewhere
    /// else (what would take them, `on_drop`, can show it: it's hovered
    /// as under the pointer meanwhile).
    pub fn files_dragged_over(&self) -> bool {
        self.core.dropping.is_some()
    }

    /// Brings the window forward and gives it the keyboard.
    pub fn activate_window(&mut self) {
        self.core.asked_forward = ASKED_FORWARD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        self.on_display(|window| window.activate());
    }

    /// Brings the window forward with a token another program handed
    /// over for it (a notification's action: the notification service's
    /// own, so the compositor lets it take the keyboard).
    pub fn activate_window_with_token(&mut self, token: &str) {
        self.core.asked_forward = ASKED_FORWARD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let token = token.to_owned();
        self.on_display(move |window| window.activate_with_token(&token));
    }

    /// When the window last asked to come forward
    /// ([`activate_window`](Self::activate_window) or
    /// [`activate_window_with_token`](Self::activate_window_with_token)):
    /// a count the program's windows share, taken as each asks (0: never).
    /// It is the order the program asked in, not the order the display
    /// heard. Two windows on one looper that call `activate_window` get
    /// their tokens in turn, so the display brings the later forward last
    /// and it has the keyboard. Windows on different loopers can reach the
    /// display in either order, and `activate_window_with_token` uses its
    /// token at once, ahead of an `activate_window` still waiting for its
    /// own. A test on the headless display, which has no keyboard, checks
    /// this count instead.
    pub fn asked_forward(&self) -> u64 {
        self.core.asked_forward
    }

    /// Moves the window with the pointer, as if dragged by its tab,
    /// while a button is held.
    pub fn start_window_move(&mut self) {
        self.on_display(|window| window.start_window_move());
    }

    /// Sends the window's first view (the one it was opened round: a
    /// kit's frame) a message, taken once what's running now is done.
    /// Nothing, if it isn't a `V`.
    pub fn send_root<V: View>(&mut self, message: V::Message) {
        let Some(view) = self.core.root_view else { return };
        let id = self.core.id;
        self.looper.defer(move |looper| deliver_to_view_if::<V>(looper, id, view, |v, cx| v.message(message, cx)));
    }

    /// The displays changed: the window's first view and its own hear.
    pub(crate) fn displays_changed(&mut self) {
        let views: Vec<ViewId> = [self.core.root_view, self.core.main_view].into_iter().flatten().collect();
        for (i, view) in views.iter().enumerate() {
            if i == 0 || views[0] != *view {
                self.with_any_view(*view, |v, id, cx| v.displays_changed(id, cx));
            }
        }
    }

    /// What the window's own view keeps across an upgrade in place
    /// (`View::save_state`).
    pub fn save_state(&mut self) -> Option<String> {
        let view = self.core.main_view.or(self.core.root_view)?;
        self.with_any_view(view, |v, id, cx| v.save_state(id, cx)).flatten()
    }

    /// Asks for the window to be this size (app_server may give
    /// another: a window in a tile keeps its tile's).
    pub fn resize_window(&mut self, size: Size<Pixels>) {
        // (Exactly the size it has, with none asked on the way, comes back
        // as no new size: the stage tells the looper of a change only, so
        // nothing is pending. Waited for, it stayed pending till the next
        // resize, and a test settling the window waited its whole 20
        // seconds each time. Any other size is told, half a point more
        // too, and so is the one it had after another asked on the way.)
        self.core.size_asked = (self.core.size_asked.is_some() || size != self.core.size).then_some(size);
        self.on_display(move |window| window.resize(size));
    }

    /// A size it asked for ([`Self::resize_window`]) hasn't come yet. (A
    /// compositor may give another and never that one: the layout lint,
    /// whose headless display gives what's asked, waits on it.)
    pub fn resize_pending(&self) -> bool {
        self.core.size_asked.is_some()
    }

    // ---- The window ----

    pub fn window_id(&self) -> WindowId {
        self.core.id
    }

    /// The window's content, in points. (A view whose `body` asks says
    /// what it shows again when the window is sized.)
    pub fn viewport_size(&self) -> Size<Pixels> {
        SIZE_READ.with(|r| r.set(true));
        self.core.size
    }

    /// The window's size rounded to whole points. Use it to keep one
    /// dimension while changing the other, or to restore a window after
    /// a temporary resize. At 1.25×, a 266-point window spans 333 device
    /// pixels. Carrying all 266.4 points into the next resize can widen
    /// the window as the scale changes.
    ///
    /// Use [`Self::viewport_size`] for layout and painting. For a
    /// deliberately fractional size, keep the original dimensions and
    /// pass them directly to [`Self::resize_window`].
    pub fn whole_point_window_size(&self) -> Size<Pixels> {
        self.viewport_size().map(|n| n.round())
    }

    /// Device pixels to a point on the window's display.
    pub fn scale_factor(&self) -> f32 {
        self.core.gfx.scale_factor
    }

    pub fn rem_size(&self) -> Pixels {
        self.core.gfx.rem_size
    }

    /// How text is drawn for the display the window is on.
    pub fn text_rendering(&self) -> TextRendering {
        self.core.gfx.text_rendering
    }

    pub fn text_system(&self) -> &Arc<WindowTextSystem> {
        &self.core.gfx.text_system
    }

    /// Draws the colour glyphs (emoji) of `texts` in `font` at
    /// `font_size`, for this window's scale, ahead of need and off its
    /// looper, in the order given, so the frames that show them only
    /// copy them. They're kept for every window of the program after
    /// (`TextSystem::forget_kept_glyphs` lets go): a picker of emoji
    /// opened again and again, each time a new window.
    pub fn warm_text(&self, font: &crate::Font, font_size: Pixels, texts: impl Into<Arc<[crate::SharedString]>>) {
        let font_id = self.core.gfx.text_system.resolve_font(font);
        self.core.gfx.text_system.warm_text(font_id, font_size, self.core.gfx.scale_factor, texts.into());
    }

    /// The text style everything in the window starts from.
    pub fn set_text_style(&mut self, style: TextStyle) {
        if self.core.gfx.text_style != style {
            self.core.gfx.text_style = style;
            self.refresh();
        }
    }

    /// Something kept with the window, one of each type (made the first
    /// time it's asked for): a kit's own state for the window.
    pub fn window_state<T: Default + 'static>(&mut self) -> &mut T {
        self.core.kept.entry(std::any::TypeId::of::<T>()).or_insert_with(|| Box::new(T::default())).downcast_mut().expect("kept by its type")
    }

    /// Something kept with the window by `key`, one of each type and
    /// key (made by `make` the first time it's asked for): what an
    /// element built again each time its view says what it shows keeps
    /// between (a control's own fields, its scroller, its keyboard's
    /// name), by the id its view gives it. Kept as long as the window.
    pub fn keyed_state<T: 'static>(&mut self, key: impl Into<SharedString>, make: impl FnOnce(&mut WindowCx) -> T) -> std::rc::Rc<T> {
        let key = (std::any::TypeId::of::<T>(), key.into());
        if let Some(kept) = self.core.keyed.get(&key).cloned().and_then(|kept| kept.downcast::<T>().ok()) {
            return kept;
        }
        let made = std::rc::Rc::new(make(self));
        self.core.keyed.insert(key, made.clone());
        made
    }

    /// Hears what a view emits, from outside any view (what an element
    /// keeps with the window: a control's own fields).
    pub fn subscribe_to<T: View, E: 'static>(&mut self, child: &Child<T>, f: impl Fn(&E, &mut WindowCx) + 'static) {
        let subscriber: crate::view::Subscriber = std::rc::Rc::new(move |event, cx| {
            if let Some(event) = event.downcast_ref::<E>() {
                f(event, cx);
            }
        });
        if let Some(slot) = self.core.views.get_mut(child.id()) {
            slot.subscribers.push((std::any::TypeId::of::<E>(), subscriber));
        }
    }

    /// What the window shows, for agents: everything that says what it
    /// is, in painting order, where it is now and what shows of it.
    /// This is the window's tree itself, kept: nothing is drawn for it.
    pub fn agent_nodes(&self) -> Vec<crate::agent::Node> {
        self.controls(TreeScope::Agents)
    }

    fn controls(&self, scope: TreeScope) -> Vec<crate::agent::Node> {
        let mut out = Vec::new();
        if let Some(root) = self.core.root {
            let window = Bounds { origin: Point::default(), size: self.core.size };
            self.core.agent_nodes(scope, root, window, Point::default(), &mut out);
        }
        out
    }

    /// For each of [`Self::agent_nodes`]' nodes, in the same order, the
    /// element it comes from and each holding it, innermost first, named
    /// as [`crate::Painter::lineage`] names them: what holds what, for a
    /// layout review (a line a tab view holds is in its pane, wherever it
    /// is laid out).
    pub fn agent_lineages(&self) -> Vec<Vec<u64>> {
        self.control_lineages(TreeScope::Agents)
    }

    /// Layout and text review include decorative controls and their ancestry.
    pub fn review_controls(&self) -> (Vec<crate::agent::Node>, Vec<Vec<u64>>) {
        (self.controls(TreeScope::Drawing), self.control_lineages(TreeScope::Drawing))
    }

    fn control_lineages(&self, scope: TreeScope) -> Vec<Vec<u64>> {
        let Some(root) = self.core.root else { return Vec::new() };
        let mut sources = Vec::new();
        self.core.agent_sources(scope, root, &mut sources);
        sources.into_iter().map(|id| self.core.lineage(id)).collect()
    }

    /// Where what is hidden keeps its room (`invisible`: laid out, never
    /// shown or drawn), each outermost hidden node's bounds as it would
    /// show: room kept for another state (Preferences ▸ Rex's caution, a
    /// tab view's pages not chosen), which a layout review counts as what
    /// the window shows, not as empty space at its foot.
    pub fn kept_room(&self) -> Vec<Bounds<Pixels>> {
        let core = &*self.core;
        let hidden = |id: NodeId| core.nodes.get(id).is_some_and(|n| n.style.visibility == crate::Visibility::Hidden);
        let mut out = Vec::new();
        for (id, node) in core.nodes.iter() {
            if !hidden(id) {
                continue;
            }
            // (The outermost hidden one, in the window: nothing over it
            // hidden, and its line of holders up to the root.)
            let mut at = node.parent;
            let mut outermost = Some(id) == core.root;
            while let Some(up) = at {
                if hidden(up) {
                    outermost = false;
                    break;
                }
                if Some(up) == core.root {
                    outermost = true;
                    break;
                }
                at = core.nodes.get(up).and_then(|n| n.parent);
            }
            if outermost {
                let shift = core.shift_at(id);
                out.push(Bounds { origin: point(node.bounds.origin.x + shift.x, node.bounds.origin.y + shift.y), size: node.bounds.size });
            }
        }
        out
    }

    /// Gives the keyboard to what [`Self::agent_nodes`]' node `index`
    /// is (app_server's keyboard hints, picking a text field, a slider or
    /// a scroll bar, which a click would change): the element it comes
    /// from, or the nearest that holds it and takes the keyboard (an
    /// editor's text, said by its drawing, is its view's). Whether
    /// anything took it.
    pub fn focus_agent_node(&mut self, index: usize) -> bool {
        let Some(root) = self.core.root else { return false };
        let mut sources = Vec::new();
        self.core.agent_sources(TreeScope::Agents, root, &mut sources);
        let mut at = sources.get(index).copied();
        while let Some(id) = at {
            let Some(node) = self.core.nodes.get(id) else { return false };
            if node.inter.as_ref().is_some_and(|i| i.focusable && !i.disabled) {
                self.focus_node(Some(id));
                return true;
            }
            at = node.parent;
        }
        false
    }

    /// How many times the window has shown something new (for what
    /// keeps something worked out from what shows, to know it's stale).
    pub fn commit_count(&self) -> u64 {
        self.core.commits
    }

    /// Every text that doesn't show in full: where what shows of it is,
    /// and the whole of it.
    pub fn cut_texts(&self) -> Vec<(Bounds<Pixels>, SharedString)> {
        self.cuts(TreeScope::Drawing)
    }

    /// Full labels for the agent tree, excluding decorative subtrees.
    pub fn agent_cut_texts(&self) -> Vec<(Bounds<Pixels>, SharedString)> {
        self.cuts(TreeScope::Agents)
    }

    fn cuts(&self, scope: TreeScope) -> Vec<(Bounds<Pixels>, SharedString)> {
        let mut out = Vec::new();
        if let Some(root) = self.core.root {
            let window = Bounds { origin: Point::default(), size: self.core.size };
            self.core.cut_texts(scope, root, window, Point::default(), &mut out);
        }
        out
    }

    /// Puts something with the window for drawings to fill in
    /// (`Painter::ext`): what a layout review collects.
    pub fn set_paint_ext(&mut self, ext: Option<Box<dyn std::any::Any>>) -> Option<Box<dyn std::any::Any>> {
        std::mem::replace(&mut self.core.gfx.ext, ext)
    }

    /// Tries to show what changed. False while input needs the current
    /// layout, before the first size arrives, after the window closes,
    /// and from inside one of the window's own views (its handler or its
    /// body running): the view is out of its place then, and the window
    /// is drawn once it is back.
    ///
    /// A window out of sight also draws what it keeps for the next frame
    /// (`Cx::invalidate_at_frame`), so whoever reads it gets its latest
    /// changes. A caller that ran at every change would have them all
    /// drawn there, where nobody sees them.
    #[must_use = "Use flush_then to read the layout if it cannot be drawn yet"]
    pub fn flush_now(&mut self) -> bool {
        if self.core.state.hidden {
            self.core.release_at_frame(true);
        }
        self.flush()
    }

    /// Read the new layout as soon as the window can draw it. Closing
    /// the window drops the request along with its other callbacks.
    pub fn flush_then(&mut self, read: impl FnOnce(&mut WindowCx) + 'static) {
        if self.flush_now() {
            read(self);
        } else {
            self.after_flush(read);
        }
    }

    /// Whether the window has the keyboard. (A view whose `body` asks
    /// says what it shows again when that changes: what's selected in
    /// it is drawn by it.)
    ///
    /// A window with a menu of its own open is as active as it was: the
    /// menu has the keyboard for it (what's selected in the window, and
    /// what has its keyboard, look as they did while the menu is up, as
    /// in BeOS, where a window's menus never took its activation).
    pub fn is_window_active(&self) -> bool {
        ACTIVE_READ.with(|r| r.set(true));
        self.core.active || self.has_menu_open()
    }

    /// Whether the compositor still needs this window to draw. A share,
    /// the overview or another window covering this one can leave this
    /// true. It also defaults to true on servers that never send the
    /// suspended state. See [`crate::View::window_shown`].
    pub fn is_window_shown(&self) -> bool {
        !self.core.state.hidden
    }

    /// Whether a menu of this window's (or a menu of that one's) is open.
    /// It still is while it hands over what the person chose.
    fn has_menu_open(&self) -> bool {
        let Some(windows) = self.looper.state::<Windows>() else { return false };
        let mut owners = vec![self.core.id];
        let mut found = false;
        // (Menus of menus: a few deep at most.)
        for _ in 0..8 {
            let open = windows.map.values().filter(|c| c.menu && !c.closed).filter_map(|c| Some((c.id, c.owner?)));
            let next: Vec<WindowId> = open.chain(windows.menus.iter().copied()).filter(|(_, owner)| owners.contains(owner)).map(|(id, _)| id).collect();
            if next.is_empty() {
                break;
            }
            found = true;
            owners = next;
        }
        found
    }

    /// Where the pointer is in the window (as last seen: its moves the
    /// looper wasn't sent too, `Commit::motion`).
    pub fn mouse_position(&self) -> Point<Pixels> {
        self.core.pointer_at()
    }

    pub fn modifiers(&self) -> Modifiers {
        self.core.modifiers
    }

    /// The display the window is on, in points (None until it's known).
    pub fn display_bounds(&self) -> Option<Bounds<Pixels>> {
        self.core.display
    }

    /// The refresh rate of this window's output, when the display reports one.
    pub fn display_refresh_hz(&self) -> Option<f64> {
        (self.core.refresh_mhz >= 10_000).then(|| f64::from(self.core.refresh_mhz) / 1000.)
    }

    /// Whether the window is a surface of the desktop's own (a layer's,
    /// the lock screen's): it belongs to its display.
    pub fn is_shell_surface(&self) -> bool {
        self.core.shell
    }

    /// The window's `wl_surface` id, which app_server names it by.
    pub fn surface_id(&self) -> Option<u32> {
        self.core.surface_id
    }

    pub fn window_title(&self) -> SharedString {
        self.core.title.clone()
    }

    /// Set window-local sRGB colors. Newly opened menus inherit these
    /// choices, while other windows and alerts keep their own palette.
    pub fn set_control_colors(&mut self, colors: ControlColors) {
        if self.core.control_colors != colors {
            self.core.control_colors = colors;
            COLORS.set(colors);
            self.refresh();
        }
    }

    /// Choose the sRGB accent of this window’s frame while it has
    /// focus. Pass `None` to follow the desktop theme again. A new
    /// window starts with the theme, including one restored on reload.
    pub fn set_active_border(&mut self, color: Option<[u8; 3]>) {
        if self.core.active_border != color {
            self.core.active_border = color;
            self.on_display(move |window| window.set_active_border(color));
        }
    }

    pub fn set_window_title(&mut self, title: impl Into<SharedString>) {
        let title = title.into();
        if self.core.title != title {
            self.core.title = title.clone();
            self.on_display(move |window| window.set_title(&title));
        }
    }

    /// The window's xdg-toplevel-tag words, as last set
    /// (`WindowSpec::toplevel_tag` until then).
    pub fn toplevel_tag(&self) -> &str {
        &self.core.toplevel_tag
    }

    /// The window's xdg-toplevel-tag words are `tag` from now on, told
    /// to the compositor before any frame of what the window shows after
    /// this: for a word about what it is to show (`private`, before
    /// anything private is drawn).
    pub fn set_toplevel_tag_now(&mut self, tag: impl Into<String>) {
        let tag = tag.into();
        if self.core.toplevel_tag == tag && self.core.tag_after_frame.is_none() {
            return;
        }
        self.core.toplevel_tag = tag.clone();
        // (Words still on their way after a frame are older: never said.)
        self.core.tag_after_frame = None;
        let id = self.core.id;
        display().post(move |on| {
            if let Some(stage) = on.stage(id) {
                stage.set_toplevel_tag_now(&tag);
            }
        });
    }

    /// The window's xdg-toplevel-tag words are `tag` from now on, told
    /// to the compositor only once a frame of what the window shows after
    /// this is on screen: for a word taken away when what it was about
    /// has gone (`private`, after the last private frame). A frame is
    /// drawn for it even if nothing else changed.
    pub fn set_toplevel_tag_after_frame(&mut self, tag: impl Into<String>) {
        let tag = tag.into();
        if self.core.toplevel_tag == tag {
            return;
        }
        self.core.toplevel_tag = tag.clone();
        self.core.tag_after_frame = Some(tag);
        self.core.needs_commit = true;
    }

    /// Has the display thread do something with the window (what only
    /// it can: the surface is its).
    pub(crate) fn on_display(&self, f: impl FnOnce(&mut dyn PlatformWindow) + Send + 'static) {
        let id = self.core.id;
        display().post(move |on| {
            if let Some(stage) = on.stage(id) {
                stage.with_window(f);
            }
        });
    }

    /// Keep the window open while it saves a draft or asks for a decision.
    /// Call this in [`View::close_requested`] before returning false, including
    /// on repeat requests. Finish with [`Self::close_window`] on success or
    /// [`Self::cancel_deferred_close`] to keep the window and cancel Quit.
    pub fn defer_close(&mut self) {
        self.core.deferred_close = true;
    }

    /// A tab is waiting for a save operation or a decision before closing.
    pub fn close_deferred(&self) -> bool {
        self.core.deferred_close
    }

    /// Decline the pending close once. A resident app can then stay
    /// open after its other windows finish saving.
    pub fn cancel_deferred_close(&mut self) {
        if std::mem::take(&mut self.core.deferred_close) {
            crate::app::close_refused();
        }
    }

    /// Close one submenu from the keyboard. Pass any further plain
    /// Escape or Left presses already on their way to its parent menu.
    /// The window under the menus never takes them.
    pub fn close_submenu(&mut self) {
        self.close_window();
        let Some(parent) = self.core.owner.filter(|_| self.core.menu) else { return };
        let Some(windows) = self.looper.state_mut::<Windows>() else { return };
        if !windows.map.get(&parent).is_some_and(|owner| owner.menu && !owner.closed) {
            return;
        }
        self.return_keys(KeyReturn::Menu(parent));
    }

    /// Close a dialog or a menu from the keyboard. Deliver printable
    /// characters already sent to it to the field that opened it, if it
    /// still has focus. Never pass shortcuts, repeats or control keys.
    pub fn close_returning_text(&mut self) {
        self.close_window();
        if let (Some(owner), Some(node)) = (self.core.owner, self.core.owner_text) {
            self.return_keys(KeyReturn::Text(owner, node));
        }
    }

    fn return_keys(&mut self, target: KeyReturn) {
        let id = self.core.id;
        let Some(windows) = self.looper.state_mut::<Windows>() else { return };
        windows.closing.insert(id, target);
        // End this turn first so close_surface is already in the display
        // queue. By the time the display posts back, it has sent the last
        // event for that surface and the looper will take those in order.
        self.looper.defer(move |looper| {
            let handle = looper.handle();
            display().post(move |_| {
                handle.post(move |looper| {
                    if let Some(windows) = looper.state_mut::<Windows>() {
                        windows.closing.remove(&id);
                    }
                });
            });
        });
    }

    /// Closes the window.
    pub fn close_window(&mut self) {
        self.cancel_pending_key();
        self.core.closed = true;
    }

    /// Closes the window and returns a receiver that fires once the
    /// display server has seen it close (a round trip answered after the
    /// window's surface is destroyed). Use this when a program sends a
    /// request on another connection that the server must handle after
    /// the window is gone. The Palette waits on it before running a
    /// command for the window in front, because its layer keeps the
    /// keyboard while shown and a command sent during close could reach
    /// app_server first.
    ///
    /// The window closes when its handler returns, so wait on a worker
    /// thread, never on the window's own thread. The receiver receives
    /// `()` or disconnects if the window closed another way (for example,
    /// its thread exited); proceed in both cases and wait with a timeout.
    /// Menus and tips owned by the window close on their own afterwards.
    pub fn close_window_seen(&mut self) -> std::sync::mpsc::Receiver<()> {
        let (seen, gone) = std::sync::mpsc::channel();
        self.core.close_seen.push(seen);
        self.close_window();
        gone
    }

    /// Asks to close the window as its tab's close box does: its own
    /// view is asked first (`View::close_requested`).
    pub fn request_close(&mut self) {
        let id = self.core.id;
        self.looper.defer(move |looper| deliver(looper, id, WindowEvent::CloseRequested));
    }

    /// Where the element whose handler is running now is, in the window.
    pub fn listener_bounds(&self) -> Bounds<Pixels> {
        self.core.current.map(|id| self.core.window_bounds(id)).unwrap_or_default()
    }

    /// The left padding of the element handling the event, rounded by
    /// layout as in [`crate::Painter::left_padding`]. A menu can open on
    /// the same edge where its field was drawn.
    pub fn listener_left_padding(&self) -> Pixels {
        let Some(node) = self.core.current.and_then(|id| self.core.nodes.get(id)) else { return px(0.) };
        px(self.core.layout.left_padding(node.layout) / self.scale_factor())
    }

    /// Exactly what shows now of the element whose handler is running,
    /// in the coordinates it's drawn in (within its parents' clips and
    /// scrolled as they are): for what follows the pointer over it kept
    /// to what can be seen (a chart's readout in a scroll view). Unlike
    /// `Painter::visible_bounds`, not rounded out to bands.
    pub fn listener_shown(&self) -> Bounds<Pixels> {
        self.core.current.and_then(|id| Some(self.core.seen_at(id, false).intersect(&self.core.nodes.get(id)?.bounds))).unwrap_or_default()
    }

    /// The element whose handler is running now, to draw it again later
    /// ([`Self::repaint_node`]) when something it shows from outside the
    /// tree changes (a menu bar's open title, once its menu has gone).
    pub fn listener_node(&self) -> Option<NodeRef> {
        self.core.current.map(NodeRef)
    }

    /// The byte nearest `position` (in the window) of the text the
    /// element whose handler is running is, or the first text it holds:
    /// where a click lands in it. None with no such text laid out.
    pub fn text_index_at(&self, position: Point<Pixels>) -> Option<usize> {
        let mut stack: Vec<NodeId> = self.core.current.into_iter().collect();
        while let Some(id) = stack.pop() {
            let node = self.core.nodes.get(id)?;
            if let NodeKind::Text(text) = &node.kind {
                let laid = text.laid.as_ref()?;
                let origin = self.core.window_bounds(id).origin;
                return Some(crate::tree::text_index_at(laid, point(position.x - origin.x, position.y - origin.y)));
            }
            stack.extend(node.children.iter().rev().copied());
        }
        None
    }

    /// The byte of the character under `position` (in the window) of the
    /// text the element whose handler is running is, or the first text
    /// it holds, if it's over one: [`Self::text_index_at`], for what only
    /// a character itself takes (a link: not beside its line's end).
    pub fn text_hit_at(&self, position: Point<Pixels>) -> Option<usize> {
        let mut stack: Vec<NodeId> = self.core.current.into_iter().collect();
        while let Some(id) = stack.pop() {
            let node = self.core.nodes.get(id)?;
            if let NodeKind::Text(text) = &node.kind {
                let laid = text.laid.as_ref()?;
                let origin = self.core.window_bounds(id).origin;
                return crate::tree::text_hit_at(laid, point(position.x - origin.x, position.y - origin.y));
            }
            stack.extend(node.children.iter().rev().copied());
        }
        None
    }

    /// Where bytes `range` of the text the element whose handler is
    /// running is, or the first text it holds, are drawn (in the window):
    /// a rectangle for each line they are on, none with no such text laid
    /// out. What a link with the keyboard brings into view of its scroller.
    pub fn text_range_bounds(&self, range: std::ops::Range<usize>) -> Vec<Bounds<Pixels>> {
        let mut stack: Vec<NodeId> = self.core.current.into_iter().collect();
        while let Some(id) = stack.pop() {
            let Some(node) = self.core.nodes.get(id) else { return Vec::new() };
            if let NodeKind::Text(text) = &node.kind {
                let Some(laid) = text.laid.as_ref() else { return Vec::new() };
                return crate::tree::text_range_rects(laid, self.core.window_bounds(id), range);
            }
            stack.extend(node.children.iter().rev().copied());
        }
        Vec::new()
    }

    /// What the element whose handler is running keeps for itself, from
    /// one handler to the next and for its drawing
    /// (`Painter::node_state`).
    pub fn node_state<T: Default + 'static>(&mut self) -> &mut T {
        let slot = match self.core.current.and_then(|id| self.core.nodes.get_mut(id)) {
            Some(node) => &mut node.state,
            // (No element: something to write to, kept nowhere.)
            None => {
                self.core.kept.entry(std::any::TypeId::of::<Option<Box<dyn std::any::Any>>>()).or_insert_with(|| Box::new(None::<Box<dyn std::any::Any>>)).downcast_mut().expect("kept by its type")
            }
        };
        crate::painter::node_state(slot)
    }

    /// Does something as an element's handler would (its state and its
    /// bounds are what `node_state` and `listener_bounds` give), later:
    /// from a frame's step or a timer its handler set going. Nothing, if
    /// the element has gone.
    pub fn with_node(&mut self, node: NodeRef, f: impl FnOnce(&mut WindowCx)) {
        if !self.core.nodes.contains_key(node.0) {
            return;
        }
        let outer = self.core.current.replace(node.0);
        f(self);
        self.core.current = outer;
    }

    /// What the `index`th element held by the one whose handler is
    /// running keeps for itself, to change: it's drawn again. (A control
    /// made of parts drawn apart: a scroll bar's knob over its track.)
    pub fn child_state<T: Default + 'static>(&mut self, index: usize) -> Option<&mut T> {
        let child = self.core.current.and_then(|id| self.core.nodes.get(id)).and_then(|n| n.children.get(index).copied())?;
        self.core.mark_paint(child);
        Some(crate::painter::node_state(&mut self.core.nodes.get_mut(child)?.state))
    }

    /// Draws the element whose handler is running again (what it keeps
    /// for itself changed).
    pub fn repaint(&mut self) {
        if let Some(id) = self.core.current {
            self.core.mark_paint(id);
        }
    }

    /// The view that the element whose handler is running belongs to,
    /// if it's a `V` and isn't busy: for a handler built without the
    /// view to hand that has something to ask of it (a list's rows'
    /// names).
    pub fn owner_view<V: View>(&self) -> Option<&V> {
        let owner = self.core.current.and_then(|id| self.core.nodes.get(id)).map(|n| n.owner)?;
        self.read_view(owner)
    }

    /// Has the view that the element whose handler is running belongs
    /// to say what it shows again.
    pub fn invalidate_owner(&mut self) {
        if let Some(owner) = self.core.current.and_then(|id| self.core.nodes.get(id)).map(|n| n.owner) {
            self.core.invalidate_view(owner);
        }
    }

    /// Draws an element again, if it's still there (whether it was).
    pub fn repaint_node(&mut self, node: NodeRef) -> bool {
        let there = self.core.nodes.contains_key(node.0);
        if there {
            self.core.mark_paint(node.0);
        }
        there
    }

    /// Whether one of the window's views is in use now: its handler or
    /// its body running, taken out of the window while it runs, so
    /// reading it ([`crate::Child::read`]) finds it gone. Something
    /// said on behalf of the whole window from inside a view's handler
    /// (the menu bar's menus, for a shortcut the view looks up) is said
    /// only while none is.
    pub fn view_in_use(&self) -> bool {
        self.core.views_out > 0
    }

    /// What's being handed round stops here: nothing else gets it.
    pub fn stop_propagation(&mut self) {
        self.core.propagate = false;
    }

    /// What would have happened by default doesn't.
    pub fn prevent_default(&mut self) {
        self.core.default_prevented = true;
    }

    /// Does `f` once the window has drawn what changed (its views'
    /// bodies said and their drawings made, when the looper's queue is
    /// next dry; what's sent to the stage may wait for a frame): what
    /// must read the window as it is after a change, not as it was. A
    /// test asking a window to change and then what it drew, each on
    /// its looper, could have the second asked before the window drew
    /// (the looper draws when its queue is dry, and a question sent
    /// back at once keeps it from being so).
    pub fn after_flush(&mut self, f: impl FnOnce(&mut WindowCx) + 'static) {
        self.core.after_flush.push(Box::new(f));
    }

    /// Does `f` once the listeners of the elements this layout moved have
    /// all heard where they went (`on_bounds_changed`), before anything
    /// is drawn: for a listener that weighs its element's place against
    /// another's. They are told parent first, so a window's root hears its
    /// new size before its content says how tall it is, or says nothing
    /// when its bounds stayed. Asked from a bounds listener, `f` runs
    /// once that layout's listeners are done. Asked anywhere else, from
    /// such an `f` too, it waits until a layout next tells a listener,
    /// which may never come.
    pub fn after_bounds(&mut self, f: impl FnOnce(&mut WindowCx) + 'static) {
        self.core.after_bounds.push(Box::new(f));
    }

    /// Does `f` as the next frame starts: an animation's next step.
    /// (Each step asks for the next: nothing runs when nothing moves.)
    pub fn on_next_frame(&mut self, f: impl FnOnce(&mut WindowCx) + 'static) {
        self.core.next_frame.push(Box::new(f));
        self.core.needs_commit = true;
    }

    /// The looper the window is on.
    pub fn looper(&mut self) -> &mut Looper {
        self.looper
    }

    /// How long ago what's being worked on now was taken (for work that
    /// spreads itself over frames).
    pub fn working_for(&self) -> Duration {
        self.core.started.map(|s| s.elapsed()).unwrap_or_default()
    }
}

/// `b` less `left` and `right` points across (never narrower than
/// nothing): what an element shows at rest, for agents
/// (`InteractiveElement::agent_inset`).
fn inset_across(b: Bounds<Pixels>, (left, right): (f32, f32)) -> Bounds<Pixels> {
    if left == 0.0 && right == 0.0 {
        return b;
    }
    let width = (b.size.width - px(left + right)).max(px(0.0));
    Bounds { origin: point(b.origin.x + px(left), b.origin.y), size: size(width, b.size.height) }
}

#[test]
fn the_owner_can_close_before_a_tip_opens_even_if_its_looper_ends() {
    use std::sync::mpsc;
    const HANG_GUARD: Duration = Duration::from_secs(75);
    struct Owner;
    impl View for Owner {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> crate::Element {
            crate::div()
        }
    }
    crate::clock_tests::program();
    for gone in [false, true] {
        let mut looper = Looper::new("Shelf");
        let parent = display().next_window_id();
        open(&mut looper, parent, crate::WindowSpec::new("Shelf", 200., 100.).params(), "Shelf".into(), |_| Owner, None).unwrap();
        let (release, wait) = mpsc::channel();
        display().post(move |_| {
            wait.recv_timeout(HANG_GUARD).expect("the owner can take input while the display is busy");
        });
        let tip = with_window(&mut looper, parent, |cx| {
            let tip = cx.open_text_tip::<Owner>(Default::default(), crate::TipPlace::Below, (80., 36.), |_, tip| {
                assert!(tip.is_none(), "a tip opened after its owner closed");
                None
            });
            cx.close_window();
            tip.unwrap()
        })
        .unwrap();
        let mut owner = (!gone).then_some(looper);
        release.send(()).unwrap();
        // Drain creation, its reply (if the owner still has a looper),
        // and the disposal of any surface the display made.
        display().ask(|_| ()).unwrap();
        if let Some(looper) = &mut owner {
            looper.run_until_dry();
        }
        assert_eq!(display().ask(move |on| on.stage(tip).is_none()), Some(true));
    }
}
