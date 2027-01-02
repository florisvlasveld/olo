//! Desktop-level state: window identity, workspaces, outputs and the
//! settings Preferences edits (theme, night mode, scaling, ...).

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) mod pager;
pub(crate) mod settings_writer;

use olo_protocol::shortcuts::{COMMANDS_ON, CommandShortcut, KeysOn, cannot_lock, commands_on, name_as, name_commands, read_commands};
use olo_protocol::{Event, KeyboardSettings, ModePreview, NightLightMode, OutputConfig, OutputInfo, Settings, ThemePreference, WindowInfo};
use olo_theme::ThemeMode;
use smithay::{
    backend::renderer::Color32F,
    desktop::space::SpaceElement,
    desktop::{find_popup_root_surface, layer_map_for_output},
    output::{Output, Scale},
    reexports::{wayland_protocols::xdg::shell::server::xdg_toplevel, wayland_server::Resource},
    utils::{IsAlive, Logical, Point, Rectangle, Size},
    wayland::seat::WaylandFocus,
};
use tracing::{info, warn};

use crate::{
    focus::KeyboardFocusTarget,
    power::is_internal,
    shell::{WindowElement, fixup_positions},
    state::{AnvilState, Backend},
    theme,
};

/// A window that joined a group by itself on arriving (`sync_groups`):
/// its own frame and arrangement then, and the group's frame and
/// arrangement it took.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Joined {
    pub own: Rectangle<i32, Logical>,
    pub own_arrangement: crate::shell::tiling::Arrangement,
    pub group: Rectangle<i32, Logical>,
    pub worn: crate::shell::tiling::Arrangement,
}

/// `tick` at most this often (once a frame of the fastest display: a
/// change still goes out within a frame). Every turn of the loop was 500
/// times a second with a video call on, each rebuilding the window infos
/// and groups whether anything changed or not: 5% of a core (2026-11-01).
const TICK: std::time::Duration = std::time::Duration::from_millis(8);

impl Joined {
    /// Untouched since: still at the group's frame (`frame`, where it is
    /// now) and arranged as the group was (`arrangement`, its own now: not
    /// zoomed or tiled since, into a frame that happens to be the same).
    pub fn untouched(&self, frame: Option<Rectangle<i32, Logical>>, arrangement: crate::shell::tiling::Arrangement) -> bool {
        frame == Some(self.group) && arrangement == self.worn
    }
}

/// The registry name clients use for this publication of a display.
pub struct OutputGlobal(pub RefCell<Option<smithay::reexports::wayland_server::backend::GlobalId>>);

impl OutputGlobal {
    /// Stop advertising the output now. A bind can already be in the
    /// client's queue, so leave the old name inert for a few seconds.
    /// A reconnected panel gets a new name and an independent lifetime.
    pub(crate) fn withdraw<B: Backend + 'static>(
        output: &Output,
        display: &smithay::reexports::wayland_server::DisplayHandle,
        events: &smithay::reexports::calloop::LoopHandle<'static, AnvilState<B>>,
    ) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

        // A headless display or a panel behind the lid can reuse this Output.
        if let Some(attachment) = output.user_data().get::<Attachment>() {
            attachment.id.take();
        }
        let Some(id) = output.user_data().get::<Self>().and_then(|g| g.0.borrow_mut().take()) else { return };
        output.withdraw_bindings();
        display.disable_global::<AnvilState<B>>(id.clone());
        let old = id.clone();
        let timer = Timer::from_duration(std::time::Duration::from_secs(5));
        if let Err(error) = events.insert_source(timer, move |_, _, state| {
            state.display_handle.remove_global::<AnvilState<B>>(old.clone());
            TimeoutAction::Drop
        }) {
            warn!(%error, "could not schedule wl_output removal");
            display.remove_global::<AnvilState<B>>(id);
        }
    }
}

/// What a window stays centred on while it sizes itself.
#[derive(Clone, Copy)]
pub enum Centre {
    Parent,
    Display,
}

#[derive(Clone, Copy)]
pub struct Centred {
    pub on: Centre,
    /// The parent frame we centered this dialog over, if it had one.
    pub over: Option<Rectangle<i32, Logical>>,
    pub frame: Rectangle<i32, Logical>,
    /// Twice its middle across, as placed before the display's edge held
    /// it in: a window in use keeps this middle as its width changes
    /// (`layout::keep_centred`), so narrowing again takes it back there.
    pub middle2: i32,
}

impl Centred {
    /// Placed at `frame`, whose left edge was `x` before the display's
    /// edge held it in.
    pub fn placed(on: Centre, frame: Rectangle<i32, Logical>, x: i32) -> Self {
        Self { on, over: None, frame, middle2: 2 * x + frame.size.w }
    }

    /// The new frame if the client changed its size. Looking up a
    /// location walks the windows in stacking order.
    pub fn resized(self, size: Size<i32, Logical>, locate: impl FnOnce() -> Option<Point<i32, Logical>>) -> Option<Rectangle<i32, Logical>> {
        if size == self.frame.size {
            return None;
        }
        Some(Rectangle::new(locate()?, size))
    }
}

/// Which windows and keyboard focus go along on a workspace switch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceSwitch {
    FocusFront,
    RestoreWindow,
    EnterRescue,
}

/// The keyboard a new window can take back as it first draws.
#[derive(Clone, Copy)]
pub(crate) enum FocusWhenDrawn {
    /// Its dialog closed or was minimized before the window appeared.
    Vacant,
    /// A window coming back took its keyboard.
    From(u64),
}

/// Per-window bookkeeping that isn't decoration.
pub struct WindowMeta {
    pub id: u64,
    pub(crate) window_name: RefCell<Option<Box<crate::window_name::WindowName>>>,
    /// `None` until first parked; then the workspace it lives on (of its
    /// display's: while it shows, the one its display shows).
    pub workspace: Cell<Option<u32>>,
    /// The display it was on when it left the space (its connector): it
    /// belongs to that display's workspace, and comes back there.
    pub parked_on: RefCell<Option<String>>,
    pub minimized: Cell<bool>,
    /// The workspace and stack position Show Desktop should return it to.
    /// A pinned window can change workspace even while minimized.
    pub(crate) hidden_for_desktop: Cell<Option<crate::shell::tiling::DesktopSlot>>,
    /// Where it was when it left the space (minimize / workspace switch).
    pub saved_location: Cell<Point<i32, Logical>>,
    /// Set on the first commit, once placement memory has been consulted.
    pub placed: Cell<bool>,
    /// Its surface had no buffer at its last commit: before its first
    /// content, or unmapped since by a null buffer with its toplevel kept
    /// (xdg-shell). It has nothing to show till it draws again, so a group
    /// shows another of its windows (`groups::mark_behind`). Set as each
    /// commit of its own surface begins to be handled
    /// (`shell::shown_transition`), so whatever that commit does sees it.
    pub no_buffer: Cell<bool>,
    /// Its app took it off the screen (a null buffer, once it had drawn),
    /// and it hasn't drawn since: no round waits for it (`round_send`).
    /// One not drawn yet is waited for: it lands with the rest.
    pub taken_off: Cell<bool>,
    /// The displays changed before it had drawn anything: fitted to them
    /// as it shows (`refit`), not to a frame of its decoration alone.
    pub refit_on_map: Cell<bool>,
    /// It was the focused window before an in-place restart, put back at
    /// this time.
    pub restored_focus: Cell<Option<std::time::Instant>>,
    pub(crate) focus_when_drawn: Cell<Option<FocusWhenDrawn>>,
    /// A window placed behind as one of an act a newer one superseded:
    /// an alert naming no parent (`layout::place_in_display_middle`), or
    /// a window opened directly over its parent without the keyboard
    /// (`layout::place_over_parent_as`). It isn't brought over its app's
    /// windows (`keep_children_above`), over the window Focus shows
    /// (`keep_alerts_over_focus`) or over auto-tiling's tiles
    /// (`keep_alerts_above`) until it or its parent is given the
    /// keyboard.
    pub kept_back: Cell<bool>,
    /// It opened as an alert that names no parent. An app can take the
    /// word for that (xdg_dialog) back before it closes the window, as
    /// Olo's kit does, so it is read as the window opens.
    pub(crate) opened_as_alert: Cell<bool>,
    /// Held for its parent (`layout::hold_for_parent`): how many times
    /// the keyboard had gone to another window by then
    /// (`AnvilState::keyboard_moves`). Released, it takes the keyboard
    /// if it hasn't gone anywhere since (`layout::place_held`).
    pub held_at: Cell<Option<u64>>,
    /// The act (`raise_group::RaiseGroups::born_of`'s serial) it was
    /// made as a place of, if any: its new windows that group their tabs
    /// open on one step of the cascade (`xdg::place_with_act`).
    pub born_in: Cell<Option<u64>>,
    /// What had the keyboard as it opened, and the window active then
    /// (new windows take both): one back on its own
    /// (`layout::restore_placement`) gives them back.
    pub focus_before: std::cell::RefCell<(Option<crate::focus::KeyboardFocusTarget>, Option<crate::shell::WindowElement>)>,
    /// Its place in the stacking before an in-place restart (bottom
    /// first), put back at this time.
    pub restored_depth: Cell<Option<(u32, std::time::Instant)>>,
    /// The process and connection that made it (Wayland windows).
    pub owner: std::cell::RefCell<Option<(i32, smithay::reexports::wayland_server::backend::ClientId)>>,
    /// The remembered place it is coming back to, claimed on its first
    /// commit (so its first configure has the old size) and taken when it
    /// first shows.
    pub returning: std::cell::RefCell<Option<crate::layout::Placement>>,
    /// Output and workspace recorded when a new-window launch was made.
    pub launch_place: RefCell<Option<(String, u32)>>,
    /// When it asked to come forward with a handed-over token, if that
    /// was before it was placed: the display goes to it once it is.
    pub asked_for: Cell<Option<std::time::Instant>>,
    /// This window used a saved place, including one from a layout
    /// written before slots. It stays a returning window after a resize.
    pub(crate) used_saved_place: Cell<bool>,
    /// Keep the initial position until the app chooses another size.
    pub put_back: Cell<bool>,
    /// The saved place it was put back from (`Placement::slot`): its tile
    /// in a tree kept across the restart (0: none).
    pub slot: Cell<u64>,
    /// The id of the window it came back as (`Placement::id`; 0: none),
    /// by which others back on their own are stacked beside it.
    pub was: Cell<u64>,
    /// The window it names as its parent, by id, once that has gone (0:
    /// none): a client's windows go one by one, its alert after the
    /// window it was over, and the alert is remembered as over that
    /// window still (`Placement::parent`).
    pub parent_went: Cell<u64>,
    /// A move it asked for before it showed (a tab torn off a strip,
    /// moved from its first frame): started once it is in its place.
    pub pending_move: Cell<Option<smithay::utils::Serial>>,
    /// The last frame we chose, until the user moves or resizes it.
    pub centred: Cell<Option<Centred>>,
    /// A press has landed on it (on its tab or frame too, or on one of its
    /// pop-ups), or a key went to it: from then on a change of its own
    /// size keeps its top (`layout::keep_centred`). Never cleared.
    pub in_use: Cell<bool>,
    /// Being moved over another of its app's windows (`window_drop`):
    /// drawn see-through, so the place it would go into shows under it.
    pub ghost: Cell<bool>,
    /// The part of its display's tiles it was put back into, as saved
    /// (for making a tree again from where windows were, when no tree
    /// was kept).
    pub restored_part: Cell<Option<(f32, f32, f32, f32)>>,
    /// The displays there were when it left the space (by name): if they
    /// are just the same when it comes back, so is it; if its own moved,
    /// it moves along.
    pub left_among: std::cell::RefCell<Vec<(String, Rectangle<i32, Logical>)>>,
    /// Back in the space this turn, at this frame: if it joins its app's
    /// group now (`sync_groups`), that frame is its own to go back to.
    pub arrived: Cell<Option<Rectangle<i32, Logical>>>,
    /// It joined a group by itself on arriving: its own frame and
    /// arrangement then, and the group's it took. Back somewhere it isn't
    /// grouped, untouched (`Joined::untouched`), it has its own again.
    pub joined: Cell<Option<Joined>>,
    /// How it groups (`shell::groups`): with its app's others, on its own
    /// (taken out by hand) or in a group it was put in.
    pub grouping: RefCell<crate::shell::groups::Grouping>,
    /// The window it was last put in a group with by hand: with its frame
    /// off every display (straddling two, its middle on neither), it is
    /// on that one's display, not wherever its own size tips it.
    pub put_with: Cell<Option<u64>>,
    /// Where its tab goes among its group's (lowest first).
    pub tab_order: Cell<u64>,
    /// It would be a tile on a display in Focus mode (`shell::modes`):
    /// that display's number this turn.
    pub focus_on: Cell<Option<u32>>,
    /// The display in Focus mode it's on this turn, tile or not (a panel
    /// goes with its app's tiles there, and only there).
    pub focus_display: Cell<Option<u32>>,
    /// Behind the window Focus shows: not drawn, not under the pointer.
    pub covered: Cell<bool>,
    /// Filling a display (`FullscreenSurface`): drawn by that display
    /// alone, not also where it was on the others (its buffer the
    /// display's size, it would spill onto them).
    pub fullscreen: Cell<bool>,
    /// Where it was (its place in the space) and how big (the client's
    /// own size, decorations left out) before it went full screen: given
    /// back as it leaves (a client left to choose took
    /// nearly the whole display, the Viewer 1264 × 784 from 700 × 700).
    pub before_fullscreen: Cell<Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>>>,
    /// Zoomed by Focus, and unzoomed when it leaves it.
    pub focus_zoomed: Cell<bool>,
    /// Glowing as a new window (Preferences ▸ Appearance): since when,
    /// for how long (`shell::glow`).
    pub glow: Cell<Option<(std::time::Instant, std::time::Duration)>>,
    /// Something unread in it, as its app says (`Request::SetWindowUnread`):
    /// the red dot on its tab, and since when it's been fading.
    pub unread: Cell<Option<Unread>>,
    /// The person marked it private (its tab menu's Private,
    /// `Request::MarkWindowPrivate`), until they take the mark away or it
    /// closes; kept over a restart with its place (`Placement`).
    pub marked_private: Cell<bool>,
    /// Its glow's pieces, as drawn for its size and look.
    pub glow_pieces: RefCell<crate::shell::glow::Glow>,
    /// Moved, sized or sent elsewhere on purpose (by hand, a shortcut, an
    /// agent) since it was put back after a restart: not put back again
    /// (`layout::check_restored`).
    pub moved_on_purpose: Cell<bool>,
    /// A resize of it is in hand (`grabs.rs`), by the pointer or a finger.
    /// A window has one resize state (`SurfaceData::resize_state`), and
    /// the tiled neighbours following a resize are one drag's
    /// (`tile_drag`), so no other resize begins, of it or of any window,
    /// till this one's grab ends, however it ends (`may_resize`).
    pub resize_in_hand: Cell<bool>,
    /// A move of it is in hand (`grabs.rs`), by the pointer or a finger,
    /// begun or not. Set and cleared as `resize_in_hand` is, it says so
    /// where neither grab can be asked (inside one of them): a resize
    /// links no window being moved to follow it (`tile_drag_begin`).
    pub move_in_hand: Cell<bool>,
    /// How many times it was put away (`park`), or taken from the screen
    /// by its app (a null buffer, once drawn). A move or resize in hand
    /// that finds one more than when it began is over, even with the
    /// window back by then (`grabs.rs`, `put_away`).
    pub parkings: Cell<u64>,
    /// How many times it was moved, sized or sent elsewhere on purpose,
    /// ever: a display's turn back gives it its frame from before the
    /// turn only if this hasn't changed since (sensors.rs).
    pub moves_by_hand: Cell<u32>,
    /// The display it was on was unplugged, and it was moved to the main
    /// display (`display_leaving`): that monitor's key and the workspace
    /// it was on there, for when it's plugged in again
    /// (`windows_back_home`).
    pub away: RefCell<Option<(String, u32)>>,
    /// When Olo last asked it to close (its close box, ⌘W, the window
    /// menu, an agent): going then, it is gone, not kept for its app
    /// starting again (`remember_placement`, [`WindowMeta::closed_by_hand`]).
    pub close_asked: Cell<Option<std::time::Instant>>,
    /// Picture in picture (`shell::pip`): over every window, in no group,
    /// tile or remembered place. Decided on its first commit.
    pub pip: Cell<bool>,
    /// Always on Top (its menu's, `Request::SetOnTop`): above the windows
    /// that aren't, under picture in picture.
    pub on_top: Cell<bool>,
    /// On every workspace of its display (`all-workspaces`): not parked as
    /// its display switches, its workspace the one showing; it floats.
    pub all_workspaces: Cell<bool>,
    /// In the scratchpad (`to-scratchpad`): floating, hidden until
    /// `scratchpad` shows it over the active workspace.
    pub scratch: Cell<bool>,
    /// Kept to one display: drawn and found under the pointer there alone
    /// (`WindowElement::kept_to`), and on it whatever part of it is past
    /// its edges (a column of the Scrolling layout scrolled out of view,
    /// which would otherwise show on the display beside it).
    pub confined: RefCell<Option<Confined>>,
}

/// The display a window is kept to (`WindowMeta::confined`).
#[derive(Debug, Clone)]
pub struct Confined {
    /// Its connector, and its frame.
    pub output: String,
    pub screen: Rectangle<i32, Logical>,
    /// The part of it the window's column scrolls in: all of it, or what
    /// the locked slots leave.
    pub strip: Rectangle<i32, Logical>,
}

/// How long after Olo asked a window to close its going is the person's
/// doing: the time to answer a program that asks first ("Close it
/// anyway?"). Asked and still there after that, it said no (the person
/// cancelled): going later (its program upgraded in place, or ended) it
/// is kept for its program starting again, as any window. (The mark was
/// for good: a window once asked to close and kept was never put back
/// where it was after an upgrade.)
pub const CLOSED_BY_HAND_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) enum UnreadTarget<'a> {
    Program { pid: i32, surface: Option<u32> },
    App(&'a str),
}

/// A window's red dot (`WindowMeta::unread`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Unread {
    /// Fading out since (read: the app said so, or the window was
    /// activated).
    pub fading: Option<std::time::Instant>,
    /// It fades once the window is activated.
    pub clear_on_focus: bool,
}

/// How long a red dot takes to fade out once read, in milliseconds
/// (Ben, 2026-11-17: "a nice fade out animation over about 5s"): the
/// person's own time for it, or none, where they have it go at once
/// (`Settings::unread_dot_fade`, Notifications Preferences), kept as
/// the settings are taken.
static UNREAD_FADE_MS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(olo_protocol::UNREAD_DOT_FADE_SECONDS * 1000);

/// A red dot fades over `fade` from now on (nothing: it goes at once).
pub fn set_unread_fade(fade: std::time::Duration) {
    UNREAD_FADE_MS.store(fade.as_millis().min(u128::from(u32::MAX)) as u32, std::sync::atomic::Ordering::Relaxed);
}

/// How long a red dot takes to fade out once read.
pub fn unread_fade() -> std::time::Duration {
    std::time::Duration::from_millis(u64::from(UNREAD_FADE_MS.load(std::sync::atomic::Ordering::Relaxed)))
}

impl WindowMeta {
    /// Moved, sized or sent elsewhere on purpose (by hand, a shortcut, an
    /// agent).
    pub fn moved_by_hand(&self) {
        self.moved_on_purpose.set(true);
        self.counted_move();
    }

    /// A move or resize finished (a drag let go where it was taken,
    /// not cancelled): counted, so a display's turn back leaves the
    /// window where it was put (sensors.rs).
    pub fn counted_move(&self) {
        self.moves_by_hand.set(self.moves_by_hand.get().wrapping_add(1));
    }

    /// How strong its red dot is now: 1 while unread, easing to 0 over
    /// [`unread_fade`] once read (and let go then; at once where that is
    /// nothing); 0 with none.
    pub fn unread_strength(&self) -> f32 {
        self.unread_strength_over(unread_fade())
    }

    /// (Over `fade`.)
    pub fn unread_strength_over(&self, fade: std::time::Duration) -> f32 {
        let Some(u) = self.unread.get() else { return 0.0 };
        let Some(since) = u.fading else { return 1.0 };
        let t = if fade.is_zero() { 1.0 } else { since.elapsed().as_secs_f32() / fade.as_secs_f32() };
        if t >= 1.0 {
            self.unread.set(None);
            return 0.0;
        }
        // (Eased out: quick to start going, slow to vanish.)
        let left = 1.0 - t;
        left * left * (3.0 - 2.0 * left)
    }

    /// Its red dot fading from now, if it has one not fading already.
    pub fn unread_fade(&self) {
        if let Some(u) = self.unread.get().filter(|u| u.fading.is_none()) {
            self.unread.set(Some(Unread { fading: Some(std::time::Instant::now()), ..u }));
        }
    }

    /// Olo asked it to close a moment ago ([`CLOSED_BY_HAND_WITHIN`]).
    pub fn closed_by_hand(&self) -> bool {
        self.close_asked.get().is_some_and(|at| at.elapsed() < CLOSED_BY_HAND_WITHIN)
    }

    /// How strong its glow is now (0: none; one that has faded is let go).
    pub fn glow_strength(&self) -> f32 {
        let Some((since, total)) = self.glow.get() else { return 0.0 };
        let s = crate::shell::glow::strength(since.elapsed(), total);
        if s <= 0.0 {
            self.glow.set(None);
            *self.glow_pieces.borrow_mut() = Default::default();
        }
        s
    }
}

impl WindowElement {
    pub fn meta(&self) -> &WindowMeta {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.user_data().insert_if_missing(|| WindowMeta {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            window_name: RefCell::default(),
            workspace: Cell::new(None),
            parked_on: RefCell::new(None),
            minimized: Cell::new(false),
            hidden_for_desktop: Cell::new(None),
            saved_location: Cell::new(Point::default()),
            placed: Cell::new(false),
            no_buffer: Cell::new(false),
            taken_off: Cell::new(false),
            refit_on_map: Cell::new(false),
            restored_focus: Cell::new(None),
            focus_when_drawn: Cell::new(None),
            kept_back: Cell::new(false),
            opened_as_alert: Cell::new(false),
            held_at: Cell::new(None),
            born_in: Cell::new(None),
            focus_before: Default::default(),
            restored_depth: Cell::new(None),
            owner: std::cell::RefCell::new(None),
            returning: std::cell::RefCell::new(None),
            launch_place: RefCell::new(None),
            asked_for: Cell::new(None),
            used_saved_place: Cell::new(false),
            put_back: Cell::new(false),
            slot: Cell::new(0),
            was: Cell::new(0),
            parent_went: Cell::new(0),
            pending_move: Cell::new(None),
            centred: Cell::new(None),
            in_use: Cell::new(false),
            ghost: Cell::new(false),
            restored_part: Cell::new(None),
            left_among: Default::default(),
            arrived: Cell::new(None),
            joined: Cell::new(None),
            grouping: Default::default(),
            put_with: Cell::new(None),
            tab_order: Cell::new(crate::shell::groups::next_tab_order()),
            focus_on: Cell::new(None),
            focus_display: Cell::new(None),
            covered: Cell::new(false),
            fullscreen: Cell::new(false),
            before_fullscreen: Cell::new(None),
            focus_zoomed: Cell::new(false),
            glow: Cell::new(None),
            unread: Cell::new(None),
            marked_private: Cell::new(false),
            glow_pieces: Default::default(),
            moved_on_purpose: Cell::new(false),
            resize_in_hand: Cell::new(false),
            move_in_hand: Cell::new(false),
            parkings: Cell::new(0),
            moves_by_hand: Cell::new(0),
            away: RefCell::new(None),
            close_asked: Cell::new(None),
            pip: Cell::new(false),
            all_workspaces: Cell::new(false),
            scratch: Cell::new(false),
            confined: RefCell::new(None),
            on_top: Cell::new(false),
        });
        self.user_data().get::<WindowMeta>().unwrap()
    }

    /// Where it is drawn and found under the pointer, if it is kept to a
    /// display (`WindowMeta::confined`): the strip its column scrolls in,
    /// or while it is zoomed or full screen (asked to be, or still drawn
    /// so) the whole display, over the locked slots too.
    pub fn kept_to(&self) -> Option<Rectangle<i32, Logical>> {
        use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
        let kept = self.meta().confined.borrow();
        let kept = kept.as_ref()?;
        let smithay::desktop::WindowSurface::Wayland(t) = self.0.underlying_surface();
        let zoomed = || t.with_pending_state(|s| s.states.contains(State::Maximized)) || t.with_committed_state(|s| s.is_some_and(|s| s.states.contains(State::Maximized)));
        Some(if self.meta().fullscreen.get() || zoomed() { kept.screen } else { kept.strip })
    }

    pub fn id(&self) -> u64 {
        self.meta().id
    }
}

/// Twitcher's state while ⌘ is held: the candidates as they stood when
/// switching began, a row per workspace (front first), and which one is
/// chosen.
#[derive(Debug)]
pub struct Twitch {
    pub apps: bool,
    /// Every workspace's (⌘Tab, ⌘\`), not just this one's (⌥Tab).
    all: bool,
    /// (workspace, window ids), in workspace order, those on each display
    /// together when grouped by display.
    pub rows: Vec<(u32, Vec<u64>)>,
    /// The displays it groups windows by, if any (`twitch_displays`), and
    /// each window's place among them.
    displays: Vec<crate::twitcher::Display>,
    on: HashMap<u64, usize>,
    /// Tab's order: every cell (row, index), the most recently used
    /// first, so ⌘Tab goes back and forth between the last two apps
    /// wherever they are, and ⌥Tab between the last two here.
    order: Vec<(usize, usize)>,
    pub row: usize,
    pub index: usize,
    /// Where switching began, for Esc: each display's workspace showing.
    home: Vec<(Output, u32)>,
    focus: Option<WindowElement>,
    /// The stacking when Twitcher first showed each display's workspace
    /// (back first): each window passed over goes back into it, so only
    /// the one chosen ends up raised.
    stacks: Vec<((String, u32), Vec<WindowElement>)>,
    /// The minimized window being previewed and where Show Desktop
    /// should restore it if the preview is canceled.
    unhidden: Option<(WindowElement, Option<crate::shell::tiling::DesktopSlot>)>,
}

/// Twitcher's candidates: its rows, the displays it groups them by and
/// each window's display (`Twitch`'s fields of the same names).
type TwitchRows = (Vec<(u32, Vec<u64>)>, Vec<crate::twitcher::Display>, HashMap<u64, usize>);

/// Windows not currently in the space: minimized, or on another workspace.
/// Kept in stacking order (bottom first).
#[derive(Debug, Default)]
pub struct Parked(pub RefCell<Vec<WindowElement>>);

pub fn config_path() -> PathBuf {
    // An agent's screen keeps settings of its own (see apps/screen).
    if let Some(path) = std::env::var_os("OLO_APP_SERVER_SETTINGS") {
        return PathBuf::from(path);
    }
    olo_xdg::config_dir().join("app_server.json")
}

/// Settings can be links. Check the file they lead to before opening it
/// for reading so a pipe cannot hold up the desktop at startup.
fn read_config(path: &std::path::Path) -> std::io::Result<String> {
    std::io::read_to_string(olo_xdg::file::open_regular(path)?)
}

/// Where the person's command shortcuts are kept, read and written by
/// app_server alone: `commands.json` beside the default `app_server.json`,
/// or, for a settings file named by `OLO_APP_SERVER_SETTINGS` (each named
/// Agent Screen has its own, `NAME-settings.json`), a sibling of that
/// file's own name (`NAME-settings.commands.json`), so no two servers
/// share one.
pub fn commands_path() -> PathBuf {
    let settings = config_path();
    if std::env::var_os("OLO_APP_SERVER_SETTINGS").is_none() {
        return settings.with_file_name("commands.json");
    }
    let mut name = settings.file_stem().unwrap_or_default().to_owned();
    name.push(".commands.json");
    settings.with_file_name(name)
}

/// The login screen's session (`olo-session --greeter`, which says so in
/// `OLO_GREETER`): no command shortcuts are read or started in it.
pub fn greeter_session() -> bool {
    static GREETER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GREETER.get_or_init(|| std::env::var_os("OLO_GREETER").is_some())
}

/// The person's command shortcuts. `keyboard` is that part of the settings,
/// and `raw` the same part as it is written in their file. Only when `commands.json`
/// doesn't exist yet are those an earlier build kept in the settings
/// (`keyboard.commands`) taken from there and saved apart. A file that
/// exists but can't be read or parsed gives none and stays as it is. The
/// settings' copy is never read again once the file can be, even empty.
///
/// Those from before shortcuts went by the keyboard's layout stay on the
/// keys they were on. They are named by the `letters` of the layout they
/// were recorded on, once xkb can load it (None: it can't). That is the
/// layout in `raw` until the settings say another: `keyboard` has the
/// defaults where the rest of them couldn't be read. For those in
/// `commands.json` the settings are read again ([`recorded_by_the_settings`]).
/// What can't be done yet is left for the next start ([`EARLIER_COMMANDS`]).
pub fn load_commands(keyboard: &KeyboardSettings, raw: &str, letters: impl Fn(&KeyboardSettings) -> Option<olo_protocol::letters::Letters>) -> Vec<CommandShortcut> {
    if greeter_session() {
        return Vec::new();
    }
    let on = serde_json::from_str(raw).ok().and_then(|raw| commands_on(&raw)).unwrap_or_else(|| (keyboard.layout.clone(), keyboard.variant.clone()));
    let mut file = COMMANDS_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let has = InSettings::of(raw);
    let found = find_commands(EarlierCommands { on, in_settings: has.commands.clone(), unread: None }, letters, &mut file, ReadCommands::AtStart);
    *EARLIER_COMMANDS.lock().unwrap() = found.earlier;
    hold_settings_file().has = has;
    found.commands
}

/// `commands.json` as app_server last read it or wrote it: where it is
/// something else by now, or gone, another program did that. None: there was
/// none yet. A list that nobody got, as the settings couldn't be read for it,
/// isn't in here. Held by the thread that reads it or writes it.
static COMMANDS_FILE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Which list of commands app_server has, by a number: another one with each
/// list a client saves, and with each it takes from another program's file.
/// Changed only by the thread that has [`COMMANDS_FILE`].
static COMMANDS_LIST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What `commands.json` says. None: there is no such file.
fn commands_text() -> Result<Option<String>, String> {
    text_in(&commands_path()).map_err(|e| e.to_string())
}

/// What the file at `path` says. None: there is no such file. (A folder in its
/// place says nothing either. A link does, on a disk that isn't there.)
fn text_in(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::io::ErrorKind::{InvalidInput, NotFound};
    match read_config(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if (e.kind() == NotFound || e.kind() == InvalidInput && path.is_dir()) && !path.is_symlink() => Ok(None),
        Err(e) => Err(e),
    }
}

fn commands_in(text: &str) -> Result<Vec<CommandShortcut>, String> {
    serde_json::from_str(text).map_err(|e| format!("malformed at line {}, column {}", e.line(), e.column())).and_then(read_commands)
}

/// What `commands.json` has, or where there is none the settings, and what
/// is left to do of an earlier version's.
struct FoundCommands {
    commands: Vec<CommandShortcut>,
    earlier: Option<EarlierCommands>,
}

enum ReadCommands {
    AtStart,
    BeforeEdit,
    /// A complete list should be on disk. Take it as it is.
    Restored,
}

pub(crate) enum CommandUpdate {
    Edit { commands: Vec<CommandShortcut>, was: Option<Vec<CommandShortcut>>, recorded: Vec<String> },
    Restore,
}

/// [`load_commands`], with what the settings file has of an `earlier`
/// version. Reads files, and may write one and compile a layout. `file` is
/// what [`COMMANDS_FILE`] holds. A restore never writes the file.
///
/// Commands in `commands.json` that don't say their layout are on the one that
/// the settings file has with them ([`recorded_by_the_settings`]), or on the
/// one in `earlier` if that says none. It is asked for each list that is read
/// there, and again before the list is written with it. Where it can't be read
/// the list isn't either, and stays as it is. `file` is then what it was before,
/// also if the list could be read once: a save must look at it again.
fn find_commands(mut earlier: EarlierCommands, letters: impl Fn(&KeyboardSettings) -> Option<olo_protocol::letters::Letters>, file: &mut Option<String>, read_for: ReadCommands) -> FoundCommands {
    let path = commands_path();
    let (on, had) = (earlier.on.clone(), file.clone());
    loop {
        let text = commands_text();
        let no_file = matches!(text, Ok(None));
        let read = || {
            if no_file && matches!(read_for, ReadCommands::Restored) {
                return Err((path.clone(), "the restored command list is missing".to_owned()));
            }
            let saved = match &text {
                Ok(Some(text)) => commands_in(text).map_err(|why| (path.clone(), why))?,
                Ok(None) => earlier.in_settings.as_deref().map_or(Ok(Vec::new()), commands_in).map_err(|why| (config_path(), why))?,
                Err(why) => return Err((path.clone(), why.clone())),
            };
            let undated = !no_file && need_layout(&saved);
            let said = if undated { recorded_by_the_settings().map_err(|e| (config_path(), format!("could not read the recorded layout: {e}")))? } else { None };
            Ok((saved, undated, said))
        };
        let (saved, undated, said) = match read() {
            Ok(read) => read,
            Err((path, why)) => {
                warn!(path = %path.display(), "could not read command shortcuts: {why}");
                *file = had;
                return FoundCommands { commands: Vec::new(), earlier: Some(EarlierCommands { on, unread: Some(path), ..earlier }) };
            }
        };
        (earlier.unread, *file) = (None, text.unwrap_or_default());
        // (The file may be gone when it is read again. The settings' copy
        // doesn't come back for that.)
        if !no_file {
            earlier.in_settings = None;
        }
        earlier.on = said.clone().unwrap_or_else(|| on.clone());
        let from = file.clone().or_else(|| earlier.in_settings.clone());
        let mut commands = saved.clone();
        for command in &mut commands {
            command.recorded_on(&earlier.on);
        }
        name_commands(&mut commands, |layout, variant| letters(&KeyboardSettings { layout: layout.into(), variant: variant.into(), ..Default::default() }));
        if matches!(read_for, ReadCommands::Restored) || commands == saved && (commands.is_empty() || !no_file) {
            return FoundCommands { commands, earlier: None };
        }
        let same = || !undated || recorded_by_the_settings().is_ok_and(|now| now == said);
        match save_commands(&commands, None, from.as_deref(), file, matches!(read_for, ReadCommands::BeforeEdit), same) {
            Ok(()) => return FoundCommands { commands, earlier: None },
            // (There are others by now: those are read.)
            Err(NotSaved::Changed) => {}
            Err(NotSaved::Failed(e)) => {
                warn!(path = %path.display(), "could not save the command shortcuts of an earlier version: {e}");
                return FoundCommands { commands, earlier: Some(earlier) };
            }
        }
    }
}

/// Where an earlier version kept the command shortcuts in the settings'
/// `keyboard`. Both this and [`COMMANDS_ON`] are in the settings file for as
/// long as [`EARLIER_COMMANDS`] is, and until a thread has taken them out of
/// it ([`tidy_settings`]).
const COMMANDS_IN_SETTINGS: &str = "commands";

/// Command shortcuts of an earlier version that couldn't be read, or written
/// to `commands.json` with the layout they were recorded on. Set as they are
/// loaded, and by the thread that has [`COMMANDS_FILE`] as soon as it knows
/// more. The settings writer copies this before it writes a file.
static EARLIER_COMMANDS: std::sync::Mutex<Option<EarlierCommands>> = std::sync::Mutex::new(None);

/// The settings writer and the upgrade thread share this lock. The loop
/// only takes it at startup, before the writer starts.
static SETTINGS_FILE: std::sync::Mutex<SettingsFile> = std::sync::Mutex::new(SettingsFile { has: InSettings { commands: None, on: None, said: None }, older: false, saved: 0 });

struct SettingsFile {
    /// What app_server read in it as it started, or wrote there itself, and
    /// hasn't taken out since. Only that may be taken out. What a thread finds
    /// there and leaves was put there by another program, and nobody has read
    /// it.
    has: InSettings,
    /// It is from before shortcuts went by the letter
    /// ([`KeyboardSettings::from_before_letters`]).
    older: bool,
    /// How many times the settings writer has saved it.
    saved: u64,
}

fn hold_settings_file() -> std::sync::MutexGuard<'static, SettingsFile> {
    SETTINGS_FILE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The fields of an object in a file, each as it is written there.
type Fields = std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>;

fn fields(text: &str) -> serde_json::Result<Fields> {
    serde_json::from_str(text)
}

/// The settings in `text` with another `keyboard`.
fn with_keyboard(mut settings: Fields, keyboard: &Fields) -> serde_json::Result<String> {
    settings.insert("keyboard".into(), serde_json::value::RawValue::from_string(serde_json::to_string_pretty(keyboard)?)?);
    serde_json::to_string_pretty(&settings)
}

/// An earlier version's commands in the settings file.
#[derive(Clone, Default, PartialEq)]
struct InSettings {
    /// As they are written there. (A number in what a newer Olo has beside
    /// one may be longer than this one can hold.)
    commands: Option<String>,
    /// The layout they were recorded on, and its variant, where one of them
    /// doesn't say its own ([`commands_on`]).
    on: Option<(String, String)>,
    /// What [`COMMANDS_ON`] says.
    said: Option<(String, String)>,
}

impl InSettings {
    /// Of the settings' `keyboard`, as it is written there.
    fn of(keyboard: &str) -> InSettings {
        let fields = fields(keyboard).unwrap_or_default();
        let commands = fields.get(COMMANDS_IN_SETTINGS).map(|rows| rows.get().to_owned());
        let say = commands.as_ref().is_none_or(|rows| commands_in(rows).is_ok_and(|rows| rows.iter().all(|c| c.recorded_on.is_some())));
        let on = if say { None } else { serde_json::from_str(keyboard).ok().and_then(|keyboard| commands_on(&keyboard)) };
        InSettings { commands, on, said: fields.get(COMMANDS_ON).and_then(|on| serde_json::from_str(on.get()).ok()) }
    }
}

/// The settings file as it is there: which one (they may be a link), its
/// permissions and what it says.
#[derive(PartialEq)]
struct SettingsThere {
    path: PathBuf,
    mode: u32,
    text: String,
}

impl SettingsThere {
    /// None: nothing has their name.
    fn read() -> std::io::Result<Option<SettingsThere>> {
        use std::{io::Read, os::unix::fs::PermissionsExt};
        let name = config_path();
        let path = match name.canonicalize() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !name.is_symlink() => return Ok(None),
            path => path?,
        };
        let (mut file, mut text) = (olo_xdg::file::open_regular(&path)?, String::new());
        file.read_to_string(&mut text)?;
        #[cfg(all(test, feature = "udev"))]
        crate::test_panels::settings_read();
        Ok(Some(SettingsThere { mode: file.metadata()?.permissions().mode(), path, text }))
    }
}

/// Whether a thread is at [`tidy_settings`], and whether it is asked to look
/// once more. (Never held while a file is read or written.)
static TIDYING: std::sync::Mutex<Tidying> = std::sync::Mutex::new(Tidying { asked: false, under_way: false });

struct Tidying {
    asked: bool,
    under_way: bool,
}

fn hold_tidying() -> std::sync::MutexGuard<'static, Tidying> {
    TIDYING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether nobody is at it or asked to be.
#[cfg(test)]
pub(crate) fn settings_are_tidy() -> bool {
    let tidying = hold_tidying();
    !tidying.asked && !tidying.under_way && settings_writer::SAVING.load(Ordering::Acquire) == 0
}

/// [`tidy_settings`] by a thread, as Olo starts. `older`: the settings are
/// from before shortcuts went by the letter.
pub(crate) fn tidy_settings_soon(older: bool) {
    let mut file = hold_settings_file();
    file.older = older;
    if !older && file.has == InSettings::default() {
        return;
    }
    drop(file);
    hold_tidying().asked = true;
    if let Err(e) = std::thread::Builder::new().name("tidy-settings".into()).spawn(tidy_settings) {
        warn!("could not bring the settings of an earlier version up to date: {e}");
    }
}

/// Bring what an earlier version left in the settings file up to date there.
/// Its command shortcuts go once they are in `commands.json`, or were never
/// the ones to go by because there is such a file: they were back at the next
/// start if that file was gone. Its other shortcuts get the names they have
/// here.
///
/// This reads and writes files, so the loop never does it, and no client waits
/// for it. One thread at a time does it, for whoever asked meanwhile too.
/// The next save of the commands tries again if this fails. An ordinary
/// settings save may already have brought the file up to date by then.
fn tidy_settings() {
    if std::mem::replace(&mut hold_tidying().under_way, true) {
        return;
    }
    loop {
        let mut tidying = hold_tidying();
        if !std::mem::take(&mut tidying.asked) {
            tidying.under_way = false;
            return;
        }
        drop(tidying);
        loop {
            match tidy_once() {
                Ok(()) => break,
                // Another program or the settings writer replaced the file.
                Err(NotSaved::Changed) => {}
                Err(NotSaved::Failed(e)) => {
                    warn!(path = %config_path().display(), "could not bring the settings of an earlier version up to date: {e}");
                    break;
                }
            }
        }
    }
}

fn tidy_once() -> Result<(), NotSaved> {
    let file = hold_settings_file();
    let (had, older, saved) = (file.has.clone(), file.older, file.saved);
    drop(file);
    if !older && had == InSettings::default() {
        return Ok(());
    }
    let Some(there) = SettingsThere::read()? else { return Ok(()) };
    let undated = commands_need_layout();
    let Some((text, has)) = tidied(&there.text, &had, older, undated)? else { return Ok(()) };
    let same = || if SettingsThere::read()?.as_ref() == Some(&there) && commands_need_layout() == undated { Ok(()) } else { Err(NotSaved::Changed) };
    // An ordinary save may have finished while this thread waited for disk.
    let hold = || {
        let file = hold_settings_file();
        if file.saved == saved { Ok(file) } else { Err(NotSaved::Changed) }
    };
    let (_folder, mut file) = replace_config_file(&there.path, there.mode, text.as_bytes(), true, same, hold)?;
    (file.has, file.older) = (has, false);
    Ok(())
}

/// Whether one of `commands` doesn't say which layout its keys were recorded
/// on.
fn need_layout(commands: &[CommandShortcut]) -> bool {
    commands.iter().any(|c| c.recorded_on.is_none())
}

/// Whether a command in `commands.json` doesn't say its layout, or may not, as
/// the file can't be read. The settings say it then ([`COMMANDS_ON`]), and
/// there is one after a start only if another program put it there.
fn commands_need_layout() -> bool {
    commands_text().and_then(|text| text.map_or(Ok(Vec::new()), |text| commands_in(&text))).map_or(true, |commands| need_layout(&commands))
}

/// The layout that such commands were recorded on, by the settings file as it
/// is now ([`commands_on`]). What that says of an earlier version's commands
/// ([`EARLIER_COMMANDS`]) that were read isn't meant for others. None: it says
/// none.
fn recorded_by_the_settings() -> std::io::Result<Option<(String, String)>> {
    let Some(there) = SettingsThere::read()? else { return Ok(None) };
    let Some(keyboard) = fields(&there.text)?.remove("keyboard") else { return Ok(None) };
    let mut keyboard: serde_json::Value = serde_json::from_str(keyboard.get())?;
    let read = EARLIER_COMMANDS.lock().unwrap().clone().filter(|earlier| earlier.unread.is_none());
    if read.is_some_and(|earlier| commands_on(&keyboard) == Some(earlier.on))
        && let Some(keyboard) = keyboard.as_object_mut()
    {
        keyboard.remove(COMMANDS_ON);
    }
    Ok(commands_on(&keyboard))
}

/// The settings in `text` as [`tidy_settings`] leaves them, and what may be
/// taken out of them later ([`SettingsFile::has`]). None: they stay as they are.
/// Whatever it doesn't change is as it is written there: a backup may have
/// been restored since app_server read them. So are commands that aren't those
/// they `had`, or were recorded on another layout, and a layout that they
/// hadn't, or that commands in their own file are `undated` without.
fn tidied(text: &str, had: &InSettings, older: bool, undated: bool) -> std::io::Result<Option<(String, InSettings)>> {
    use serde_json::value::to_raw_value;
    // Even if the old shortcuts are readable, leave a damaged file intact.
    let mut now = serde_json::from_str::<Settings>(text)?;
    let mut settings = fields(text)?;
    let mut keyboard = settings.get("keyboard").map_or(Ok(Fields::new()), |keyboard| fields(keyboard.get()))?;
    let there = settings.get("keyboard").map(|keyboard| InSettings::of(keyboard.get())).unwrap_or_default();
    let needed = EARLIER_COMMANDS.lock().unwrap().clone();
    let gone = there.commands.is_some() && (&there.commands, &there.on) == (&had.commands, &had.on) && needed.as_ref().is_none_or(|e| e.in_settings.is_none());
    if gone {
        keyboard.remove(COMMANDS_IN_SETTINGS);
    }
    // (Those in `commands.json` may need it still, or another. One that is new
    // there goes only with the commands it is said of.)
    let on = needed.map(|e| e.on);
    let known = there.said == had.said || gone && there.said == there.on;
    let named = there.said.is_some() && known && there.said != on && (on.is_some() || !undated) && (gone || there.commands.is_none());
    if named {
        keyboard.remove(COMMANDS_ON);
        if let Some(on) = &on {
            keyboard.insert(COMMANDS_ON.into(), to_raw_value(on)?);
        }
    }
    let mut renamed = false;
    if older {
        let before = serde_json::to_value(&now.keyboard)?;
        normalize_loaded_settings(&mut now);
        renamed = now.keyboard.from_before_letters(crate::computer_layout::letters);
        if renamed {
            // (From before keyboard profiles, and in the profile by now:
            // `Settings::migrate`.)
            settings.remove("shortcuts");
            keyboard.retain(|field, _| !["command_key", "caps_lock_control", "find_on_command_tap"].contains(&field.as_str()));
            keyboard = fields(patched(Some(&to_raw_value(&keyboard)?), &before, &serde_json::to_value(&now.keyboard)?, None)?.get())?;
        }
    }
    if !gone && !named && !renamed {
        return Ok(None);
    }
    // (Not what is in there now: that may be a backup's, which nobody has read.)
    let said = if named { on } else { had.said.clone().filter(|_| !gone || there.said == had.said) };
    let left = if gone { InSettings::default() } else { had.clone() };
    Ok(Some((with_keyboard(settings, &keyboard)?, InSettings { said, ..left })))
}

/// Keep unchanged fields as written in `there`. For a change copied
/// from another row, `copied` has the original digits of its new values.
fn patched(
    there: Option<&serde_json::value::RawValue>,
    before: &serde_json::Value,
    after: &serde_json::Value,
    copied: Option<&serde_json::value::RawValue>,
) -> serde_json::Result<Box<serde_json::value::RawValue>> {
    use serde_json::{
        Value,
        value::{RawValue, to_raw_value},
    };
    let changed = || copied.map_or_else(|| to_raw_value(after), |text| Ok(text.to_owned()));
    let Some(there) = there else { return changed() };
    if before == after {
        return Ok(there.to_owned());
    }
    match (before, after) {
        (Value::Object(had), Value::Object(has)) => {
            if let Ok(mut all) = fields(there.get()) {
                let source = copied.map(|text| fields(text.get())).transpose()?;
                all.retain(|field, _| has.contains_key(field) || !had.contains_key(field));
                for (field, value) in has.iter().filter(|(field, value)| had.get(*field) != Some(*value)) {
                    let copy = source.as_ref().and_then(|fields| fields.get(field)).map(Box::as_ref);
                    let one = patched(all.get(field).map(Box::as_ref), had.get(field).unwrap_or(&Value::Null), value, copy)?;
                    all.insert(field.clone(), one);
                }
                return to_raw_value(&all);
            }
        }
        (Value::Array(had), Value::Array(has)) => {
            if let Ok(all) = serde_json::from_str::<Vec<Box<RawValue>>>(there.get())
                && all.len() == had.len()
            {
                let source = copied.map(|text| serde_json::from_str::<Vec<Box<RawValue>>>(text.get())).transpose()?;
                let one = |(n, (has, was)): (usize, (&Value, Option<usize>))| {
                    let copy = source.as_ref().and_then(|entries| entries.get(n)).map(Box::as_ref);
                    match was {
                        Some(at) => patched(Some(&all[at]), &had[at], has, copy),
                        None => patched(None, &Value::Null, has, copy),
                    }
                };
                return to_raw_value(&has.iter().zip(entries_before(had, has)).enumerate().map(one).collect::<Result<Vec<_>, _>>()?);
            }
        }
        _ => {}
    }
    changed()
}

/// Which entry of the list `had` each of `has` was: the same one, or a profile
/// by its name. No two were the same one. (Some have gone from between them,
/// and others came.)
fn entries_before(had: &[serde_json::Value], has: &[serde_json::Value]) -> Vec<Option<usize>> {
    use serde_json::Value;
    let (mut left, mut was) = ((0..had.len()).collect::<Vec<_>>(), vec![None; has.len()]);
    type Same = fn(&Value, &Value) -> bool;
    let named: Same = |a, b| a.get("name").is_some_and(|name| b.get("name") == Some(name));
    for alike in [Value::eq as Same, named] {
        for (has, was) in has.iter().zip(&mut was).filter(|(_, was)| was.is_none()) {
            *was = left.iter().position(|&at| alike(&had[at], has)).map(|at| left.remove(at));
        }
    }
    was
}

#[derive(Clone)]
struct EarlierCommands {
    /// The layout those that don't say were recorded on, and its variant.
    on: (String, String),
    /// As that version's settings have them, where they do: maybe their
    /// only copy.
    in_settings: Option<String>,
    /// The file Olo couldn't read. It may be the only copy.
    unread: Option<PathBuf>,
}

/// Which of `now` each of `commands` was, before a client changed them. That is
/// the one with its name, program and keys, where there is one: nobody changed
/// it. For the others it is one with the same name and program, then one with
/// its program, then one with its name, and of two like that the one that has
/// a key of its. No two were the same one.
fn before_the_change(commands: &[CommandShortcut], now: &[CommandShortcut]) -> Vec<Option<usize>> {
    let mut left: Vec<usize> = (0..now.len()).collect();
    let mut was = vec![None; commands.len()];
    type Same = fn(&CommandShortcut, &CommandShortcut) -> bool;
    let shares: Same = |c, had| c.keys.iter().any(|keys| had.keys.contains(keys));
    let named: Same = |c, had| c.name == had.name;
    let starts: Same = |c, had| c.command == had.command;
    let alike: [&[Same]; 7] = [&[CommandShortcut::is], &[named, starts, shares], &[named, starts], &[starts, shares], &[starts], &[named, shares], &[named]];
    for alike in alike {
        for (c, was) in commands.iter().zip(&mut was).filter(|(_, was)| was.is_none()) {
            *was = left.iter().position(|&at| alike.iter().all(|same| same(c, &now[at]))).map(|at| left.remove(at));
        }
    }
    was
}

/// A client from before `recorded_on` sent these `commands`: it has left out
/// that, and whatever else it didn't know a row has. Each has them again from
/// the one it was in `now`, but for keys it was given since.
fn keep_unknown(commands: &mut [CommandShortcut], now: &[CommandShortcut]) {
    let was = before_the_change(commands, now);
    for (c, was) in commands.iter_mut().zip(was).filter(|(c, _)| c.recorded_on.is_none()) {
        let was = was.map(|at| &now[at]);
        let waited = was.iter().flat_map(|had| had.recorded_on.iter().flatten());
        c.recorded_on = Some(waited.filter(|r| c.keys.contains(&r.keys)).cloned().collect());
        for (field, value) in was.iter().flat_map(|had| &had.others) {
            c.others.entry(field.clone()).or_insert_with(|| value.clone());
        }
    }
}

/// Why [`save_commands`] didn't.
#[derive(Debug)]
enum NotSaved {
    /// Another program has put other commands there, or taken them away.
    Changed,
    Failed(std::io::Error),
}

/// `commands`, written to `commands_path`, through a temporary file of this
/// process's own in the same folder, renamed into place. `file` is what
/// [`COMMANDS_FILE`] holds: what is there must be that until the very end, as
/// a backup may be restored while the disk takes the temporary file. Whoever
/// is putting a file there is waited for, or with `wait` false (as app_server
/// starts) nothing is saved. Whatever else `commands` go by must be the `same`
/// by then too. `now` and `from` are for [`commands_written`].
fn save_commands(commands: &[CommandShortcut], now: Option<&[CommandShortcut]>, from: Option<&str>, file: &mut Option<String>, wait: bool, same: impl FnOnce() -> bool) -> Result<(), NotSaved> {
    let text = commands_written(commands, now, from).map_err(|e| NotSaved::Failed(e.into()))?;
    let same = || if commands_text().is_ok_and(|there| there == *file) && same() { Ok(()) } else { Err(NotSaved::Changed) };
    replace_config_file(&commands_path(), 0o600, text.as_bytes(), wait, same, || Ok(()))?;
    *file = Some(text);
    Ok(())
}

/// What `commands.json` says of `commands`, which come `from` the list written
/// there. That was `now` until a client changed it (None: nobody did, and each
/// is the row of its own number). What a newer Olo has in a row is as it is
/// written in that list, since a number there may be longer than this one can
/// hold ([`Rows::written`]). Where that can't be known, it is an error, and
/// nothing is saved.
fn commands_written(commands: &[CommandShortcut], now: Option<&[CommandShortcut]>, from: Option<&str>) -> serde_json::Result<String> {
    use serde_json::value::{RawValue, to_raw_value};
    #[derive(serde::Serialize)]
    #[serde(untagged)]
    enum Row<'a> {
        Known(&'a CommandShortcut),
        AsWritten(Fields),
    }
    let known = |c: &CommandShortcut| c.others.is_empty() && c.recorded_on.iter().flatten().all(|r| r.others.is_empty());
    if commands.iter().all(known) {
        return serde_json::to_string_pretty(commands);
    }
    let texts: Vec<Fields> = from.and_then(|from| serde_json::from_str(from).ok()).unwrap_or_default();
    let had = from.and_then(|from| commands_in(from).ok()).unwrap_or_default();
    let list = || texts.iter().zip(&had).enumerate();
    // (The keys that wait in each row, and how that is written.)
    let texts_of = |row: &Fields| -> Vec<Box<RawValue>> { row.get("recorded_on").and_then(|all| serde_json::from_str(all.get()).ok()).unwrap_or_default() };
    let waiting: Vec<Vec<_>> = list().map(|(_, (text, had))| had.recorded_on.iter().flatten().zip(texts_of(text)).collect()).collect();
    let rows = std::cell::LazyCell::new(|| Rows::of(commands, now));
    let choose = |n, mut texts: Vec<(usize, Box<RawValue>)>| {
        if texts.windows(2).all(|pair| pair[0].1.get() == pair[1].1.get()) {
            return Ok(texts.pop().map(|(_, text)| text));
        }
        rows.written(n, texts)
    };
    let mut written = Vec::new();
    for (n, c) in commands.iter().enumerate() {
        if known(c) {
            written.push(Row::Known(c));
            continue;
        }
        let mut row = fields(&serde_json::to_string(c)?)?;
        for (field, value) in &c.others {
            let there = || list().filter_map(|(at, (text, had))| Some((at, text.get(field)?, had.others.get(field)?)));
            let mut texts: Vec<_> = there().filter(|(.., had)| *had == value).map(|(at, text, _)| (at, text.clone())).collect();
            // Reverting one field can make the whole object look equal
            // to another command's. Its text supplies only the changed
            // fields. Match the rest to their row, even after a rename.
            let partial = (value.is_object() || value.is_array()) && there().any(|(_, _, had)| had != value);
            if texts.is_empty() || partial {
                let copied = choose(n, texts)?;
                texts = there().map(|(at, text, had)| Ok((at, patched(Some(text), had, value, copied.as_deref())?))).collect::<serde_json::Result<_>>()?;
            }
            if let Some(text) = choose(n, texts)? {
                row.insert(field.clone(), text);
            }
        }
        if let Some(all) = &c.recorded_on {
            let one = |(nth, keys): (usize, &KeysOn)| {
                if keys.others.is_empty() {
                    return to_raw_value(keys);
                }
                // (Some may be there twice. Each is the one it was if all are.)
                let same = |all: &[KeysOn]| all.iter().filter(|other| *other == keys).count();
                let mut texts = Vec::new();
                for (at, row) in waiting.iter().enumerate() {
                    let mut had: Vec<_> = row.iter().filter(|(had, _)| *had == keys).map(|(_, text)| (at, text.clone())).collect();
                    if had.is_empty() {
                        for (old, text) in row.iter().filter(|(old, _)| old.which() == keys.which()) {
                            had.push((at, patched(Some(text), &serde_json::to_value(old)?, &serde_json::to_value(keys)?, None)?));
                        }
                    }
                    let which = if had.len() == same(all) { same(&all[..nth])..same(&all[..nth]) + 1 } else { 0..had.len() };
                    texts.extend_from_slice(&had[which]);
                }
                choose(n, texts)?.map_or_else(|| to_raw_value(keys), Ok)
            };
            row.insert("recorded_on".into(), to_raw_value(&all.iter().enumerate().map(one).collect::<serde_json::Result<Vec<_>>>()?)?);
        }
        written.push(Row::AsWritten(row));
    }
    serde_json::to_string_pretty(&written)
}

/// Which row of a list each of the `commands` in another was.
struct Rows<'a> {
    commands: &'a [CommandShortcut],
    /// The list before a client changed it. None: it is the same one.
    now: Option<&'a [CommandShortcut]>,
    /// The row that a command is, where nobody changed it. (Of two that look
    /// the same, one may be gone, and nobody knows which.)
    is: Vec<Option<usize>>,
    /// The most that each has of any row ([`Rows::alike`]).
    most: Vec<u8>,
}

impl<'a> Rows<'a> {
    fn of(commands: &'a [CommandShortcut], now: Option<&'a [CommandShortcut]>) -> Rows<'a> {
        let is = match now {
            None => (0..commands.len()).map(Some).collect(),
            Some(now) => {
                let same = |all: &[CommandShortcut], c: &CommandShortcut| all.iter().filter(|other| other.is(c)).count();
                before_the_change(commands, now).into_iter().zip(commands).map(|(was, c)| was.filter(|&at| c.is(&now[at]) && same(commands, c) == same(now, c))).collect()
            }
        };
        let mut rows = Rows { commands, now, is, most: Vec::new() };
        rows.most = (0..commands.len()).map(|n| (0..now.map_or(0, <[_]>::len)).map(|at| rows.alike(n, at)).max().unwrap_or(0)).collect();
        rows
    }

    /// How much command `n` has of the row `at`: all that a person sees of it
    /// (4), its name and its program (3), a key of its (2), or one of its name
    /// and its program (1).
    fn alike(&self, n: usize, at: usize) -> u8 {
        let (c, Some(had)) = (&self.commands[n], self.now.and_then(|now| now.get(at))) else { return 0 };
        match (c.name == had.name, c.command == had.command) {
            _ if c.is(had) => 4,
            (true, true) => 3,
            _ if c.keys.iter().any(|keys| had.keys.contains(keys)) => 2,
            (named, starts) => (named || starts).into(),
        }
    }

    /// The text of something that command `n` has and this Olo doesn't know.
    /// `texts` has that of each row where it is the same to this Olo, by the
    /// row's number. A long number may be another in each. So they must all say
    /// the same, or it must be known which row the command was. It is if nobody
    /// changed the command. If somebody did, it is a row that the command has
    /// the name and the program of, or a key. No other of these rows may have
    /// anything of the command then, but for one that another command has more
    /// of. Nor may another command have as much of the row. If it isn't known,
    /// that is an error. None: there are no `texts`.
    fn written(&self, n: usize, mut texts: Vec<(usize, Box<serde_json::value::RawValue>)>) -> serde_json::Result<Option<Box<serde_json::value::RawValue>>> {
        // (The spaces in a text say nothing.)
        let bare = |text: &serde_json::value::RawValue| text.get().split_whitespace().collect::<String>();
        let one = |texts: &[(usize, Box<serde_json::value::RawValue>)]| texts.windows(2).all(|two| bare(&two[0].1) == bare(&two[1].1));
        if texts.iter().any(|(at, _)| self.is[n] == Some(*at)) {
            texts.retain(|(at, _)| self.is[n] == Some(*at));
        }
        if !one(&texts) {
            // (What another command has of a row that it has the most of.)
            let others = |at| {
                let most = |other: usize| self.alike(other, at) == self.most[other];
                (0..self.commands.len()).filter(|&other| other != n && most(other)).map(|other| self.alike(other, at)).max().unwrap_or(0)
            };
            texts.retain(|&(at, _)| self.alike(n, at) > 0 && self.alike(n, at) >= others(at));
            let known = texts.iter().any(|&(at, _)| self.alike(n, at) > 1) && texts.iter().all(|&(at, _)| self.alike(n, at) > others(at));
            if !known || !one(&texts) {
                return Err(serde::ser::Error::custom(format!("it isn't known which command “{}” was", self.commands[n].name)));
            }
        }
        Ok(texts.pop().map(|(_, text)| text))
    }
}

/// The list the commands here come from, as it is written: `file`, which is
/// what [`COMMANDS_FILE`] holds, or an earlier version's in the settings.
fn commands_from(file: &Option<String>) -> Option<String> {
    file.clone().or_else(|| EARLIER_COMMANDS.lock().unwrap().as_ref().and_then(|e| e.in_settings.clone()))
}

impl From<std::io::Error> for NotSaved {
    fn from(e: std::io::Error) -> NotSaved {
        NotSaved::Failed(e)
    }
}

/// The folder `commands.json` and the settings are in, locked for as long as
/// it is open: only one program at a time puts such a file there. Preferences
/// locks it as it restores a backup's (`backup.rs`). (The loop doesn't, as it
/// saves the settings.) On a disk that can't lock a folder it is open and no
/// more. Any other error says nothing of who else is putting a file there, so
/// none is put there then.
///
/// It keeps other programs out. The threads here have it together, as each
/// has a file of its own to put there: one that waits for the disk the
/// settings are on kept every save of the commands waiting too. That is for as
/// long as it is the folder that has the name: another may be put in its place
/// while a thread has it, and Preferences locks that one then.
fn hold_config_folder(wait: bool) -> std::io::Result<std::sync::Arc<std::fs::File>> {
    use std::{
        fs::TryLockError,
        io::ErrorKind,
        sync::{Arc, Mutex, Weak},
    };
    static FOLDER: Mutex<Weak<std::fs::File>> = Mutex::new(Weak::new());
    let mut held = FOLDER.lock().unwrap_or_else(|e| e.into_inner());
    let path = commands_path();
    let path = folder_of(&path);
    if let Some(folder) = held.upgrade()
        && is_at(&folder, path)?
    {
        return Ok(folder);
    }
    loop {
        let folder = std::fs::File::open(path)?;
        let locked = if wait { folder.lock().map_err(TryLockError::Error) } else { folder.try_lock() };
        #[cfg(test)]
        let locked = match LOCK_ERROR.load(std::sync::atomic::Ordering::SeqCst) {
            0 => locked,
            e => Err(TryLockError::Error(std::io::Error::from_raw_os_error(e))),
        };
        match locked {
            Err(TryLockError::WouldBlock) => return Err(ErrorKind::WouldBlock.into()),
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => {}
            Err(TryLockError::Error(e)) if !cannot_lock(&e) => return Err(e),
            _ => {
                let folder = Arc::new(folder);
                *held = Arc::downgrade(&folder);
                return Ok(folder);
            }
        }
    }
}

/// The folder a file is in.
fn folder_of(path: &std::path::Path) -> &std::path::Path {
    path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."))
}

/// Whether `path` still leads to the open `folder`.
fn is_at(folder: &std::fs::File, path: &std::path::Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    #[cfg(test)]
    {
        let mut slow = SLOW_FOLDER.0.lock().unwrap();
        slow.1 |= slow.0.as_deref() == Some(path);
        drop(SLOW_FOLDER.1.wait_while(slow, |slow| slow.0.as_deref() == Some(path)).unwrap());
    }
    let (folder, there) = (folder.metadata()?, path.metadata()?);
    Ok((folder.dev(), folder.ino()) == (there.dev(), there.ino()))
}

/// [`replace_file`] for the settings or the commands, with the folder of both
/// locked ([`hold_config_folder`]) and once `may` says so. Where another
/// folder has been put in the place of that one, or of the one the file goes
/// into (the settings may be a link), nothing is put there, and it is read
/// again. `hold` comes after everything that looks at a disk, and what it
/// returns is held for the rename.
fn replace_config_file<T>(
    path: &std::path::Path,
    mode: u32,
    bytes: &[u8],
    wait: bool,
    may: impl FnOnce() -> Result<(), NotSaved>,
    hold: impl FnOnce() -> Result<T, NotSaved>,
) -> Result<(std::sync::Arc<std::fs::File>, T), NotSaved> {
    replace_file(path, mode, bytes, |into| {
        let folder = hold_config_folder(wait)?;
        may()?;
        if is_at(&folder, folder_of(&commands_path()))? && is_at(into, folder_of(path))? { Ok((folder, hold()?)) } else { Err(NotSaved::Changed) }
    })
}

/// Put `bytes` in the file at `path`, through a temporary file beside it that
/// nobody else can read. It gets the permissions in `mode`. `may` is asked once
/// that is on the disk, and what it returns comes back once it is in place. It
/// is given the folder all this is done in. That stays the one that was opened,
/// whatever has its name by then.
pub(crate) fn replace_file<T, E: From<std::io::Error>>(path: &std::path::Path, mode: u32, bytes: &[u8], may: impl FnOnce(&std::fs::File) -> Result<T, E>) -> Result<T, E> {
    static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    use std::io::Write;
    use std::os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    };
    std::fs::create_dir_all(folder_of(path))?;
    let into = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(folder_of(path))?;
    let dir = PathBuf::from(format!("/proc/self/fd/{}", into.as_raw_fd()));
    // The destination may already use all the bytes allowed for a name.
    let name = path.file_name().unwrap_or_default();
    for _ in 0..32 {
        let tmp = dir.join(format!(".olo.{}.{}.tmp", std::process::id(), TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        if tmp.file_name() == Some(name) {
            continue;
        }
        let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let put = || {
            file.write_all(bytes)?;
            file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
            file.sync_all()?;
            let held = may(&into)?;
            std::fs::rename(&tmp, dir.join(name))?;
            Ok(held)
        };
        let written = put();
        if written.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        return written;
    }
    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into())
}

/// Programs on a disk that takes its time: looking for one waits until it is
/// taken out of here.
#[cfg(test)]
pub(crate) static SLOW_PROGRAMS: (std::sync::Mutex<Vec<String>>, std::sync::Condvar) = (std::sync::Mutex::new(Vec::new()), std::sync::Condvar::new());

/// A folder on a disk that takes its time: looking whether it is still there
/// waits until it is taken out of here. And whether anyone has looked.
#[cfg(test)]
pub(crate) static SLOW_FOLDER: (std::sync::Mutex<(Option<PathBuf>, bool)>, std::sync::Condvar) = (std::sync::Mutex::new((None, false)), std::sync::Condvar::new());

/// What the disk says when `commands.json`'s folder is to be locked, as errno
/// has it (0: it is locked).
#[cfg(test)]
pub(crate) static LOCK_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// While this is true, no thread that gives the keys in `commands.json` their
/// names gets to that file.
#[cfg(test)]
pub(crate) static NAMES_HELD: (std::sync::Mutex<bool>, std::sync::Condvar) = (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// How many of those threads are done, whether or not they wrote it.
#[cfg(test)]
pub(crate) static NAMES_DONE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many checks of the commands' programs have said what they found.
#[cfg(test)]
pub(crate) static COMMANDS_CHECKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static COMMANDS_STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many command shortcuts' programs app_server has set out to start
/// (for tests: a count, where waiting for a program that shouldn't start
/// could only be a guess at how long).
#[cfg(test)]
pub fn commands_started() -> u64 {
    COMMANDS_STARTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Why `command` can't start, for the person and without its
/// arguments: it can't be split as a shell splits it, or its program
/// isn't there. `None` when it can.
pub(crate) fn command_problem(command: &CommandShortcut) -> Option<String> {
    let Some(argv) = shlex::split(&command.command) else {
        return Some("its command can't be read. Check its quotes.".into());
    };
    let Some(program) = argv.first() else {
        return Some("it has no program.".into());
    };
    #[cfg(test)]
    drop(SLOW_PROGRAMS.1.wait_while(SLOW_PROGRAMS.0.lock().unwrap(), |slow| slow.contains(program)).unwrap());
    let runnable = |p: &std::path::Path| {
        use rustix::fs::{Access, AtFlags, CWD, accessat};
        p.is_file() && accessat(CWD, p, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
    };
    let found =
        if program.contains('/') { runnable(std::path::Path::new(program)) } else { std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| runnable(&dir.join(program)))) };
    (!found).then(|| "its program isn't installed or can't be run.".into())
}

/// Why `commands` can't be saved, for the person. The ones there are in
/// `now` can stay as they are, whatever became of their program or of the
/// keys of the keyboard's layout, and have their keys.
fn validate_commands(commands: &[CommandShortcut], now: &[CommandShortcut], profile: &olo_protocol::KeyboardProfile) -> Result<(), String> {
    let mut now: Vec<&CommandShortcut> = now.iter().collect();
    let parse = |k: &String| k.parse::<olo_protocol::Keys>().ok();
    let all: Vec<olo_protocol::Keys> = commands.iter().flat_map(|c| &c.keys).filter_map(parse).collect();
    for c in commands {
        if let Some(at) = now.iter().position(|had| had.is(c)) {
            now.swap_remove(at);
            continue;
        }
        if let Some(problem) = command_problem(c) {
            return Err(format!("“{}”: {problem}", c.name));
        }
        for k in &c.keys {
            let keys = parse(k).ok_or_else(|| format!("“{}”: unknown shortcut.", c.name))?;
            if let Some(why) = olo_protocol::shortcuts::refuse_command_keys(&keys, profile) {
                return Err(format!("“{}”: {k}: {why}", c.name));
            }
            // (Itself is one.)
            if all.iter().filter(|other| other.clashes(&keys)).count() > 1 {
                return Err("Two commands use the same shortcut.".into());
            }
        }
    }
    Ok(())
}

/// The environment a command shortcut's program starts with: the
/// session's own variables from app_server's, and nothing of app_server's
/// own (its log level, its graphics drivers' choices, a test's settings).
pub(crate) fn session_env(wayland_display: Option<&str>) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    const KEPT: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PATH",
        "LANG",
        "LANGUAGE",
        "TZ",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_DIRS",
        "XDG_SESSION_ID",
        "XDG_SESSION_TYPE",
        "XDG_SESSION_CLASS",
        "XDG_SEAT",
        "XDG_VTNR",
        "XDG_CURRENT_DESKTOP",
        "DESKTOP_SESSION",
        "DBUS_SESSION_BUS_ADDRESS",
        "SSH_AUTH_SOCK",
        // Keep an Agent Screen on its own desktop, browser profile and sound route.
        "OLO_SCREEN",
        olo_protocol::SOCKET_ENV,
        "CHROME_CONFIG_HOME",
        "PULSE_SERVER",
    ];
    let mut env: Vec<_> = std::env::vars_os().filter(|(k, _)| k.to_str().is_some_and(|k| KEPT.contains(&k) || k.starts_with("LC_"))).collect();
    if let Some(socket) = wayland_display {
        env.push(("WAYLAND_DISPLAY".into(), socket.into()));
    }
    env
}

fn pager_path() -> PathBuf {
    config_path().with_extension("widgets.json")
}

// An unknown version stays on disk, including through an unrelated save.
fn read_pagers() -> Option<olo_protocol::deskbar::Pagers> {
    if std::env::var_os("OLO_SCREEN").is_some_and(|s| !s.is_empty()) || greeter_session() {
        return None;
    }
    match read_config(&pager_path()) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(layout) => Some(layout),
            Err(error) => {
                warn!(%error, "leaving an unreadable Deskbar widget file alone");
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(olo_protocol::deskbar::Pagers { version: 1, entries: Vec::new() }),
        Err(error) => {
            warn!(%error, "could not load Deskbar widgets");
            None
        }
    }
}

fn write_pagers(next: &olo_protocol::deskbar::Pagers) -> std::io::Result<()> {
    let path = pager_path();
    let mut saved = match read_config(&path) {
        Ok(text) => {
            let saved: serde_json::Value = serde_json::from_str(&text)?;
            if saved["version"] != 1 {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            saved
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({"version": 1}),
        Err(error) => return Err(error),
    };
    saved["entries"] = serde_json::to_value(&next.entries)?;
    replace_file(&path, 0o600, &serde_json::to_vec_pretty(&saved)?, |_| Ok::<_, std::io::Error>(()))
}

pub fn load_settings() -> Settings {
    read_settings().0
}

/// A newer keyboard profile can name keys this version doesn't know.
/// Use the defaults for those choices alone. The file stays read-only
/// so changing a workspace can't overwrite a newer profile.
fn settings_with_older_keyboard(text: &str) -> Option<Settings> {
    use olo_protocol::shortcuts::{CommandKey, HyperKey, HyperTap, Platform};
    use serde_json::Value;

    fn omit_unknown<T: serde::de::DeserializeOwned>(object: &mut Value, name: &str) -> bool {
        let Some(fields) = object.as_object_mut() else { return false };
        if fields.get(name).is_some_and(|v| v.is_string() && serde_json::from_value::<T>(v.clone()).is_err()) {
            fields.remove(name);
            return true;
        }
        false
    }

    fn profile(p: &mut Value) -> bool {
        let mut changed = omit_unknown::<Platform>(p, "platform");
        changed |= omit_unknown::<CommandKey>(p, "command_key");
        if let Some(hyper) = p.get_mut("hyper") {
            changed |= omit_unknown::<HyperKey>(hyper, "key");
            changed |= omit_unknown::<HyperTap>(hyper, "tap");
        }
        changed
    }

    let mut settings = serde_json::from_str::<Value>(text).ok()?;
    let keyboard = settings.get_mut("keyboard")?;
    let mut changed = keyboard.get_mut("profile").is_some_and(profile);
    if let Some(profiles) = keyboard.get_mut("profiles").and_then(Value::as_array_mut) {
        for p in profiles {
            changed |= profile(p);
        }
    }
    if !changed {
        return None;
    }
    serde_json::from_value(settings).ok()
}

/// [`load_settings`], and the file's own `keyboard` as it is written there,
/// which may have command shortcuts of an earlier version ([`load_commands`]).
/// Of one reading: a second could fail where the first didn't, and those would
/// be lost.
/// The last value says whether a save can start from what we read.
pub(crate) fn read_settings() -> (Settings, String, bool) {
    // With nothing chosen yet, the keyboard is the computer's.
    let first = || {
        let mut s = Settings::default();
        s.keyboard.layout_from_computer = Some(true);
        s
    };
    let text = read_config(&config_path());
    #[cfg(all(test, feature = "udev"))]
    crate::test_panels::settings_read();
    let raw = text.as_ref().ok().and_then(|text| fields(text).ok()).and_then(|mut all| all.remove("keyboard"));
    let (mut settings, writable) = match text {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(settings) => (settings, true),
            Err(e) => {
                if let Some(settings) = settings_with_older_keyboard(&text) {
                    warn!(?e, "using defaults for unknown keyboard choices and leaving the settings file alone");
                    (settings, false)
                } else {
                    warn!(?e, "leaving malformed settings alone");
                    (first(), false)
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !config_path().is_symlink() => (first(), true),
        Err(e) => {
            warn!(?e, "leaving unreadable settings alone");
            (first(), false)
        }
    };
    settings.deskbar.put_pagers(read_pagers());
    normalize_loaded_settings(&mut settings);
    (settings, raw.map(|keyboard| keyboard.get().to_owned()).unwrap_or_default(), writable)
}

fn pointer_theme_id(id: &str) -> &str {
    if olo_xdg::cursors::valid_id(id) { id } else { "" }
}

fn normalize_loaded_settings(settings: &mut Settings) {
    settings.security.never_lock_by_itself.get_or_insert(false);
    // A file from before the touches could be chosen: three or never, said,
    // so that Preferences' Revert resets to it.
    settings.security.keys.set_touches(settings.security.keys.touches());
    settings.browser.engine.get_or_insert_default();
    settings.browser.page_limit_mib.get_or_insert(0);
    settings.browser.auto_dark.get_or_insert(true);
    settings.terminal.tint_chosen_tab.get_or_insert(true);
    settings.check_for_system_updates.get_or_insert(true);
    settings.otalk_enabled.get_or_insert(false);
    settings.appearance.reduce_motion.get_or_insert(false);
    settings.headphones_pause.get_or_insert(true);
    settings.hot_corners.get_or_insert_with(Default::default);
    settings.reconcile_saver_corners();
    // Files from before the lock's delay have only the two times. Preferences
    // takes a server that leaves the delay out for an older one, which locks
    // on whole minutes, and Revert needs the delay to go back to.
    settings.screen_saver.set_lock_delay(settings.screen_saver.lock_delay());
    adopt_old_app_ids(settings);
    settings.tiling.upgrade();
    settings.migrate();
    keep_looks_current(settings);
    // Normalize omitted `deskbar.place` from older settings files to an
    // explicit Spot so Preferences' Revert resets cleanly back to TopRight,
    // and clear `folded` anywhere except TopRight.
    settings.deskbar.place = Some(settings.deskbar.spot());
    settings.deskbar.running_group_omitted.0 = false;
    settings.deskbar.main_display_only_omitted.0 = false;
    settings.deskbar.normalize_folded();
    settings.deskbar.normalize_widgets();
    // A file from before the pointer could be chosen: Olo's own, said, so
    // that Preferences' Revert resets to it.
    settings.appearance.pointer = Some(pointer_theme_id(settings.appearance.pointer()).to_owned());
    // A file from before new windows could open in the middle: cascaded,
    // said, so that Preferences' Revert resets to it.
    settings.tiling.new_window_place = Some(settings.tiling.new_window_place());
    // A file from before windows could snap at the screen's edges: off,
    // said, for the same reason.
    settings.tiling.edge_snap = Some(settings.tiling.edge_snap());
    // A file from before windows could be see-through: none are.
    settings.tiling.app_opacity.get_or_insert_default();
    settings.keyboard.command_keys.clear();
    settings.keyboard.profile_omitted.0 = false;
    settings.keyboard.profiles_omitted.0 = false;
}

/// A theme or wallpaper that has gone, named in `settings`, as what's
/// drawn instead: a theme in one of its colour sets, from before the
/// themes were one list, is the theme that set is now (BeOS's colours:
/// BeOS; a scheme's: the scheme; `Appearance::keep_current`); the themes
/// before Classic and Platinum draw Classic; their wallpapers and the
/// themes' own of then (`pack:classic`) are the themes' pictures now.
/// Kept so, every reader of the settings (Backgrounds, Themes, agents)
/// sees what's on the screen.
fn keep_looks_current(settings: &mut Settings) {
    settings.appearance.keep_current();
    if let Some(now) = settings.wallpaper.as_deref().and_then(olo_xdg::wallpapers::moved) {
        settings.wallpaper = Some(now);
    }
}

/// Settings saved before the rename name Tabula's apps (`tabula.terminal`):
/// as Olo's, or Terminal stops being a terminal to the keymap (and ⌘V
/// no longer pastes in it).
fn adopt_old_app_ids(settings: &mut Settings) {
    let apps = &mut settings.keyboard.terminal_apps;
    let mut seen = Vec::with_capacity(apps.len());
    for id in apps.drain(..).map(|id| olo_xdg::legacy::new_app_id(&id)) {
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    *apps = seen;
}

fn write_settings(mut disk: Settings) -> std::io::Result<()> {
    // Old readers must see only measures they can decode.
    disk.deskbar.pagers_omitted.0 = true;
    disk.keyboard.command_keys.clear();
    let mut disk = serde_json::to_vec_pretty(&disk)?;
    let mut file = hold_settings_file();
    let there = SettingsThere::read()?;
    let (path, mode) = match &there {
        Some(old) => {
            serde_json::from_str::<Settings>(&old.text)?;
            (old.path.clone(), old.mode)
        }
        None => (config_path(), 0o600),
    };
    let mut has = InSettings::default();
    let earlier = EARLIER_COMMANDS.lock().unwrap().clone();
    if let Some(earlier) = earlier {
        let settings: Fields = serde_json::from_slice(&disk)?;
        let mut keyboard = settings.get("keyboard").map_or(Ok(Fields::new()), |keyboard| fields(keyboard.get()))?;
        keyboard.insert(COMMANDS_ON.into(), serde_json::value::to_raw_value(&earlier.on)?);
        if let Some(rows) = earlier.in_settings {
            keyboard.insert(COMMANDS_IN_SETTINGS.into(), serde_json::value::RawValue::from_string(rows)?);
        }
        has = InSettings::of(&serde_json::to_string(&keyboard)?);
        disk = with_keyboard(settings, &keyboard)?.into_bytes();
    }
    replace_file(&path, mode, &disk, |into| if is_at(into, folder_of(&path))? && SettingsThere::read()? == there { Ok(()) } else { Err(std::io::Error::other("settings changed during save")) })?;
    *file = SettingsFile { has, older: false, saved: file.saved + 1 };
    Ok(())
}

/// `AnvilState::settle_scale` on the settings alone (udev.rs holds the
/// GPU's device as it sets a display up): `live`, and in Rescue the
/// person's own. The scale goes into the person's settings, and in Rescue
/// into its live ones too, so Rescue shows the display at it. True when
/// they changed and need saving and telling (`settings_changed`).
pub(crate) fn settle_scale(live: &mut Settings, rescue: Option<&mut crate::rescue::Rescue>, keep: bool, key: &str, name: &str, fitted: Option<f64>) -> bool {
    let in_rescue = rescue.is_some();
    let person = match rescue {
        Some(r) => &mut r.real,
        None => &mut *live,
    };
    let Some(fit) = person.display.scale_when_new(key, name, fitted) else { return false };
    let scale = if keep { person.display.scale } else { fit };
    person.display.config_mut(key, name).scale = Some(scale);
    if in_rescue {
        live.display.config_mut(key, name).scale = Some(scale);
    }
    info!(display = key, scale, kept = keep, "first scale for a display");
    true
}

/// A display's saved entry with what `config` sets.
pub fn update_entry(entry: &mut OutputConfig, config: &OutputConfig) {
    if let Some(mode) = &config.mode {
        entry.mode = Some(mode.clone());
    }
    if let Some(scale) = config.scale {
        entry.scale = Some(scale.clamp(0.5, 4.0));
    }
    if let Some(pos) = config.position {
        entry.position = Some(pos);
    }
    if let Some(r) = config.rotation.filter(|r| olo_protocol::ROTATIONS.contains(r)) {
        entry.rotation = Some(r);
    }
    if let Some(m) = &config.mirror {
        entry.mirror = (!m.is_empty()).then(|| m.clone());
    }
    // (Kept only when off: on is the default.)
    if let Some(on) = config.enabled {
        entry.enabled = (!on).then_some(false);
    }
    // The panel's corrections; Unknown, Unknown and Auto give it back
    // to Olo's own.
    if let Some(s) = config.subpixel {
        entry.subpixel = (s != olo_protocol::panels::Subpixel::Unknown).then_some(s);
    }
    if let Some(t) = config.technology {
        entry.technology = (t != olo_protocol::panels::Technology::Unknown).then_some(t);
    }
    if let Some(t) = config.text {
        entry.text = (t != olo_protocol::panels::TextMode::Auto).then_some(t);
    }
    if let Some(on) = config.vrr {
        entry.vrr = on.then_some(true);
    }
    // (Touch kept only when off: on is the default; so is the built-in
    // display's turning. Following the light is kept only when on: off
    // is its default.)
    if let Some(on) = config.touch {
        entry.touch = (!on).then_some(false);
    }
    if let Some(on) = config.auto_rotate {
        entry.auto_rotate = (!on).then_some(false);
    }
    if let Some(on) = config.auto_brightness {
        entry.auto_brightness = on.then_some(true);
    }
    if let Some(bias) = config.light_bias {
        // (A client's, within the range Olo keeps its own in: −1 to 1.)
        let bias = if bias.is_finite() { bias.clamp(-1.0, 1.0) } else { 0.0 };
        entry.light_bias = (bias.abs() > 0.005).then_some(bias);
    }
    // Its colours: Accurate isn't kept (the default); HDR only while on;
    // SDR's white whatever it's set to (unset, a built-in panel's
    // follows its brightness, so even 203 cd/m² is a choice).
    if let Some(m) = config.color_mode {
        entry.color_mode = (m != olo_protocol::color::ColorMode::Accurate).then_some(m);
    }
    if let Some(on) = config.hdr {
        entry.hdr = on.then_some(true);
    }
    if let Some(n) = config.sdr_nits {
        let n = n.clamp(crate::color::MIN_SDR_NITS, crate::color::MAX_SDR_NITS);
        entry.sdr_nits = Some(n);
    }
}

/// Brightness as it's set (SetOutputBrightness, the keys, a display's
/// own slider) in `current`, not from a client's possibly older copy:
/// the backlight's level, and SDR's white, which is the brightness of a
/// display in HDR (a client's copy from before the keys moved it put it
/// back with the next setting changed).
fn keep_brightness(settings: &mut Settings, current: &Settings) {
    for c in settings.display.outputs.values_mut() {
        c.brightness = None;
        c.sdr_nits = None;
    }
    for (key, c) in &current.display.outputs {
        if c.brightness.is_some() || c.sdr_nits.is_some() {
            let entry = settings.display.outputs.entry(key.clone()).or_default();
            (entry.brightness, entry.sdr_nits) = (c.brightness, c.sdr_nits);
        }
    }
}

/// Whether a display's change (ConfigureOutput) is told to every client
/// as SettingsChanged. A client such as Preferences keeps a whole copy of
/// the settings and sends all of it back with its next change, so a copy
/// that never heard of a new scale would put the old one back. A change
/// of only brightness or SDR's white sends no SettingsChanged.
/// SetSettings keeps those two from app_server's own copy
/// (`keep_brightness`), and the HDR white slider sends a change a step,
/// so each step would send every app that follows the settings a whole
/// copy of them.
fn told_to_clients(config: &OutputConfig) -> bool {
    *config != OutputConfig { brightness: config.brightness, sdr_nits: config.sdr_nits, ..OutputConfig::default() }
}

/// Older clients omit the sensor choices and Off in SetSettings. Only
/// ConfigureOutput and the brightness controls change them.
fn keep_sensor_choices(settings: &mut Settings, current: &Settings) {
    for config in settings.display.outputs.values_mut() {
        (config.auto_rotate, config.auto_brightness, config.light_bias, config.enabled) = (None, None, None, None);
    }
    for (key, own) in &current.display.outputs {
        if (own.auto_rotate, own.auto_brightness, own.light_bias, own.enabled) == (None, None, None, None) {
            continue;
        }
        let config = settings.display.outputs.entry(key.clone()).or_default();
        (config.auto_rotate, config.auto_brightness, config.light_bias, config.enabled) = (own.auto_rotate, own.auto_brightness, own.light_bias, own.enabled);
    }
}

/// Preserve `rex.notify_minded_subagents` when an incoming `SetSettings`
/// payload (e.g. from a preceding Deskbar build) omitted the field, while
/// honoring an explicit `false` (including Preferences' Defaults) and
/// defaulting first-load to `false`.
fn keep_omitted_rex_settings(settings: &mut Settings, current: &Settings) {
    settings.terminal.tint_chosen_tab.get_or_insert_with(|| current.terminal.tint_chosen_tab());
    // Mice's natural scrolling, from a client built before it.
    if settings.touchpad.mouse_natural_scroll.is_none() {
        settings.touchpad.mouse_natural_scroll = current.touchpad.mouse_natural_scroll;
    }
    // The swipes' fingers and way, each on its own, from a client built
    // before them (another Preferences pane saved, or Deskbar folding).
    if settings.touchpad.workspace_swipe.is_none() {
        settings.touchpad.workspace_swipe = current.touchpad.workspace_swipe;
    }
    if settings.touchpad.natural_swipe.is_none() {
        settings.touchpad.natural_swipe = current.touchpad.natural_swipe;
    }
    if settings.check_for_system_updates.is_none() {
        settings.check_for_system_updates = current.check_for_system_updates;
    }
    settings.otalk_enabled.get_or_insert_with(|| current.otalk_enabled());
    settings.appearance.reduce_motion.get_or_insert_with(|| current.appearance.reduce_motion());
    if settings.headphones_pause.is_none() {
        settings.headphones_pause = current.headphones_pause;
    }
    if settings.camera.confirm_on_screen.is_none() {
        settings.camera.confirm_on_screen = current.camera.confirm_on_screen;
    }
    if settings.camera.save_as_previewed.is_none() {
        settings.camera.save_as_previewed = current.camera.save_as_previewed;
    }
    if settings.save_folders.is_none() {
        settings.save_folders.clone_from(&current.save_folders);
    }
    if settings.security.never_lock_by_itself.is_none() {
        settings.security.never_lock_by_itself = current.security.never_lock_by_itself;
    }
    settings.security.keys.keep_touches(&current.security.keys);
    let passwords = &mut settings.security.passwords;
    if passwords.manager_omitted.0 {
        passwords.manager = current.security.passwords.manager;
        passwords.manager_omitted.0 = false;
    }
    if passwords.unlock_with_screen_omitted.0 {
        passwords.unlock_with_screen = current.security.passwords.unlock_with_screen;
        passwords.unlock_with_screen_omitted.0 = false;
    }
    if settings.chrome.omitted.0 {
        settings.chrome.use_installed = current.chrome.use_installed;
        settings.chrome.omitted.0 = false;
    }
    // The Always private list, from a client built before it.
    if settings.always_private.is_none() {
        settings.always_private = current.always_private.clone();
    }
    // The hot corners, from a client built before them.
    if settings.hot_corners.is_none() {
        settings.hot_corners = current.hot_corners.clone();
    }
    settings.reconcile_saver_corners();
    // The lock's delay after the saver starts, from a client built before it.
    settings.screen_saver.keep_lock_delay(&current.screen_saver);
    if settings.browser.omitted.0 {
        settings.browser = current.browser;
        settings.browser.omitted.0 = false;
    }
    if settings.browser.engine.is_none() {
        settings.browser.engine = current.browser.engine;
    }
    if settings.browser.page_limit_mib.is_none() {
        settings.browser.page_limit_mib = current.browser.page_limit_mib;
    }
    if settings.browser.auto_dark.is_none() {
        settings.browser.auto_dark = current.browser.auto_dark;
    }
    // The key that drags windows from anywhere, from a client built before it.
    if settings.keyboard.drag_windows.is_none() {
        settings.keyboard.drag_windows = current.keyboard.drag_windows;
    }
    // The ASUS display key, from a client built before it: another
    // Preferences pane saving the whole settings must not turn it off.
    if settings.keyboard.asus_display_key.is_none() {
        settings.keyboard.asus_display_key = current.keyboard.asus_display_key;
    }
    // Accents, from a client built before them: kept as chosen.
    if settings.keyboard.accents.is_none() {
        settings.keyboard.accents = current.keyboard.accents;
    }
    if std::mem::take(&mut settings.keyboard.profile_omitted.0) {
        settings.keyboard.profile.clone_from(&current.keyboard.profile);
    }
    // Migration needs to know whether the client saw the saved names.
    if settings.keyboard.profiles_omitted.0 {
        settings.keyboard.profiles.clone_from(&current.keyboard.profiles);
    }
    settings.keyboard.keep_omitted_hyper(&current.keyboard);
    // The pointer's theme, from a client built before it could be chosen.
    let pointer = settings.appearance.pointer.as_deref().unwrap_or_else(|| current.appearance.pointer());
    settings.appearance.pointer = Some(pointer_theme_id(pointer).to_owned());
    // Where new windows open, from a client built before it could be
    // chosen.
    if settings.tiling.new_window_place.is_none() {
        settings.tiling.new_window_place = Some(current.tiling.new_window_place());
    }
    // Snapping at the screen's edges, from a client built before it.
    if settings.tiling.edge_snap.is_none() {
        settings.tiling.edge_snap = Some(current.tiling.edge_snap());
    }
    // The apps whose windows are see-through, from a client built before
    // they could be chosen.
    if settings.tiling.app_opacity.is_none() {
        settings.tiling.app_opacity = Some(current.tiling.app_opacities().to_vec());
    }
    // Deskbar's place, from a client built before it could move.
    if settings.deskbar.place.is_none() {
        settings.deskbar.place = Some(current.deskbar.spot());
    }
    // Deskbar's Running group, from a client built before it could choose.
    if settings.deskbar.running_group_omitted.0 {
        settings.deskbar.running_group = current.deskbar.running_group;
        settings.deskbar.running_group_omitted.0 = false;
    }
    // Deskbar on the main display only, from a client built before it
    // could choose.
    if settings.deskbar.main_display_only_omitted.0 {
        settings.deskbar.main_display_only = current.deskbar.main_display_only;
        settings.deskbar.main_display_only_omitted.0 = false;
    }
    // Deskbar folds only at TopRight: moving a folded Deskbar elsewhere
    // unfolds it and saved state never keeps `folded = true` off TopRight.
    settings.deskbar.normalize_folded();
    if settings.deskbar.pagers_omitted.0 || current.deskbar.pagers_omitted.0 {
        settings.deskbar.put_pagers(current.deskbar.pagers());
    }
    settings.deskbar.normalize_widgets();
    if settings.rex.notify_minded_subagents_omitted.0 {
        settings.rex.notify_minded_subagents = current.rex.notify_minded_subagents;
        settings.rex.notify_minded_subagents_omitted.0 = false;
    }
    // Whether a host may save files here and read them, from a client
    // built when one switch said both.
    settings.rex.keep_file_choices(&current.rex);
}

/// `output` is set to mirror another.
fn entry_mirrors(display: &olo_protocol::DisplaySettings, output: &Output) -> bool {
    display.config(&display_key(output), &output.name()).is_some_and(|c| c.mirror.as_ref().is_some_and(|m| !m.is_empty()))
}

/// Keep the saved resolution when a display returns with different
/// timings. Match Display preferences by choosing the higher rate on a tie.
/// The choice on disk stays intact for the original connection.
pub(crate) fn saved_resolution<M: Copy + Into<smithay::output::Mode>>(saved: &olo_protocol::Mode, modes: impl IntoIterator<Item = M>) -> Option<M> {
    modes
        .into_iter()
        .filter_map(|candidate| {
            let mode = candidate.into();
            ((mode.size.w, mode.size.h) == (saved.width, saved.height)).then_some((candidate, mode.refresh))
        })
        .min_by_key(|&(_, rate)| (rate.abs_diff(saved.refresh), std::cmp::Reverse(rate)))
        .map(|(candidate, _)| candidate)
}

/// Where `output`'s settings are kept: its monitor, else its connector.
pub fn display_key(output: &Output) -> String {
    if let Some(Identity(told)) = output.user_data().get::<Identity>()
        && let Some((make, model, serial)) = told.borrow().as_ref()
    {
        return olo_protocol::display_key(&output.name(), make, model, serial);
    }
    let p = output.physical_properties();
    olo_protocol::display_key(&output.name(), &p.make, &p.model, &p.serial_number)
}

/// Who a display's monitor is, told after it was set up (its EDID came
/// late): make, model, serial (`display_identified`).
pub struct Identity(RefCell<Option<(String, String, String)>>);

/// Who a display's monitor is: make, model, serial, as told late or from
/// its EDID when it was set up.
pub fn display_identity(output: &Output) -> (String, String, String) {
    if let Some(Identity(told)) = output.user_data().get::<Identity>()
        && let Some(who) = told.borrow().as_ref()
    {
        return who.clone();
    }
    let p = output.physical_properties();
    (p.make, p.model, p.serial_number)
}

/// The monitor's identity can arrive late. The connector name and
/// serial number can both be reused on the next connection.
#[derive(Default)]
struct Attachment {
    id: Cell<Option<[u8; 16]>>,
}

fn attachment(output: &Output) -> [u8; 16] {
    let slot = &output.user_data().get_or_insert(Attachment::default).id;
    if let Some(id) = slot.get() {
        return id;
    }
    let mut id = [0; 16];
    if getrandom::fill(&mut id).is_err() {
        // Zero refuses edits. Omitting the ID would signal an older server.
        return [0; 16];
    }
    slot.set(Some(id));
    id
}

/// Only a guarded Display preview needs a Keep reply. Older clients
/// announce a mode directly and can still ask to restore it later.
struct DisplayTrial {
    owner: std::rc::Weak<crate::ipc::Conn>,
    name: String,
    attachment: [u8; 16],
    id: [u8; 16],
    key: String,
    field: TrialField,
}

enum TrialField {
    Mode { tried: olo_protocol::Mode, saved: Option<olo_protocol::Mode>, waiting: bool },
    Hdr(Option<bool>),
}

impl DisplayTrial {
    fn owned_by(&self, conn: &std::rc::Rc<crate::ipc::Conn>) -> bool {
        self.owner.ptr_eq(&std::rc::Rc::downgrade(conn))
    }

    /// Restore only the field being tried. A different choice has
    /// already taken over if that field no longer matches.
    fn restore(&self, display: &mut olo_protocol::DisplaySettings) -> bool {
        if matches!(self.field, TrialField::Mode { waiting: true, .. }) {
            // Nothing has left the Output while it awaits identification.
            return true;
        }
        let Some(entry) = display.outputs.get_mut(&self.key) else { return false };
        match &self.field {
            TrialField::Mode { tried, saved, .. } if entry.mode.as_ref() == Some(tried) => entry.mode.clone_from(saved),
            TrialField::Hdr(previous) if entry.hdr == Some(true) => entry.hdr = *previous,
            _ => return false,
        }
        true
    }
}

/// A mode accepted through Display while this output awaited its EDID.
/// A later identification must not undo that choice or an active preview.
#[derive(Default)]
struct ModeChosen {
    chosen: RefCell<Option<olo_protocol::Mode>>,
    preview: RefCell<Option<PreviewedMode>>,
    /// A choice on a monitor set up from the last monitor's EDID.
    /// Only the display connected now can claim it.
    waiting: Cell<bool>,
    /// Before the first display settings edit while the EDID was missing.
    before_edit: RefCell<Option<HashMap<String, olo_protocol::Mode>>>,
}

pub(crate) fn waiting_mode(output: &Output) -> Option<olo_protocol::Mode> {
    let choice = output.user_data().get::<ModeChosen>()?;
    if !choice.waiting.get() {
        return None;
    }
    choice.chosen.borrow().clone()
}

pub(crate) fn forget_mode_choice(output: &Output) {
    if let Some(mode) = output.user_data().get::<ModeChosen>() {
        mode.preview.take();
        mode.waiting.set(false);
        mode.before_edit.take();
        mode.chosen.take();
    }
}

fn mode_chosen(output: &Output) -> bool {
    output.user_data().get::<ModeChosen>().is_some_and(|m| m.chosen.borrow().is_some())
}

/// One question per output. Its previous mode belongs to this connection
/// of the monitor, even when another monitor uses the port next.
#[derive(Clone)]
struct PreviewedMode {
    id: [u8; 16],
    key: String,
    tried: olo_protocol::Mode,
    before: olo_protocol::Mode,
    saved: Option<olo_protocol::Mode>,
    chosen: bool,
    identified: bool,
}

fn protocol_mode(m: smithay::output::Mode) -> olo_protocol::Mode {
    olo_protocol::Mode { width: m.size.w, height: m.size.h, refresh: m.refresh }
}

impl PreviewedMode {
    fn active(output: &Output, settings: &Settings, id: [u8; 16], in_rescue: bool, live: Option<&olo_protocol::Mode>) -> Option<Self> {
        let choice = output.user_data().get::<ModeChosen>()?;
        let question = choice.preview.borrow();
        let current = question.as_ref()?;
        let pending = waiting_mode(output);
        let (key, saved) = if let Some(mode) = pending.as_ref() { (output.name(), Some(mode)) } else { (display_key(output), settings.display.outputs.get(&current.key)?.mode.as_ref()) };
        if current.id != id || current.key != key || (!in_rescue && live != Some(&current.tried)) || saved != Some(&current.tried) {
            return None;
        }
        Some(current.clone())
    }

    fn restore(&self, output: &Output) -> (olo_protocol::Mode, Option<olo_protocol::Mode>) {
        let modes = output.modes();
        let available = |m| saved_resolution(m, modes.iter().copied()).map(protocol_mode);
        // A newly identified monitor has a profile of its own. Otherwise
        // go back to what worked, preserving any separate startup choice.
        if self.identified
            && let Some(found) = self.saved.as_ref().and_then(available)
        {
            return (found.clone(), Some(found));
        }
        let live = available(&self.before).unwrap_or_else(|| self.before.clone());
        let saved = if self.saved.as_ref() == Some(&self.before) { Some(live.clone()) } else { self.saved.clone() };
        (live, saved)
    }
}

/// On a display set up without an EDID as the monitor last seen on its
/// connector (`udev::seen_monitors`): true until an EDID says whether it
/// is that monitor (`monitor_confirmed`).
struct Guessed(Cell<bool>);

/// `output` is only taken for its monitor (`Guessed`).
pub fn guess_monitor(output: &Output) {
    output.user_data().insert_if_missing(|| Guessed(Cell::new(true)));
}

pub(crate) fn guessed(output: &Output) -> bool {
    output.user_data().get::<Guessed>().is_some_and(|g| g.0.get())
}

thread_local! {
    /// What `spawn_program` was asked to start, in a test: each program
    /// with its arguments, as one line.
    static STARTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What `spawn_program` was asked to start since the last call, in a test.
#[cfg(test)]
pub(crate) fn started_by_tests() -> Vec<String> {
    STARTED.take()
}

#[cfg(test)]
thread_local! {
    static LOOKED_UP: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How often a window's display was looked up (`display_of`) since the
/// last call, in a test.
#[cfg(test)]
pub(crate) fn displays_looked_up() -> usize {
    LOOKED_UP.take()
}

/// The order of a display's colour stripes as the kernel had it from the
/// display when it was set up (what wl_output says may be a guess).
pub struct DrmSubpixel(pub smithay::output::Subpixel);

pub fn to_panel_subpixel(s: smithay::output::Subpixel) -> olo_protocol::panels::Subpixel {
    use olo_protocol::panels::Subpixel as P;
    use smithay::output::Subpixel as S;
    match s {
        S::Unknown => P::Unknown,
        S::None => P::None,
        S::HorizontalRgb => P::Rgb,
        S::HorizontalBgr => P::Bgr,
        S::VerticalRgb => P::VerticalRgb,
        S::VerticalBgr => P::VerticalBgr,
    }
}

pub fn from_panel_subpixel(s: olo_protocol::panels::Subpixel) -> smithay::output::Subpixel {
    use olo_protocol::panels::Subpixel as P;
    use smithay::output::Subpixel as S;
    match s {
        P::Unknown => S::Unknown,
        P::None => S::None,
        P::Rgb => S::HorizontalRgb,
        P::Bgr => S::HorizontalBgr,
        P::VerticalRgb => S::VerticalRgb,
        P::VerticalBgr => S::VerticalBgr,
    }
}

/// What a display's panel is, from what it says, Olo's guesses and the
/// person's settings (`config`), and how its text is drawn, with why.
pub fn panel(
    connector: &str,
    make: &str,
    model: &str,
    size_mm: (i32, i32),
    mode_width: Option<i32>,
    refresh_mhz: i32,
    drm_subpixel: smithay::output::Subpixel,
    scale: f64,
    rotation: u16,
    config: Option<&olo_protocol::OutputConfig>,
) -> olo_protocol::panels::Panel {
    use olo_protocol::panels::{self, Source, Subpixel};
    let internal = crate::power::is_internal(connector);
    let ppi = mode_width.and_then(|w| panels::ppi(w, size_mm.0));
    let (technology, technology_from) = match config.and_then(|c| c.technology) {
        Some(t) => (t, Source::Setting),
        None => (panels::guess_technology(make, model, internal, ppi), Source::Guess),
    };
    let told = to_panel_subpixel(drm_subpixel);
    let (subpixel, subpixel_from) = match config.and_then(|c| c.subpixel) {
        Some(s) => (s, Source::Setting),
        None if told != Subpixel::Unknown => (told, Source::Display),
        None => (panels::guess_subpixel(technology), Source::Guess),
    };
    let (text, text_from, text_why) = match config.and_then(|c| c.text).filter(|t| *t != panels::TextMode::Auto) {
        Some(t) => (t, Source::Setting, "Chosen in Preferences.".to_string()),
        None => {
            let (t, why) = panels::text_mode(ppi, scale, subpixel, rotation);
            (t, Source::Guess, why)
        }
    };
    panels::Panel { ppi, internal, technology, technology_from, subpixel, subpixel_from, refresh_hz: refresh_mhz as f32 / 1000.0, text: Some(text), text_from, text_why }
}

/// Minutes since local midnight.
/// Seconds since local midnight, with their fraction.
fn local_seconds() -> f64 {
    // SAFETY: plain libc time calls with valid pointers.
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&ts.tv_sec, &mut tm);
        (tm.tm_hour * 3600 + tm.tm_min * 60 + tm.tm_sec) as f64 + ts.tv_nsec as f64 / 1e9
    }
}

fn local_minutes() -> u32 {
    // SAFETY: plain libc time calls with valid pointers.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        (tm.tm_hour * 60 + tm.tm_min) as u32
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    // ---- windows -------------------------------------------------------

    /// All toplevels, mapped and parked.
    pub fn all_windows(&self) -> Vec<WindowElement> {
        let mut v: Vec<WindowElement> = self.space.elements().cloned().collect();
        v.extend(self.parked.0.borrow().iter().cloned());
        v
    }

    /// The display `w` is on, or was on while hidden or on another
    /// workspace (where it comes back).
    pub(crate) fn display_of(&self, w: &WindowElement) -> Option<Output> {
        #[cfg(test)]
        LOOKED_UP.set(LOOKED_UP.get() + 1);
        if self.space.element_location(w).is_some() {
            return self.window_output(w);
        }
        self.parked_display(w)
    }

    fn parked_display(&self, w: &WindowElement) -> Option<Output> {
        let parked_on = w.meta().parked_on.borrow().clone();
        if let Some(o) = parked_on.and_then(|name| self.space.outputs().find(|o| o.name() == name).cloned()) {
            return Some(o);
        }
        let size = smithay::desktop::space::SpaceElement::geometry(w).size;
        let middle = (w.meta().saved_location.get() + size.downscale(2).to_point()).to_f64();
        self.space.output_under(middle).next().cloned().or_else(|| self.main_output())
    }

    /// The windows whose shares are drawn with `output`'s frames: those
    /// mostly on it, and those parked on it (on another of its
    /// workspaces, or hidden), drawn from what they showed last. None
    /// while the screen is locked.
    pub(crate) fn capture_windows_on(&self, output: &Output, locked: bool) -> Vec<u64> {
        let mut ids = crate::capture::windows_on(&self.space, output, locked);
        if !locked {
            ids.extend(self.parked.0.borrow().iter().filter(|w| self.display_of(w).as_ref() == Some(output)).map(|w| w.id()));
        }
        ids
    }

    /// What pictures of `output`'s workspaces need (`capture::Desk`).
    pub(crate) fn capture_desk(&self, output: &Output) -> crate::capture::Desk {
        let count = self.settings.workspace_count.max(1);
        let color = |i| {
            let [r, g, b] = self.settings.workspace_color(i);
            Color32F::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0)
        };
        let parked =
            self.parked.0.borrow().iter().filter(|w| !w.meta().minimized.get() && self.display_of(w).as_ref() == Some(output)).filter_map(|w| Some((w.clone(), w.meta().workspace.get()?))).collect();
        let everywhere =
            self.space.elements().rev().filter(|w| w.meta().pip.get() && self.window_output(w).as_ref() == Some(output)).filter_map(|w| Some((w.clone(), self.space.element_location(w)?))).collect();
        crate::capture::Desk { showing: self.showing(output), last: count - 1, rescue: self.rescue.is_some(), colors: (0..count).map(color).collect(), parked, everywhere }
    }

    /// The windows parked on `output` that a share open shows live: on a
    /// workspace of its shown while it shows another, or shown alone.
    pub(crate) fn followed_parked(&self, output: &Output) -> Vec<WindowElement> {
        let last = self.settings.workspace_count.max(1) - 1;
        let (workspaces, windows) = self.captures.followed(output, last);
        if workspaces.is_empty() && windows.is_empty() {
            return Vec::new();
        }
        self.parked
            .0
            .borrow()
            .iter()
            .filter(|w| windows.contains(&w.id()) || !w.meta().minimized.get() && w.meta().workspace.get().is_some_and(|ws| workspaces.contains(&ws)))
            .filter(|w| self.display_of(w).as_ref() == Some(output))
            .cloned()
            .collect()
    }

    /// Shares and the overview keep these parked windows drawing.
    pub(crate) fn followed_ids(&self) -> HashSet<u64> {
        let mut ids = HashSet::new();
        if self.captures.live() {
            for output in self.space.outputs() {
                ids.extend(self.followed_parked(output).iter().map(WindowElement::id));
            }
        }
        if let Some(overview) = &self.overview {
            ids.extend(overview.cells.iter().map(|cell| cell.window.id()));
        }
        ids
    }

    /// Whether a window put away may be told it is out of sight
    /// (`set_suspended`). One that an act is waiting for, not placed yet,
    /// may not: Olo's kit draws nothing while it is told so, a window is
    /// placed only by its first content (`place_parked`), and the act
    /// comes up only once it is (`raise_due`). That is a window of the
    /// act, or one a held window of the act waits for to be placed over
    /// it (`wanted`, from `wanted_by_acts`). It is told once it is placed
    /// and put away again. Any other window not placed yet is told, and is
    /// placed as it draws once it is shown.
    pub(crate) fn may_suspend(&self, w: &WindowElement, wanted: &HashSet<u64>) -> bool {
        w.meta().placed.get() || w.meta().pip.get() || !(self.in_act(w) || wanted.contains(&w.id()))
    }

    /// Update the pending configure. The first configure waits for the
    /// client's first commit, even if the window is already parked.
    pub(crate) fn set_suspended(toplevel: &smithay::wayland::shell::xdg::ToplevelSurface, away: bool) -> bool {
        const SUSPENDED_SINCE: u32 = 6;
        if toplevel.xdg_toplevel().version() < SUSPENDED_SINCE {
            return false;
        }
        toplevel.with_pending_state(|s| if away { s.states.set(xdg_toplevel::State::Suspended) } else { s.states.unset(xdg_toplevel::State::Suspended) })
    }

    /// Tell clients when they can pause work such as a video preview.
    /// Covered windows stay mapped and the server still sends them frames.
    fn tell_sight(&self) {
        let followed = self.followed_ids();
        let wanted = self.wanted_by_acts();
        let parked = self.parked.0.borrow();
        let showing = self.space.elements().map(|w| (w, false));
        for (w, away) in showing.chain(parked.iter().map(|w| (w, !followed.contains(&w.id()) && self.may_suspend(w, &wanted)))) {
            let Some(t) = w.0.toplevel() else { continue };
            if w.alive() && t.is_initial_configure_sent() && Self::set_suspended(t, away) {
                t.send_pending_configure();
            }
        }
    }

    /// Window `id` for a share of it, shown or parked, and the scale of
    /// the display it's on (or was on, parked: where it's drawn).
    pub(crate) fn capture_window(&self, id: u64) -> Option<(WindowElement, f64)> {
        let scale_of = |o: Option<Output>| o.map_or(1.0, |o| o.current_scale().fractional_scale());
        if let Some(w) = self.space.elements().find(|w| w.id() == id) {
            return Some((w.clone(), scale_of(self.space.outputs_for_element(w).first().cloned())));
        }
        let w = self.parked.0.borrow().iter().find(|w| w.id() == id).cloned()?;
        let scale = scale_of(self.display_of(&w));
        Some((w, scale))
    }

    pub fn window_by_id(&self, id: u64) -> Option<WindowElement> {
        self.space.elements().find(|w| w.id() == id).cloned().or_else(|| self.parked.0.borrow().iter().find(|w| w.id() == id).cloned())
    }

    /// Set or fade the red dot on the windows the caller may mark.
    pub(crate) fn set_window_unread(&mut self, target: UnreadTarget<'_>, unread: bool, clear_on_focus: bool) {
        let windows: Vec<WindowElement> = self
            .all_windows()
            .into_iter()
            .filter(|w| match target {
                UnreadTarget::Program { pid, surface } => w.wl_surface().is_some_and(|wl| {
                    surface.is_none_or(|id| wl.id().protocol_id() == id) && self.display_handle.get_client(wl.id()).ok().and_then(|c| crate::state::client_pid(&c, &self.display_handle)) == Some(pid)
                }),
                UnreadTarget::App(app_id) => w.app_id() == app_id,
            })
            .collect();
        for w in &windows {
            let meta = w.meta();
            if unread {
                meta.unread.set(Some(Unread { fading: None, clear_on_focus }));
            } else {
                meta.unread_fade();
            }
        }
        if !windows.is_empty() {
            self.backend_data.wake(None);
        }
    }

    pub fn window_infos(&self) -> Vec<WindowInfo> {
        self.collect_window_infos(&mut [])
    }

    /// Window `w` is private (`WindowInfo::private`): its app put the word
    /// `private` in its xdg-toplevel-tag, the person marked it, or its app
    /// is on their Always private list (`Settings::always_private`); or
    /// the window it was opened from (its xdg parent: a dialog's window,
    /// that window's) is private.
    pub(crate) fn is_private(&self, w: &WindowElement) -> bool {
        use smithay::wayland::{compositor, shell::xdg::XdgToplevelSurfaceData, xdg_toplevel_tag::XdgToplevelTagSurfaceData};
        // (The person's own list in Rescue too: Rescue's settings are Olo's.)
        let settings = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
        if w.meta().marked_private.get() || settings.always_private(&w.app_id()) {
            return true;
        }
        let mut surface = w.wl_surface().map(|s| s.into_owned());
        // (A few parents deep at most: a client that makes its windows
        // each other's parents gets no answer from a loop.)
        for depth in 0..8 {
            let Some(s) = surface else { return false };
            if depth > 0
                && let Some(parent) = self.window_for_surface(&s)
                && (parent.meta().marked_private.get() || settings.always_private(&parent.app_id()))
            {
                return true;
            }
            let (private, parent) = compositor::with_states(&s, |states| {
                let tag = states.data_map.get::<XdgToplevelTagSurfaceData>().and_then(|d| d.tag());
                let parent = states.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().ok().and_then(|role| role.parent.clone()));
                (tag.is_some_and(|t| t.split_whitespace().any(|word| word == olo_protocol::PRIVATE_TAG)), parent)
            });
            if private {
                return true;
            }
            surface = parent;
        }
        false
    }

    fn collect_window_infos(&self, maps: &mut [pager::Map]) -> Vec<WindowInfo> {
        // A menu takes the keyboard while its window stays active. A
        // layer's menu has no window to mark in this list.
        let focused = self.seat.get_keyboard().and_then(|k| k.current_focus()).and_then(|focus| match focus {
            KeyboardFocusTarget::Popup(popup) => find_popup_root_surface(&popup).ok(),
            other => other.wl_surface().map(|s| s.into_owned()),
        });
        let mains = self.main_windows();
        let pinned = self.pinned_mains();
        let locked_slots = self.locked_slots();
        let mut infos: Vec<WindowInfo> = self
            .all_windows()
            .into_iter()
            .map(|w| {
                let client = w.wl_surface().and_then(|s| self.display_handle.get_client(s.id()).ok());
                let pid = client.as_ref().and_then(|c| crate::state::client_pid(c, &self.display_handle));
                // OTalk windows reconnect through the kit even without an
                // installed launcher. Their IDs depend on the profile.
                let app_id = w.app_id();
                let kept = olo_xdg::apps::our_app(&app_id).is_some()
                    || olo_xdg::experimental::is_otalk_id(&app_id)
                    || client.and_then(|c| c.get_data::<crate::state::ClientState>().map(|s| s.proxied)).unwrap_or(false);
                let meta = w.meta();
                let at = self.space.element_location(&w);
                let display = if at.is_some() { self.window_output(&w) } else { self.parked_display(&w) };
                let shown = || display.as_ref().map_or(0, |o| self.showing(o));
                let workspace = if at.is_some() { shown() } else { meta.workspace.get().unwrap_or_else(shown) };
                if !maps.is_empty() {
                    self.map_window(maps, &w, display.as_ref(), workspace, at);
                }
                let place = self.groups.place(&w);
                let label = meta.window_name.borrow();
                WindowInfo {
                    id: meta.id,
                    app_id,
                    title: w.title(),
                    name: label.as_ref().and_then(|l| l.name.clone()),
                    emoji: label.as_ref().and_then(|l| l.emoji.clone()),
                    pid,
                    workspace,
                    minimized: meta.minimized.get(),
                    focused: focused.is_some() && w.wl_surface().map(|s| s.into_owned()) == focused,
                    chosen: self.twitch.as_ref().is_some_and(|t| t.rows.get(t.row).and_then(|r| r.1.get(t.index)) == Some(&meta.id)),
                    rolled: w.rolled(),
                    on_top: meta.on_top.get(),
                    all_workspaces: meta.all_workspaces.get(),
                    scratch: meta.scratch.get(),
                    fullscreen: crate::shell::autotile::fullscreen(&w),
                    covered: meta.covered.get(),
                    zoomed: self.is_zoomed(&w),
                    zoomed_along: Self::zoomed_axis(&w).map(|a| match a {
                        crate::shell::tiling::Axis::Vertical => olo_protocol::ZoomAxis::Vertical,
                        crate::shell::tiling::Axis::Horizontal => olo_protocol::ZoomAxis::Horizontal,
                    }),
                    kept,
                    private: self.is_private(&w),
                    marked_private: meta.marked_private.get(),
                    group: place.map(|(g, _)| g),
                    groupable: self.groupable(&w),
                    tiled: Self::tile_state(&w).0.is_some(),
                    part: match Self::tile_state(&w) {
                        (Some(t), part) => {
                            let (x, y, pw, ph) = part.unwrap_or(t.fraction());
                            Some([x, y, pw, ph])
                        }
                        (None, _) => None,
                    },
                    floating: self.floats(&w),
                    float: Self::float_override(&w),
                    floats_always: Self::floats_always(&w),
                    main: mains.contains(&meta.id),
                    main_pinned: pinned.contains(&meta.id),
                    locked_slot: locked_slots.get(&meta.id).copied(),
                    output: display.map(|o| o.name()),
                    tab: place.map(|(_, t)| t),
                    behind: self.behind_in_group(&w),
                    frame: None,
                    content: None,
                    surface_frame: None,
                    least: None,
                    tab_frame: None,
                    popups: Vec::new(),
                    settling: false,
                    stack: None,
                    glowing: w.meta().glow_strength() > 0.0,
                    unread: w.meta().unread.get().is_some_and(|u| u.fading.is_none()),
                    surface: w.wl_surface().map(|s| s.id().protocol_id()),
                    // (Picture in picture is placed by itself, never by
                    // `restore_placement`.)
                    unplaced: !meta.placed.get() && !meta.pip.get(),
                }
            })
            .collect();
        infos.sort_by_key(|i| i.id);
        infos
    }

    /// [`window_infos`](Self::window_infos) with where each window on
    /// screen is.
    pub fn window_infos_with_frames(&self) -> Vec<WindowInfo> {
        let mut infos = self.window_infos();
        let frame = |r: smithay::utils::Rectangle<i32, smithay::utils::Logical>| olo_protocol::Frame { x: r.loc.x, y: r.loc.y, width: r.size.w, height: r.size.h };
        let on_screen: Vec<&WindowElement> = self.space.elements().rev().collect();
        for info in &mut infos {
            let Some(stack) = on_screen.iter().position(|w| w.id() == info.id) else { continue };
            let w = on_screen[stack];
            let Some(at) = self.space.element_location(w) else { continue };
            info.stack = Some(stack as u32);
            let geo = smithay::desktop::space::SpaceElement::geometry(w);
            // (Full screen, it's drawn over its display, from its corner:
            // where it is kept is where it goes back to. Told that place,
            // an agent saw a window at (48, 40) the display's size.)
            let shown = self.space.outputs().find(|o| crate::shell::shown_fullscreen(&self.space, o).as_ref() == Some(w)).and_then(|o| self.space.output_geometry(o));
            info.frame = Some(frame(shown.unwrap_or_else(|| smithay::utils::Rectangle::new(at, geo.size))));
            let least = crate::shell::groups::least_frame(w);
            info.least = Some([least.w, least.h]);
            // (And one not drawn at all yet, a window just opened: on its
            // way to its first frame, not a window shrunk to nothing.)
            info.settling = self.gliding(w)
                || self.round_moving(w)
                // The client can acknowledge the group size yet draw
                // its old size. A click still reaches the previous tab.
                || (w.decorated() && w.decoration().fronting.is_some())
                || match w.0.underlying_surface() {
                    smithay::desktop::WindowSurface::Wayland(t) => {
                        crate::shell::settling(t) || !smithay::backend::renderer::utils::with_renderer_surface_state(t.wl_surface(), |s| s.buffer().is_some()).unwrap_or(false)
                    }
                };
            // As screenshots find it: where the element draws from, then
            // past the tab and border.
            let content = if w.decorated() { Rectangle::new(at - geo.loc + crate::shell::deco::content_offset(), w.content_size()) } else { Rectangle::new(at, geo.size) };
            info.content = Some(frame(content));
            if w.decorated() {
                let (title, content) = (w.window_label(), w.content_size());
                let tab = w.decoration().tab_layout(&title, content).rect();
                info.tab_frame = Some(frame(smithay::utils::Rectangle::new(at - geo.loc + tab.loc, tab.size)));
            }
            if let Some(surface) = w.wl_surface() {
                // The surface size accounts for the viewport, scale and transform.
                // A shadow can extend farther below the window than above it.
                if let Some(size) = smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |s| s.surface_size()).flatten() {
                    let root = Rectangle::new(at - geo.loc + w.client_render_offset(), size);
                    if root != content && root.contains_rect(content) {
                        info.surface_frame = Some(frame(root));
                    }
                }
                // Popups are placed from the client's geometry.
                let origin = at + w.content_offset();
                info.popups = smithay::desktop::PopupManager::popups_for_surface(&surface)
                    .map(|(popup, offset)| {
                        // A popup that set no geometry is its surfaces' size.
                        let size = Some(popup.geometry().size).filter(|s| s.w > 0 && s.h > 0);
                        let size = size.unwrap_or_else(|| smithay::desktop::utils::bbox_from_surface_tree(popup.wl_surface(), (0, 0)).size);
                        frame(smithay::utils::Rectangle::new(origin + offset, size))
                    })
                    .collect();
            }
        }
        infos
    }

    /// How long the event loop may sleep with nothing coming: until a
    /// tick put off by `TICK` is due, else auto-tiling's or the safety
    /// net's (`auto_tiling`).
    pub fn loop_timeout(&self) -> std::time::Duration {
        match self.last_tick.filter(|_| self.tick_owed) {
            Some(last) => (last + TICK).saturating_duration_since(std::time::Instant::now()).max(std::time::Duration::from_millis(1)),
            None => self.auto_loop_timeout(),
        }
    }

    /// Called once per loop iteration: drop dead windows and tell
    /// subscribers (Deskbar) when the window list changed.
    pub fn tick(&mut self) {
        self.check_previous_panels();
        self.check_bundle_drag();
        // (A paint since the last turn may have begun a wait to show.)
        self.arm_waits_begun();
        let t = std::time::Instant::now();
        if self.last_tick.is_some_and(|last| t.duration_since(last) < TICK) {
            // Owed: the loop wakes for it when it's due (`loop_timeout`).
            self.tick_owed = true;
            return;
        }
        self.last_tick = Some(t);
        self.tick_owed = false;
        self.parked.0.borrow_mut().retain(|w| w.alive());
        if self.captures.ended() {
            self.forget_ended_captures();
        }
        if std::mem::take(&mut self.sight_changed) {
            self.tell_sight();
        }
        self.sync_groups();
        crate::render::part("tick: groups", t);
        let t = std::time::Instant::now();
        self.auto_tick();
        crate::render::part("tick: auto-tiling", t);
        let t = std::time::Instant::now();
        self.sync_held_sides();
        self.keep_children_above();
        self.focus_tick();
        self.note_recent();
        crate::render::part("tick: sides, children, focus", t);
        let t = std::time::Instant::now();
        // Another display active (a window there focused, a press there):
        // "this workspace" is another, for apps opening windows.
        let active = self.active_output().map(|o| o.name());
        if active != self.told_active {
            self.told_active = active;
            self.tell_workspaces();
        }
        let mut maps = self.begin_maps();
        let infos = self.collect_window_infos(&mut maps);
        crate::render::part("tick: window infos", t);
        for (name, took) in crate::render::take_parts() {
            self.timings.add(name, took);
        }
        let changed = infos != self.last_window_infos;
        self.sync_bundles(&infos, changed);
        self.sync_app_icons();
        if changed {
            self.overview_names_changed();
            self.backend_data.wake(None);
            crate::twitcher::prewarm(infos.iter().map(|i| i.app_id.as_str()));
            self.sync_toplevel_handles(&infos);
            self.last_window_infos = infos.clone();
            self.ipc.broadcast(Event::WindowsChanged { windows: infos });
        }
        self.keyboard_capture_tell();
        self.finish_maps(maps);
        self.sight_tick();
    }

    // ---- workspaces ----------------------------------------------------

    /// The workspace `output` shows (each display has its own).
    pub fn showing(&self, output: &Output) -> u32 {
        // In Rescue, every display its workspace of nothing.
        if let Some(r) = &self.rescue {
            return r.workspace;
        }
        let last = self.settings.workspace_count.max(1) - 1;
        self.showing_raw(output).min(last)
    }

    /// As kept (one past the last, just after fewer were asked for).
    fn showing_raw(&self, output: &Output) -> u32 {
        let every = || self.showing.get(crate::layout::EVERY).copied();
        self.showing.get(&display_key(output)).copied().or_else(every).unwrap_or(0)
    }

    /// The workspace the display with connector `name` shows.
    pub fn showing_named(&self, name: &str) -> u32 {
        self.space.outputs().find(|o| o.name() == name).map_or(0, |o| self.showing(o))
    }

    /// The workspace the active display shows: the one shortcuts switch
    /// from, and windows opened from the keyboard land on.
    pub fn workspace(&self) -> u32 {
        self.active_output().map_or(0, |o| self.showing(&o))
    }

    /// The workspace `w` is on: while it shows, the one its display
    /// shows; else the one it was left on.
    pub fn workspace_of(&self, w: &WindowElement) -> u32 {
        let display = || self.display_of(w).map_or(0, |o| self.showing(&o));
        if self.space.element_location(w).is_some() {
            return display();
        }
        w.meta().workspace.get().unwrap_or_else(display)
    }

    /// `w` is on the workspace its display shows (if hidden, there).
    pub fn shows(&self, w: &WindowElement) -> bool {
        self.space.element_location(w).is_some() || self.display_of(w).is_some_and(|o| w.meta().workspace.get().is_none_or(|ws| ws == self.showing(&o)))
    }

    /// The display `w` shows on (`shows`), if it does.
    pub(crate) fn shown_on(&self, w: &WindowElement) -> Option<Output> {
        let here = |o: &Output| self.space.element_location(w).is_some() || w.meta().workspace.get().is_none_or(|ws| ws == self.showing(o));
        self.display_of(w).filter(here)
    }

    /// Each display's workspace showing, and which is the active one, as
    /// the IPC tells it.
    pub fn display_workspaces(&self) -> Vec<olo_protocol::DisplayWorkspace> {
        let active = self.active_output();
        self.space.outputs().map(|o| olo_protocol::DisplayWorkspace { output: o.name(), current: self.showing(o), active: active.as_ref() == Some(o) }).collect()
    }

    /// The number display `output` goes by ("D1"), with more than one.
    pub fn display_number(&self, output: &str) -> Option<i32> {
        olo_protocol::display_number(&self.output_infos(), output)
    }

    pub(crate) fn park(&mut self, window: &WindowElement) {
        // A move or resize of it in hand is over: what it held goes now
        // (`put_down`), and its grab, holding the press till it's let go,
        // does nothing more, whether or not the window is back by then
        // (`grabs.rs`, `put_away`). (Not the grab itself: this can run
        // inside the pointer's own dispatch.)
        window.meta().parkings.set(window.meta().parkings.get() + 1);
        self.put_down(window);
        // (On its way somewhere: there, before where it is is kept.)
        self.glide_finish(window);
        if self.space.element_location(window).is_some() {
            // The workspace its display shows, which it is on.
            window.meta().workspace.set(Some(self.workspace_of(window)));
            *window.meta().parked_on.borrow_mut() = self.window_output(window).map(|o| o.name());
        }
        if let Some(loc) = self.space.element_location(window) {
            window.meta().saved_location.set(loc);
        }
        window.set_activate(false);
        // Back in its group, it decides again whether it waits to show
        // (`Decoration::fronted`): what it last drew may be another size
        // by then, or old (code review, 2026-12-19, FIX 3's finding 8).
        if window.decorated() {
            let mut d = window.decoration();
            d.fronted = false;
            d.fronting = None;
            d.showing_meanwhile = None;
            d.shown_front = false;
        }
        // Back, it is whatever Focus makes it then.
        window.meta().focus_on.set(None);
        window.meta().focus_display.set(None);
        window.meta().covered.set(false);
        *window.meta().left_among.borrow_mut() = self.display_frames();
        self.space.unmap_elem(window);
        self.parked.0.borrow_mut().push(window.clone());
        // Nobody sees it draw now: a round of sizes waits for it no more,
        // the one on its way or the next (`round_skips`, `round_send`).
        self.round_skips(window);
        self.sight_changed = true;
        self.repoint_soon();
    }

    pub fn display_frames(&self) -> Vec<(String, Rectangle<i32, Logical>)> {
        self.space.outputs().filter_map(|o| Some((o.name(), self.space.output_geometry(o)?))).collect()
    }

    fn unhide_stack(&mut self, window: &WindowElement) {
        let Some(ids) = self.bundles.unhide(window.id()) else { return };
        // Keep the parking order. A window moved to another workspace
        // while hidden stays there, even before the next group sync.
        let others: Vec<_> = self.parked.0.borrow().iter().filter(|w| *w != window && ids.contains(&w.id()) && self.shows(w) && self.display_of(w) == self.display_of(window)).cloned().collect();
        for w in others {
            self.unpark_one(&w);
        }
    }

    pub(crate) fn unpark(&mut self, window: &WindowElement) {
        if self.twitch.is_none() {
            self.unhide_stack(window);
        }
        self.unpark_one(window);
    }

    fn unpark_one(&mut self, window: &WindowElement) {
        let ws = self.workspace_of(window);
        self.parked.0.borrow_mut().retain(|w| w != window);
        window.meta().minimized.set(false);
        window.meta().hidden_for_desktop.set(None);
        window.meta().workspace.set(Some(ws));
        let mut loc = window.meta().saved_location.get();
        let (left, now) = (window.meta().left_among.borrow().clone(), self.display_frames());
        let changed = left != now;
        if changed {
            // Its display moved while it was away (as the windows on it
            // did, `fixup_positions`): along with it.
            let delta = self.display_moved(Rectangle::new(loc, window.geometry().size), &left);
            loc += delta;
            crate::shell::tiling::shift_remembered(window, delta);
        }
        let home = self.display_of(window);
        self.space.map_element(window.clone(), loc, false);
        self.sight_changed = true;
        self.repoint_soon();
        self.welcome_back(window, changed);
        if window.meta().refit_on_map.replace(false) {
            self.refit(window);
        }
        // Back on the display it was parked on, whatever its frame says: a
        // frame left out of reach of it meanwhile (an Undo putting it back
        // where it was before the displays changed, and they changed again)
        // showed it on another display, whose workspace it isn't on, and
        // it stayed there when its own switched back (wm-fuzz, Twitcher).
        if let Some(d) = home
            && self.window_output(window).as_ref() != Some(&d)
            && let (Some(area), Some(geo), Some(at)) = (self.usable_area(&d), self.space.element_geometry(window), self.space.element_location(window))
        {
            let x = geo.loc.x.clamp(area.loc.x, (area.loc.x + area.size.w - geo.size.w).max(area.loc.x));
            let y = geo.loc.y.clamp(area.loc.y, (area.loc.y + area.size.h - geo.size.h).max(area.loc.y));
            self.space.relocate_element(window, at + (Point::from((x, y)) - geo.loc));
            info!(window = window.id(), display = d.name(), "back on its own display");
        }
        // Out of the group it joined when it last arrived, untouched: its
        // own frame again (unless it joins one here too).
        // (Others of its group coming back here too, a workspace being
        // switched to, count: they are put back one by one.)
        let (key, display) = (self.group_key(window), self.display_of(window));
        let mate = |o: &WindowElement| o != window && key.is_some() && self.group_key(o) == key && self.display_of(o) == display;
        let alone = !self.space.elements().any(mate) && !self.parked.0.borrow().iter().any(|o| mate(o) && self.shows(o) && !o.meta().minimized.get());
        if let Some(j) = window.meta().joined.get()
            && alone
            && j.untouched(self.space.element_geometry(window), Self::arrangement_of(window))
        {
            window.meta().joined.set(None);
            self.set_frame(window, j.own, false);
            Self::rearrange(window, j.own_arrangement);
        }
        window.meta().arrived.set(self.space.element_geometry(window));
    }

    /// `window` on every workspace of its display, or (`on` false) on
    /// the one showing only (BeOS's `B_ALL_WORKSPACES`, i3's sticky): it
    /// floats meanwhile, and its tile, if it had one, closes up.
    pub fn set_all_workspaces(&mut self, window: &WindowElement, on: bool) {
        if window.meta().all_workspaces.get() == on {
            return;
        }
        let was = self.floats(window);
        window.meta().all_workspaces.set(on);
        // Out of its tile as Float Window takes one out: its own frame, or
        // two thirds of the room in the middle.
        self.set_floating_from(window, Self::float_override(window), was);
        if on {
            // (Out of the scratchpad: shown everywhere, it isn't hidden.)
            window.meta().scratch.set(false);
            if let Some(o) = self.window_output(window) {
                window.meta().workspace.set(Some(self.showing(&o)));
            }
        }
        info!(window = window.id(), on, "on all workspaces");
        self.auto.changed();
        self.auto_tick();
        // (Its window info says so at the next tick.)
        self.backend_data.wake(None);
    }

    /// `window` into the scratchpad: floating, hidden, until `scratchpad`
    /// shows it; or, in it already, out of it, staying where it is
    /// (i3's and sway's `move scratchpad`).
    pub fn toggle_scratch(&mut self, window: &WindowElement) {
        if window.meta().scratch.get() {
            window.meta().scratch.set(false);
            info!(window = window.id(), "out of the scratchpad");
            // (Its window info says so at the next tick.)
            self.backend_data.wake(None);
            return;
        }
        // (Out of full screen first, as i3's: hidden and brought back over
        // a workspace, it floats at its own size.)
        self.leave_fullscreen(window);
        window.meta().scratch.set(true);
        window.meta().all_workspaces.set(false);
        self.set_floating(window, Some(true));
        info!(window = window.id(), "into the scratchpad");
        self.minimize(window);
    }

    /// The scratchpad (`scratchpad`, i3's `scratchpad show`): a window of
    /// it showing on the active display hides again if it has the
    /// keyboard, else takes it; else the next one hidden (round, in the
    /// order they were put away) comes over the active display's
    /// workspace, centred, with the keyboard. Whether anything changed.
    pub fn show_scratchpad(&mut self) -> bool {
        let Some(o) = self.active_output() else { return false };
        let shown = self.space.elements().rev().find(|w| w.meta().scratch.get() && self.window_output(w).as_ref() == Some(&o)).cloned();
        if let Some(w) = shown {
            if self.focused_window().as_ref() == Some(&w) {
                self.minimize(&w);
            } else {
                self.focus_window(&w);
            }
            return true;
        }
        let next = self.parked.0.borrow().iter().find(|w| w.meta().scratch.get() && w.meta().minimized.get()).cloned();
        let Some(w) = next else { return false };
        // Here: the workspace this display shows, centred on it, at its own
        // size, or two thirds of the room if it filled it (a tile put away:
        // hidden, it hasn't drawn the size Float Window asked of it yet).
        w.meta().workspace.set(Some(self.showing(&o)));
        *w.meta().parked_on.borrow_mut() = Some(o.name());
        self.unpark(&w);
        if let Some(from) = self.window_output(&w)
            && from != o
        {
            self.move_to_output(&w, &from, &o, false);
        }
        let size = match (self.tile_area(&o), self.space.element_geometry(&w)) {
            (Some(area), Some(geo)) if geo.size.w * 10 >= area.size.w * 9 && geo.size.h * 10 >= area.size.h * 9 => {
                let min = self.min_frame(&w);
                Some(smithay::utils::Size::from(((area.size.w * 2 / 3).max(min.w), (area.size.h * 2 / 3).max(min.h))))
            }
            _ => None,
        };
        self.center_window_at(&w, size);
        self.focus_window(&w);
        info!(window = w.id(), output = o.name(), "the scratchpad shown");
        true
    }

    /// A new window (not one coming back where it was) of an app with a
    /// workspace of its own (`TilingSettings::app_workspaces`): there, on
    /// the display it opened on, without that display going there (i3's
    /// `assign`). Not a dialog or an alert, which stay with their window.
    pub fn place_on_app_workspace(&mut self, surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) {
        let Some(w) = self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned() else { return };
        let Some(ws) = self.settings.tiling.app_workspace(&w.app_id()) else { return };
        if crate::shell::groups::placed_as_dialog(&w) {
            return;
        }
        let Some(o) = self.window_output(&w) else { return };
        let ws = ws.min(self.settings.workspace_count.max(1) - 1);
        if self.showing(&o) == ws {
            return;
        }
        info!(window = w.id(), app = w.app_id(), workspace = ws, "on its app's workspace");
        self.move_to_workspace(&w, ws);
    }

    /// A new window (not one coming back where it was) of an app whose
    /// windows are pinned (`TilingSettings::app_pins`, the window menu's
    /// Pin ▸): to its place, on the display and workspace it opened on.
    /// A part of the display: tiled there now where windows aren't
    /// auto-tiled; where they are, once it's a tile (`AutoTiler::pins`,
    /// taken up by the next laying out), as is Main. Not a dialog or an
    /// alert, which stay with their window.
    pub fn place_by_app_pin(&mut self, surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) {
        let Some(w) = self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned() else { return };
        let Some(pin) = self.settings.tiling.app_pin(&w.app_id()) else { return };
        if crate::shell::groups::placed_as_dialog(&w) {
            return;
        }
        let auto = self.display_of(&w).or_else(|| self.window_output(&w)).is_some_and(|o| self.auto_on(&o, self.workspace_of(&w)));
        info!(window = w.id(), app = w.app_id(), ?pin, auto, "pinned by its app");
        match pin {
            olo_protocol::Pin::Part(tile) if !auto => self.tile_window(&w, tile),
            _ => self.pin_when_tiled(&w, pin),
        }
    }

    pub(crate) fn minimize_stack(&mut self, mates: &[WindowElement]) {
        // Park bottom first to keep their stacking order.
        let windows: Vec<_> = self.space.elements().filter(|w| mates.contains(w)).cloned().collect();
        self.minimize_mapped(&windows);
    }

    pub fn minimize(&mut self, window: &WindowElement) {
        if self.space.element_location(window).is_some() {
            self.minimize_mapped(std::slice::from_ref(window));
        }
    }

    /// Parks mapped windows in stacking order, then hands off their keyboard focus once.
    pub(crate) fn minimize_mapped(&mut self, windows: &[WindowElement]) {
        if self.park_minimized(windows) {
            self.focus_topmost();
        }
    }

    /// Returns whether the caller needs to choose a new keyboard focus.
    pub(crate) fn park_minimized(&mut self, windows: &[WindowElement]) -> bool {
        let focus = self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus());
        let had_focus = match &focus {
            Some(KeyboardFocusTarget::Popup(popup)) => find_popup_root_surface(popup).is_ok_and(|root| windows.iter().any(|w| w.wl_surface().as_deref() == Some(&root))),
            Some(focus) => windows.iter().any(|w| focus.is_of(w)),
            None => false,
        };
        for window in windows {
            self.park(window);
            window.meta().minimized.set(true);
        }
        if had_focus && matches!(focus, Some(KeyboardFocusTarget::Popup(_))) {
            self.put_away_menus_for(None);
        }
        had_focus
    }

    /// A program opened in Rescue can bring its own windows forward.
    /// Windows from the regular desktop stay on their workspaces.
    pub(crate) fn can_restore(&self, window: &WindowElement) -> bool {
        self.rescue.as_ref().is_none_or(|rescue| self.workspace_of(window) == rescue.workspace)
    }

    pub fn restore(&mut self, window: &WindowElement) {
        if self.twitch.is_none() && self.can_restore(window) {
            self.expose_bundle_window(window);
        }
        self.restore_visible_tab(window);
    }

    /// Overview and Deskbar pick the visible frame. If it shows a bundle,
    /// leave the keyboard on its panel and the client behind it.
    pub(crate) fn restore_visible_tab(&mut self, window: &WindowElement) {
        if self.restore_without_focus(window) {
            self.focus_window(window);
        }
    }

    /// Show Desktop restores the whole stack before returning the keyboard.
    pub(crate) fn restore_without_focus(&mut self, window: &WindowElement) -> bool {
        if !self.can_restore(window) {
            return false;
        }
        self.overview_interrupted();
        // Switching displays or workspaces here must leave the keyboard
        // free for the caller's choice of window.
        if !self.shows(window)
            && let Some(o) = self.display_of(window)
        {
            self.switch_workspace_quietly(&o, self.workspace_of(window));
        }
        if self.parked.0.borrow().contains(window) {
            self.unpark(window);
            // The group may have moved while this tab was minimized.
            if self.groupable(window) && self.group_key(window).is_some() {
                self.sync_groups();
            }
        }
        true
    }

    /// An app's windows brought forward together (Deskbar's row, as BeOS's
    /// roster activates an app; ⌘Tab's own is `twitch_show`): those on the
    /// chosen one's workspace, and those on the workspace each other
    /// display shows, raised in their order without the keyboard,
    /// minimized ones there shown again, and the chosen one restored last,
    /// in front, with the keyboard. Only the chosen one's display changes
    /// workspace; a window on a workspace another display isn't showing
    /// stays there. Chosen: never a picture in picture
    /// where there is another, nor a tab behind its group's front; the one
    /// used last; where none has been since app_server started (`recent`
    /// is kept only while it runs), the one in front. (Each was restored
    /// in turn, by when it was used: after a reload a group's background
    /// tab came out in front of the tab that was and took the typing, and
    /// every window had the keyboard for a moment; the second
    /// investigator's finding, 2026-11-24.)
    pub fn activate_app(&mut self, windows: &[WindowElement]) -> bool {
        // (Ranked before anything moves: the last is the one chosen.)
        let stack: Vec<u64> = self.space.elements().map(|w| w.id()).collect();
        let mut ranked: Vec<_> = windows
            .iter()
            .filter(|w| self.can_restore(w))
            .map(|w| ((!w.meta().pip.get(), !w.decoration().behind, std::cmp::Reverse(self.recency(w.id())), stack.iter().position(|id| *id == w.id())), w.clone()))
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0));
        // Parking can change which tab was last visible. When the app
        // comes back as a whole, give its selected document the keyboard.
        if let Some((_, w)) = ranked.last()
            && let Some(id) = self.bundles.hidden_selection(w.id())
            && let Some(index) = ranked.iter().position(|(_, w)| w.id() == id)
        {
            let last = ranked.len() - 1;
            ranked.swap(index, last);
        }
        let Some((_, front)) = ranked.pop() else { return false };
        if !self.shows(&front)
            && let Some(o) = self.display_of(&front)
        {
            self.switch_workspace_quietly(&o, self.workspace_of(&front));
        }
        // Each display shows a workspace of its own. On the chosen one's
        // display the rest are those on its workspace, just gone to; on
        // any other, those on the workspace that display shows, which
        // stays as it is.
        let (ws, display) = (self.workspace_of(&front), self.display_of(&front));
        let others: Vec<WindowElement> = ranked.into_iter().map(|(_, w)| w).filter(|w| if self.display_of(w) == display { self.workspace_of(w) == ws } else { self.shows(w) }).collect();
        for w in &others {
            if self.parked.0.borrow().contains(w) {
                self.unpark(w);
            }
            if self.space.element_location(w).is_some() {
                self.space.raise_element(w, false);
            }
        }
        // In a mixed group this app can be inside the bundle while
        // another app has an exposed tab in front. Open the panel before
        // giving it the keyboard. A hidden group must first rejoin.
        if self.bundles.of(front.id()).is_some_and(|bundle| bundle.contains(front.id())) {
            self.overview_interrupted();
            if self.parked.0.borrow().contains(&front) {
                self.unpark(&front);
            }
            // Hide Group can follow ActivateAll before the next turn.
            // Restore the stack even when its panel was already selected.
            if !self.groups.has(&front) {
                self.sync_groups();
            }
            if self.bundles.of(front.id()).is_some_and(|bundle| matches!(bundle.target(), crate::shell::bundles::Target::Window(_))) {
                return self.open_bundle(&front).is_ok();
            }
        }
        self.restore_visible_tab(&front);
        true
    }

    pub fn focus_topmost(&mut self) {
        // (Not picture in picture, over everything but never handed the
        // keyboard, nor a window of an act not raised yet or of one
        // superseded, not placed yet: `passed_over`.)
        let front = self.space.elements().rev().find(|w| self.can_return_keyboard_to(w)).cloned();
        match front {
            Some(front) => self.focus_window(&front),
            None => {
                // A dialog can close before its new window has a first
                // buffer. Wait for the window to draw before typing in it.
                if let Some(w) = self.space.elements().rev().find(|w| {
                    !w.meta().placed.get() && !w.meta().taken_off.get() && !w.meta().pip.get() && crate::shell::live(w) && !self.passed_over(w)
                }) {
                    w.meta().focus_when_drawn.set(Some(FocusWhenDrawn::Vacant));
                }
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, None, serial);
                }
            }
        }
    }

    /// Focuses the live mapped window owning `parent` when a child dialog or
    /// sheet closes (`SHEET-FOCUS`, 1a0564), falling back to [`Self::focus_topmost`]
    /// if the parent is absent, parked, no longer live, or passed over
    /// for the keyboard (`passed_over`: a window of an act not raised
    /// yet, or a superseded one's not placed yet).
    pub fn focus_parent_or_topmost(&mut self, parent: Option<&crate::focus::WlSurface>) {
        let owner = parent.and_then(|parent| self.space.elements().find(|w| w.wl_surface().as_deref() == Some(parent) && self.can_return_keyboard_to(w)).cloned());
        if let Some(owner) = owner {
            self.focus_window(&owner);
            return;
        }
        self.focus_topmost();
    }

    /// Which display a new window of `client` goes on (the one under this
    /// point): its focused window's, if it has the focus (a window opened
    /// from the keyboard, e.g. Quick Look, belongs with the one it came
    /// from, not with a pointer that may be on another display), else the
    /// active display's (`active_output`), as apps are told it
    /// (`tell_workspaces`): under the pointer if it is there, else in its
    /// middle. (Not the pointer's display for that: with the keyboard in a
    /// window on another one, Tracker, asked from there for a folder it
    /// shows here, would open another window for it, here.)
    pub fn new_window_near(&self, client: Option<smithay::reexports::wayland_server::backend::ClientId>) -> Point<f64, Logical> {
        let pointer = self.pointer.current_location();
        // Pressed on another display than the focused window's since
        // (Deskbar's menu there, its desktop): a window opened from there
        // opens there, its own app's too.
        let pressed_elsewhere = self.pressed_display.as_ref().is_some_and(|p| self.focused_window().and_then(|w| self.window_output(&w)).is_some_and(|o| o.name() != *p));
        if !pressed_elsewhere
            && let (Some(client), Some(w)) = (client, self.focused_window())
            && w.wl_surface().and_then(|s| s.client()).map(|c| c.id()) == Some(client)
            && let Some(geo) = self.space.element_geometry(&w)
        {
            return (geo.loc + geo.size.downscale(2).to_point()).to_f64();
        }
        match self.active_output().and_then(|o| self.space.output_geometry(&o)) {
            Some(g) if !g.to_f64().contains(pointer) => (g.loc + g.size.downscale(2).to_point()).to_f64(),
            _ => pointer,
        }
    }

    /// The window with keyboard focus.
    pub fn focused_window(&self) -> Option<WindowElement> {
        let focus = self.seat.get_keyboard()?.current_focus()?;
        let surface = focus.wl_surface()?.into_owned();
        self.space.elements().find(|w| w.wl_surface().is_some_and(|s| *s == surface)).cloned()
    }

    /// Whether `window` has the keyboard: the window itself, or its frame
    /// for a window in a group of tabs. False while a menu has the
    /// keyboard, the window's own menu too. (Never asked from
    /// `focus_changed`: the keyboard is locked while that runs, and it is
    /// told where the keyboard went, `KeyboardFocusTarget::is_of`.)
    pub fn has_keyboard(&self, window: &WindowElement) -> bool {
        self.seat.get_keyboard().and_then(|k| k.current_focus()).is_some_and(|focus| focus.is_of(window))
    }

    /// Windows on the workspaces showing (each display's), front first,
    /// minimized ones last.
    fn workspace_windows(&self) -> Vec<WindowElement> {
        let mut v: Vec<WindowElement> = self.space.elements().rev().cloned().collect();
        v.extend(self.parked.0.borrow().iter().rev().filter(|w| w.meta().minimized.get() && self.shows(w)).cloned());
        v
    }

    /// Keep `recent` up to date: the focused window first (but not the
    /// ones Twitcher passes over while switching).
    pub(crate) fn note_recent(&mut self) {
        if self.twitch.is_some() {
            return;
        }
        let Some(id) = self.focused_window().map(|w| w.id()) else { return };
        if self.recent.first() != Some(&id) {
            // Another window has the keyboard: the display pressed on
            // before is no longer the active one for it.
            self.pressed_display = None;
            self.recent.retain(|r| *r != id);
            self.recent.insert(0, id);
            // (A column of a Scrolling tree: the strip scrolls to it.)
            if self.auto_scrolls(id) {
                self.auto.changed();
            }
            let alive: Vec<u64> = self.recent.iter().copied().filter(|r| self.window_by_id(*r).is_some()).collect();
            self.recent = alive;
        }
    }

    /// How recently window `id` had the focus (0: most), never-focused
    /// ones after all the others.
    pub(crate) fn recency(&self, id: u64) -> usize {
        self.recent.iter().position(|r| *r == id).unwrap_or(usize::MAX)
    }

    /// Windows on workspace `ws` of any display, those showing first
    /// (front first), then those away, minimized ones last.
    fn windows_on_workspace(&self, ws: u32) -> Vec<WindowElement> {
        let mut v: Vec<WindowElement> = self.space.elements().rev().filter(|w| self.workspace_of(w) == ws).cloned().collect();
        let parked = self.parked.0.borrow();
        let on = |w: &&WindowElement| self.workspace_of(w) == ws;
        v.extend(parked.iter().rev().filter(on).filter(|w| !w.meta().minimized.get()).cloned());
        v.extend(parked.iter().rev().filter(on).filter(|w| w.meta().minimized.get()).cloned());
        v
    }

    /// The displays Twitcher groups windows by, as they stand left to
    /// right (then top to bottom), each with its name and the number it
    /// goes by ("D1 Studio Display"): each display has its own
    /// workspaces, as each Deskbar lists only its own display's. None
    /// with only one.
    fn twitch_displays(&self) -> Vec<(Output, String)> {
        let mut outputs: Vec<Output> = self.space.outputs().cloned().collect();
        if outputs.len() < 2 {
            return Vec::new();
        }
        outputs.sort_by_key(|o| self.space.output_geometry(o).map(|g| (g.loc.x, g.loc.y)).unwrap_or_default());
        let infos = self.output_infos();
        outputs
            .into_iter()
            .map(|o| {
                let info = infos.iter().find(|i| i.name == o.name());
                let name = info.map_or_else(|| o.name(), |i| i.display_name());
                let name = match olo_protocol::display_number(&infos, &o.name()) {
                    Some(n) => format!("{} {name}", olo_protocol::display_label(n)),
                    None => name,
                };
                (o, name)
            })
            .collect()
    }

    /// Twitcher's rows: for each workspace number with any (`all`, else
    /// just those showing), its apps (one window each, the one used
    /// last) or, for ⌘\`, the focused app's windows, the most recently
    /// used first.
    /// Grouped by display
    /// (`twitch_displays`), each display's come together, in display
    /// order, and an app is there once for each display it has windows on;
    /// then also which displays have any, and each window's among them.
    fn twitch_rows(&self, apps: bool, all: bool) -> TwitchRows {
        let app = self.focused_window().map(|w| w.app_id());
        let displays = self.twitch_displays();
        let column = |w: &WindowElement| {
            let o = self.display_of(w);
            displays.iter().position(|(d, _)| Some(d) == o.as_ref()).unwrap_or(0)
        };
        let count = self.settings.workspace_count.max(1);
        let showing: Vec<WindowElement> = if all { Vec::new() } else { self.workspace_windows() };
        let (mut rows, mut on) = (Vec::new(), HashMap::new());
        for ws in 0..count {
            let windows: Vec<WindowElement> = if all { self.windows_on_workspace(ws) } else { showing.iter().filter(|w| self.workspace_of(w) == ws).cloned().collect() };
            let mut windows: Vec<(usize, WindowElement)> = windows.into_iter().map(|w| (column(&w), w)).collect();
            // (An app's picture in picture after its other windows: it is
            // kept over everything, so it came first among them where none
            // had been used yet, and ⌘Tab gave it the keyboard.)
            windows.sort_by_key(|(c, w)| (*c, w.meta().pip.get(), self.recency(w.id())));
            let mut seen = Vec::new();
            let mut ids = Vec::new();
            for (c, w) in windows {
                let a = w.app_id();
                let wanted = if apps { !seen.contains(&(c, a.clone())) } else { Some(&a) == app.as_ref() };
                if wanted {
                    seen.push((c, a));
                    on.insert(w.id(), c);
                    ids.push(w.id());
                }
            }
            if !ids.is_empty() {
                rows.push((ws, ids));
            }
        }
        // Only the displays with any, still in order.
        let used: Vec<usize> = (0..displays.len()).filter(|d| on.values().any(|c| c == d)).collect();
        for c in on.values_mut() {
            *c = used.iter().position(|u| u == c).unwrap_or(0);
        }
        let displays = used.iter().map(|&d| crate::twitcher::Display { output: displays[d].0.name(), name: displays[d].1.clone() }).collect();
        (rows, displays, on)
    }

    /// ⌘Tab (`apps` and `all`) or ⌥Tab (`apps`, this workspace's), or
    /// ⌘\` (`all`): bring the next app, or the focused app's next window,
    /// to the front, on whichever workspace it is, the most recently used
    /// first. The order is fixed while the key is held, so repeated
    /// presses walk it; the arrows move about the rows (`twitch_move`).
    pub fn twitch_step(&mut self, apps: bool, all: bool, back: bool) {
        if self.twitch.as_ref().is_none_or(|t| (t.apps, t.all) != (apps, all)) {
            let (rows, displays, on) = self.twitch_rows(apps, all);
            let mut order: Vec<(usize, usize)> = rows.iter().enumerate().flat_map(|(r, row)| (0..row.1.len()).map(move |i| (r, i))).collect();
            if order.len() < 2 {
                return;
            }
            order.sort_by_key(|&(r, i)| self.recency(rows[r].1[i]));
            // Start on the focused window's cell, so the first press moves
            // to the one used before it; with none, on the last, so it
            // moves to the first.
            let focus = self.focused_window().or_else(|| self.focused_bundle());
            let focused = focus.as_ref().map(|w| (w.id(), w.app_id()));
            let start = order
                .iter()
                .position(|&(r, i)| {
                    let id = rows[r].1[i];
                    self.window_by_id(id).is_some_and(|w| self.shows(&w) && focused.as_ref().is_some_and(|(fid, fapp)| id == *fid || (apps && w.app_id() == *fapp)))
                })
                .unwrap_or(order.len() - 1);
            let (row, index) = order[start];
            let stack: Vec<WindowElement> = self.space.elements().cloned().collect();
            let home: Vec<(Output, u32)> = self.space.outputs().map(|o| (o.clone(), self.showing(o))).collect();
            let stacks = home.iter().map(|(o, ws)| ((o.name(), *ws), stack.clone())).collect();
            // A stationary swipe gets no more motion before the lift.
            // Take it now so it cannot change workspaces after Down.
            self.swipe_gives_way();
            // (The guide its shortcut put up goes as the switcher opens.
            // It would go with the keyboard, but a choice that is a tab
            // of a group leaves the keyboard where it is.)
            self.snap_put_away();
            self.twitch = Some(Twitch { apps, all, rows, displays, on, order, row, index, home, focus, stacks, unhidden: None });
        }
        let Some(t) = self.twitch.as_mut() else { return };
        let n = t.order.len();
        let at = t.order.iter().position(|&c| c == (t.row, t.index)).unwrap_or(0);
        (t.row, t.index) = t.order[if back { (at + n - 1) % n } else { (at + 1) % n }];
        self.twitch_show();
    }

    /// Left and Right stay in the row. Up and Down change workspaces,
    /// preferring a window on the same display. Down on the bottom
    /// row opens App Overview only when switching between apps.
    pub fn twitch_move(&mut self, dx: i32, dy: i32) {
        let Some(t) = self.twitch.as_mut() else { return };
        if dy != 0 {
            let row = (t.row as i32 + dy).clamp(0, t.rows.len() as i32 - 1) as usize;
            if row == t.row {
                let chosen = (dy > 0 && t.apps).then(|| t.rows[t.row].1[t.index]);
                let preview = t.unhidden.as_ref().map(|(w, _)| w.id());
                if let Some(w) = chosen.and_then(|id| self.window_by_id(id)).filter(|w| w.alive()) {
                    self.twitch_app_overview(w.app_id(), preview);
                }
                return;
            }
            let on = |id: &u64| t.on.get(id).copied().unwrap_or(0);
            let here = on(&t.rows[t.row].1[t.index]);
            (t.row, t.index) = (row, t.rows[row].1.iter().position(|id| on(id) == here).unwrap_or(0));
        } else {
            let n = t.rows[t.row].1.len() as i32;
            t.index = (t.index as i32 + dx).rem_euclid(n) as usize;
        }
        self.twitch_show();
    }

    /// A letter typed with keyboard hints on: choose the cell it marks.
    pub fn twitch_pick(&mut self, c: char) {
        let Some((row, index)) = self.twitcher_entries().and_then(|s| s.find(c)) else { return };
        if let Some(t) = self.twitch.as_mut() {
            (t.row, t.index) = (row, index);
        }
        self.twitch_show();
        self.twitch_done();
    }

    /// Put the windows of the workspaces showing back as they were
    /// stacked when Twitcher first showed them, and hide again a
    /// minimized one shown.
    fn twitch_restack(&mut self) {
        let Some(t) = self.twitch.as_mut() else { return };
        let unhidden = t.unhidden.take();
        let showing: Vec<(String, u32)> = self.space.outputs().map(|o| (o.name(), self.showing(o))).collect();
        let Some(t) = self.twitch.as_ref() else { return };
        let stacks: Vec<Vec<WindowElement>> = t.stacks.iter().filter(|s| showing.contains(&s.0)).map(|s| s.1.clone()).collect();
        if let Some((u, slot)) = unhidden {
            self.minimize(&u);
            u.meta().hidden_for_desktop.set(slot);
        }
        for stack in &stacks {
            for s in stack {
                if self.space.element_location(s).is_some() {
                    self.space.raise_element(s, false);
                }
            }
        }
    }

    /// Bring the chosen window forward, on its workspace, with everything
    /// passed over back in its place.
    fn twitch_show(&mut self) {
        let Some(t) = self.twitch.as_ref() else { return };
        let (ws, id) = (t.rows[t.row].0, t.rows[t.row].1[t.index]);
        let Some(w) = self.window_by_id(id) else { return };
        self.twitch_restack();
        // Keep the choice in Twitcher. A preview mustn't give a bundled
        // client the keyboard or bring one window of a hidden stack back.
        if self.bundles.of(id).is_some_and(|b| b.contains(id) || b.target() == crate::shell::bundles::Target::Bundle || w.meta().minimized.get()) {
            crate::spotlight::end(false);
            return;
        }
        if !self.shows(&w)
            && let Some(o) = self.display_of(&w)
        {
            self.switch_workspace_on(&o, ws);
            let stack = self.space.elements().cloned().collect();
            let key = (o.name(), ws);
            if let Some(t) = self.twitch.as_mut().filter(|t| !t.stacks.iter().any(|s| s.0 == key)) {
                t.stacks.push((key, stack));
            }
            self.twitch_restack();
        }
        let was_hidden = w.meta().minimized.get();
        let slot = w.meta().hidden_for_desktop.get();
        // An app comes forward with all its windows here, in their order,
        // as BeOS's roster activates an app; the chosen one in front.
        let app = (self.twitch.as_ref().is_some_and(|t| t.apps)).then(|| w.app_id());
        let mates: Vec<WindowElement> = self.space.elements().filter(|x| app.as_ref().is_some_and(|a| x.app_id() == *a)).cloned().collect();
        for m in &mates {
            self.space.raise_element(m, false);
        }
        self.restore(&w);
        crate::spotlight::show(self.spotlit(&w, app.is_some()));
        if let Some(t) = self.twitch.as_mut() {
            t.unhidden = was_hidden.then_some((w, slot));
        }
    }

    /// What the spotlight keeps bright while `chosen` is chosen: its app's
    /// windows here (`app`) or it alone, and whatever they hold in front
    /// of them (dialogs, Quick Look).
    fn spotlit(&self, chosen: &WindowElement, app: bool) -> std::collections::HashSet<u64> {
        let windows: Vec<&WindowElement> = self.space.elements().collect();
        let mut bright: std::collections::HashSet<u64> = windows.iter().filter(|w| w.id() == chosen.id() || (app && w.app_id() == chosen.app_id())).map(|w| w.id()).collect();
        loop {
            let parents: Vec<_> = windows.iter().filter(|w| bright.contains(&w.id())).filter_map(|w| w.wl_surface()).collect();
            let children = windows.iter().filter(|w| !bright.contains(&w.id()) && w.0.toplevel().and_then(|t| t.parent()).is_some_and(|p| parents.iter().any(|s| **s == p)));
            let more: Vec<u64> = children.map(|w| w.id()).collect();
            if more.is_empty() {
                return bright;
            }
            bright.extend(more);
        }
    }

    /// What Twitcher shows.
    pub fn twitcher_entries(&self) -> Option<crate::twitcher::Shown> {
        let t = self.twitch.as_ref()?;
        let mut rows = Vec::new();
        for (ws, ids) in &t.rows {
            let entries: Vec<_> = ids
                .iter()
                .filter_map(|id| self.window_by_id(*id))
                .map(|w| crate::twitcher::Entry {
                    app_id: w.app_id(),
                    title: (!t.apps || crate::twitcher::named_by_window(&w.app_id())).then(|| w.window_label()).filter(|title| !title.trim().is_empty()),
                    mark: if t.apps { Default::default() } else { w.decoration().mark.clone() },
                    display: t.on.get(&w.id()).copied().unwrap_or(0),
                })
                .collect();
            if entries.len() != ids.len() {
                return None;
            }
            rows.push(crate::twitcher::Row { workspace: *ws, entries });
        }
        let (displays, letters) = (t.displays.clone(), self.settings.keyboard.hints);
        Some(crate::twitcher::Shown { rows, displays, row: t.row, index: t.index, letters })
    }

    /// The Twitcher cell under `pos` (global logical), in the copy of the
    /// panel on the display there.
    pub(crate) fn twitch_cell_at(&self, pos: Point<f64, Logical>) -> Option<(usize, usize)> {
        let shown = self.twitcher_entries()?;
        let output = self.space.output_under(pos).next()?;
        let geo = self.space.output_geometry(output)?;
        crate::twitcher::cell_at(&shown, (geo.size.w, geo.size.h), (pos.x - geo.loc.x as f64, pos.y - geo.loc.y as f64))
    }

    /// The pointer over a Twitcher cell while ⌘ (or ⌥) is held: that one
    /// is chosen, as ⇥ and the arrows choose.
    pub fn twitch_pointer(&mut self) {
        let Some(cell) = self.twitch_cell_at(self.pointer.current_location()) else { return };
        let Some(t) = self.twitch.as_mut() else { return };
        if (t.row, t.index) != cell {
            (t.row, t.index) = cell;
            self.twitch_show();
        }
    }

    /// A click while switching: on a cell, that one is chosen, as
    /// letting go of ⌘ chooses (and the release of that device's press
    /// goes nowhere; another device's goes where it would). True if it
    /// took the button.
    pub fn twitch_button(&mut self, device: &str, button: u32, pressed: bool) -> bool {
        if !pressed {
            let Some(i) = self.twitch_buttons.iter().position(|(by, b)| by == device && *b == button) else { return false };
            self.twitch_buttons.swap_remove(i);
            return true;
        }
        let Some(cell) = self.twitch.as_ref().and_then(|_| self.twitch_cell_at(self.pointer.current_location())) else { return false };
        if let Some(t) = self.twitch.as_mut() {
            (t.row, t.index) = cell;
        }
        self.twitch_show();
        self.twitch_done();
        self.twitch_buttons.push((device.to_owned(), button));
        true
    }

    /// The presses on Twitcher's cells that `gone` names are let go of
    /// with no release to take (`overlay_presses_gone`).
    pub(crate) fn twitch_presses_gone(&mut self, gone: &dyn Fn(&str, u32) -> bool) {
        self.twitch_buttons.retain(|(by, b)| !gone(by, *b));
    }

    /// ⌘ released: the chosen window stays in front, the rest where they
    /// were (`twitch_step` put each back as it passed it).
    pub fn twitch_done(&mut self) {
        if self.twitch.is_some() {
            self.chose_window_or_workspace();
        }
        if let Some(t) = self.twitch.take()
            && let Some(&id) = t.rows.get(t.row).and_then(|(_, ids)| ids.get(t.index))
            && self.bundles.of(id).is_some()
            && let Some(w) = self.window_by_id(id)
        {
            if self.focused_window().as_ref() == Some(&w) {
                // The preview already raised this exposed tab.
                self.expose_bundle_window(&w);
            } else {
                self.restore(&w);
            }
        }
        self.twitcher.forget();
        crate::spotlight::end(true);
    }

    /// Esc while switching: back to the workspace and window switching
    /// began on, everything as it was.
    pub fn twitch_cancel(&mut self) {
        let Some(home) = self.twitch.as_ref().map(|t| t.home.clone()) else { return };
        crate::spotlight::end(false);
        self.twitch_restack();
        let away: Vec<(Output, u32)> = home.into_iter().filter(|(o, ws)| self.space.output_geometry(o).is_some() && self.showing(o) != *ws).collect();
        for (o, ws) in &away {
            self.switch_workspace_on(o, *ws);
        }
        if !away.is_empty() {
            self.twitch_restack();
        }
        if let Some(f) = self.twitch.take().and_then(|t| t.focus).filter(|f| self.space.element_location(f).is_some()) {
            self.focus_window(&f);
        }
        self.twitcher.forget();
    }

    /// Start one of our programs in the session, without waiting for it.
    /// A test starts none: what it would have started is kept for it
    /// (`started_by_tests`), whatever is installed beside it or on PATH.
    pub fn spawn_program(&self, program: &str, args: &[&str]) {
        if cfg!(test) {
            STARTED.with_borrow_mut(|started| started.push(std::iter::once(program).chain(args.iter().copied()).collect::<Vec<_>>().join(" ")));
            return;
        }
        // Our programs are installed beside app_server; prefer those (so a
        // dev build starts dev apps), then PATH.
        let Some(path) = olo_xdg::find_program(program) else {
            warn!(program, "not installed");
            return;
        };
        let mut cmd = std::process::Command::new(path);
        cmd.args(args);
        // (Not on the kept core: the loop starting it is homed there, and
        // everything it starts would be too: Palette, Terminal, and every
        // shell and build in it, 2026-11-15.)
        crate::realtime::start_off_kept(&mut cmd);
        if let Some(socket) = &self.socket_name {
            cmd.env("WAYLAND_DISPLAY", socket);
        }
        match cmd.spawn() {
            // Reap it when it exits.
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(e) => warn!(program, %e, "could not start"),
        }
    }

    /// A program on PATH may live on a slow mount. Check it once on a
    /// worker and reuse the result when settings or Rescue change. Only the
    /// check that was started last says anything: one before it may have been
    /// of other commands.
    pub(crate) fn check_command_programs(&mut self) {
        use smithay::reexports::calloop::channel;
        self.command_checks += 1;
        let check = self.command_checks;
        if self.commands.is_empty() {
            return;
        }
        let rows = self.commands.clone();
        let (tx, rx) = channel::channel::<Vec<bool>>();
        if self
            .handle
            .insert_source(rx, move |event, _, state| {
                if let channel::Event::Msg(ready) = event
                    && state.command_checks == check
                {
                    state.runnable_commands = ready;
                    state.bind_shortcuts();
                }
            })
            .is_err()
        {
            warn!("could not listen for command shortcuts");
            return;
        }
        if let Err(e) = std::thread::Builder::new().name("check-commands".into()).spawn(move || {
            let _ = tx.send(rows.iter().map(|c| command_problem(c).is_none()).collect());
            #[cfg(test)]
            COMMANDS_CHECKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }) {
            warn!(%e, "could not check command shortcuts");
        }
    }

    /// Every shortcut bound to its keys: the profile's, the commands' and
    /// the apps'.
    pub(crate) fn bind_shortcuts(&mut self) {
        self.rebind_keys();
        self.chords_changed();
        self.keymap.set_chrome(olo_protocol::app_keys::chrome_keys(&self.settings.keyboard.profile));
    }

    /// The seat has another keymap: shortcuts go by what its keys type.
    pub(crate) fn read_letters(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let (letters, active) = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: read only, the state's own keymap, not kept.
            (crate::letters::layouts(unsafe { xkb.keymap() }), xkb.active_layout().0 as usize)
        });
        if let Some(letters) = self.keymap.set_letters(letters, active).cloned() {
            self.letters_changed(letters);
        }
    }

    /// The keyboard has another layout. A shortcut's keys are found by it,
    /// and which of two on the same keys has them can change with it.
    pub(crate) fn letters_changed(&mut self, letters: olo_protocol::letters::Letters) {
        if olo_protocol::letters::set_current(letters) {
            self.bind_shortcuts();
        }
    }

    /// Shortcuts from before they went by the letter wait for the layout
    /// they were recorded on, as long as xkb can't load it. Once the
    /// keyboard has it, they are named by it. Commands that are being saved
    /// are named once they are: the save may add one that keeps its keys from
    /// another. The layouts that came by then name them in the order they
    /// came, as they would have: of two commands that come to the same keys,
    /// the first has them.
    fn name_recorded(&mut self) {
        if self.rescue.is_some() {
            return;
        }
        let [layout, variant, _] = self.layout_in_use.clone();
        let on = (layout.as_str(), variant.as_str());
        let shortcuts = self.settings.keyboard.recorded_on.iter().flatten().any(|r| (r.layout.as_str(), r.variant.as_str()) == on);
        let commands = self.commands.iter().flat_map(|c| c.recorded_on.iter().flatten()).any(|r| (r.layout.as_str(), r.variant.as_str()) == on);
        // (One that came already waits with its letters.)
        let came = self.layouts_to_name.iter().any(|((l, v), _)| (l.as_str(), v.as_str()) == on);
        let mut named = shortcuts;
        if (shortcuts || commands && !came)
            && let Some(letters) = self.own_letters()
        {
            self.settings.keyboard.name_recorded(on, &letters);
            if !came {
                self.layouts_to_name.push(((layout, variant), letters));
            }
        }
        if !self.saving_commands && !self.layouts_to_name.is_empty() {
            let mut names = Vec::new();
            for ((layout, variant), letters) in std::mem::take(&mut self.layouts_to_name) {
                names.extend(name_commands(&mut self.commands, |l, v| (l == layout && v == variant).then(|| letters.clone())));
            }
            if !names.is_empty() {
                self.named_commands.extend(names.iter().cloned());
                self.name_saved_commands(names);
                named = true;
            }
        }
        if named {
            self.bind_shortcuts();
        }
    }

    /// What the keys of the person's own keyboard type, whoever's keymap the
    /// seat has.
    fn own_letters(&mut self) -> Option<olo_protocol::letters::Letters> {
        self.own_keymap();
        let keyboard = self.seat.get_keyboard().filter(|_| self.has_own_keymap())?;
        let letters = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: read only, the state's own keymap, not kept.
            crate::letters::layouts(unsafe { xkb.keymap() })
        });
        letters.into_iter().next()
    }

    /// Have a thread give the keys in `commands.json` the names they have
    /// here now: their layout may not be there at the next start. Nothing is
    /// written once app_server has another list ([`COMMANDS_LIST`]): one that
    /// a client saved has the names already, and they aren't for one that was
    /// in another program's file. A file that such a program has put there
    /// since stays as it is until it is read, and one that it took away stays
    /// away. Where there was none yet, the commands are an earlier version's,
    /// and go into it whole.
    fn name_saved_commands(&self, named: Vec<(KeysOn, String)>) {
        use std::sync::atomic::Ordering::SeqCst;
        // (No save is under way, so this is the number of those here.)
        let list = COMMANDS_LIST.load(SeqCst);
        let commands = self.commands.clone();
        let on = EARLIER_COMMANDS.lock().unwrap().as_ref().map(|e| e.on.clone());
        let write = move || {
            let mut file = COMMANDS_FILE.lock().unwrap_or_else(|e| e.into_inner());
            if COMMANDS_LIST.load(SeqCst) != list {
                return Ok(());
            }
            let changed = || "another program has changed it".to_owned();
            if commands_text()? != *file {
                return Err(changed());
            }
            let from = commands_from(&file);
            let rows = match file.as_deref() {
                None => commands,
                Some(text) => {
                    let saved = commands_in(text)?;
                    let mut rows = saved.clone();
                    if let Some(on) = &on {
                        rows.iter_mut().for_each(|c| c.recorded_on(on));
                    }
                    name_as(&mut rows, &named);
                    if rows == saved {
                        return Ok(());
                    }
                    rows
                }
            };
            save_commands(&rows, None, from.as_deref(), &mut file, true, || true).map_err(|e| match e {
                NotSaved::Changed => changed(),
                NotSaved::Failed(e) => e.to_string(),
            })?;
            // (An earlier version's are all in there now.)
            *EARLIER_COMMANDS.lock().unwrap() = None;
            drop(file);
            hold_tidying().asked = true;
            tidy_settings();
            Ok(())
        };
        let warn = |why: String| warn!("could not save the names of the command shortcuts' keys: {why}");
        let started = std::thread::Builder::new().name("name-commands".into()).spawn(move || {
            #[cfg(test)]
            drop(NAMES_HELD.1.wait_while(NAMES_HELD.0.lock().unwrap(), |held| *held).unwrap());
            write().unwrap_or_else(warn);
            #[cfg(test)]
            NAMES_DONE.fetch_add(1, SeqCst);
        });
        if let Err(e) = started {
            warn(e.to_string());
        }
    }

    pub fn rebind_keys(&mut self) {
        let mut rows = Vec::new();
        if self.rescue.is_none() && !greeter_session() {
            for (command, ready) in self.commands.iter().zip(&self.runnable_commands) {
                // Keep the row number, even for a missing program.
                rows.push(if *ready { command.clone() } else { CommandShortcut::default() });
            }
        }
        let bindings = olo_protocol::shortcuts::bindings_with(&self.settings.keyboard.profile, &rows);
        // Every program's menus say what works: these keys are taken
        // before a window has them. (One that starts nothing takes none.)
        let letters = olo_protocol::letters::current();
        let starts = |keys: &str, n: usize| {
            let settled = keys.parse().ok().and_then(|keys| letters.settled(keys));
            settled.is_some_and(|keys| bindings.iter().any(|(k, s)| *k == keys && *s == olo_protocol::shortcuts::Shortcut::Command(n as u16)))
        };
        let taken: Vec<String> = rows.iter().enumerate().flat_map(|(n, c)| c.keys.iter().filter(move |keys| starts(keys, n)).cloned()).collect();
        olo_protocol::shortcuts::set_command_keys(&taken);
        if self.settings.keyboard.command_keys != taken {
            self.settings.keyboard.command_keys = taken;
            self.ipc.broadcast(Event::SettingsChanged { settings: self.told_settings() });
        }
        self.keymap.set_bindings(bindings);
        self.keymap.set_release(olo_protocol::shortcuts::release_chords(&self.settings.keyboard.profile));
        self.keyboard_capture_words_changed();
        self.chord_let_go();
    }

    /// Keep a single writer. A second client can retry after the first
    /// gets its reply. A failed save leaves the old bindings in place.
    ///
    /// `commands` was made of `was`, those the client read (None: it doesn't
    /// say, and is taken to have read those there are here). Where there are
    /// others by now, another client's change would be lost, or a backup's
    /// commands. Names that a layout gave their keys since are no change, but
    /// keys that were recorded again are, also under the name the layout gave:
    /// that name is forgotten once its command has other keys, whichever has
    /// them then.
    /// What can't be read is never written over. Nor is what another
    /// program has put there since, or what couldn't be read as app_server
    /// started and can be now: where that has other commands, they are the
    /// ones there are from here on, and `commands` isn't saved.
    pub(crate) fn update_commands(&mut self, update: CommandUpdate, conn: std::rc::Rc<crate::ipc::Conn>) -> Result<(), String> {
        use olo_protocol::Reply;
        use smithay::reexports::calloop::channel;
        use std::{collections::HashSet, sync::atomic::Ordering::SeqCst};
        /// The keys in `rows` that wait for their layout.
        fn waiting(rows: &[CommandShortcut]) -> HashSet<(&str, &str, &str)> {
            rows.iter().flat_map(|c| c.recorded_on.iter().flatten()).map(KeysOn::which).collect()
        }
        enum Outcome {
            /// With which of them have a program that can be run, and what
            /// `named_commands` is from now on.
            Saved(Vec<CommandShortcut>, Vec<bool>, Vec<(KeysOn, String)>),
            /// There are others.
            Found(Vec<CommandShortcut>),
            Failed(String),
        }
        if greeter_session() {
            return Err("The login screen has no command shortcuts.".into());
        }
        if self.saving_commands {
            return Err("Another command shortcut is being saved. Try again.".into());
        }
        let failed = || "The command shortcuts could not be saved.".to_owned();
        let profile = self.settings.keyboard.profile.clone();
        let (now, named) = (self.commands.clone(), self.named_commands.clone());
        // (Commands that don't say so were recorded on the layout the
        // settings have, as at a start.)
        let own = &self.rescue.as_ref().map_or(&self.settings, |r| &r.real).keyboard;
        let others = EarlierCommands { on: (own.layout.clone(), own.variant.clone()), in_settings: None, unread: None };
        let (tx, rx) = channel::channel::<Outcome>();
        // A successful worker sends a result and then closes. Only the
        // first event can finish this save or release the next writer.
        let mut reply = Some(conn);
        let listener = self
            .handle
            .insert_source(rx, move |event, _, state| {
                let Some(conn) = reply.take() else { return };
                state.saving_commands = false;
                let (had, keys) = (state.commands.clone(), state.settings.keyboard.command_keys.clone());
                let outcome = match event {
                    channel::Event::Msg(outcome) => outcome,
                    channel::Event::Closed => Outcome::Failed(failed()),
                };
                match outcome {
                    Outcome::Saved(rows, runnable, named) => {
                        (state.commands, state.runnable_commands, state.named_commands) = (rows, runnable, named);
                        // (A check still under way was of the ones before.)
                        state.command_checks += 1;
                        state.name_recorded();
                        // Bind against the current profile, even if it changed
                        // while the file was being written.
                        state.bind_shortcuts();
                        conn.send(&Reply::Ok);
                    }
                    Outcome::Found(found) => {
                        state.commands = found;
                        state.named_commands.clear();
                        state.runnable_commands.clear();
                        state.name_recorded();
                        // (The ones before have no keys any more.)
                        state.bind_shortcuts();
                        state.check_command_programs();
                        conn.send(&Reply::Error { message: failed() });
                    }
                    Outcome::Failed(message) => {
                        state.name_recorded();
                        conn.send(&Reply::Error { message });
                    }
                }
                // Whoever shows them asks for them again. Clients are told of
                // the keys that start one, and those may be the same still.
                if state.commands != had && state.settings.keyboard.command_keys == keys {
                    state.ipc.broadcast(Event::SettingsChanged { settings: state.told_settings() });
                }
            })
            .map_err(|_| failed())?;
        if std::thread::Builder::new()
            .name("save-commands".into())
            .spawn(move || {
                let restoring = matches!(&update, CommandUpdate::Restore);
                let save = || {
                    let CommandUpdate::Edit { mut commands, was, recorded } = update else {
                        // Backup already wrote the list. Keep future fields
                        // intact and publish only after reading every row.
                        let commands = {
                            let mut file = COMMANDS_FILE.lock().unwrap_or_else(|e| e.into_inner());
                            let found = find_commands(others, crate::computer_layout::letters, &mut file, ReadCommands::Restored);
                            if found.earlier.is_some_and(|earlier| earlier.unread.is_some()) {
                                return Outcome::Failed("The restored command shortcuts could not be read.".into());
                            }
                            COMMANDS_LIST.fetch_add(1, SeqCst);
                            *EARLIER_COMMANDS.lock().unwrap() = None;
                            found.commands
                        };
                        let runnable = commands.iter().map(|c| command_problem(c).is_none()).collect();
                        return Outcome::Saved(commands, runnable, Vec::new());
                    };
                    // Without those of keys that no longer wait in what the
                    // client made of them: recorded again, or gone. Keys may
                    // have their name already when they are recorded again. The
                    // client says so then, as nothing else does.
                    let mut still = named.clone();
                    still.retain(|(_, name)| !recorded.contains(name));
                    if let Some(was) = &was {
                        let (waited, wait) = (waiting(was), waiting(&commands));
                        still.retain(|(had, _)| !waited.contains(&had.which()) || wait.contains(&had.which()));
                    }
                    if let Some(mut was) = was.filter(|was| *was != now) {
                        // (The client may have asked for them before their
                        // layout was loaded, whichever there is now.)
                        name_as(&mut was, &named);
                        if was != now {
                            return Outcome::Failed(failed());
                        }
                    }
                    keep_unknown(&mut commands, &now);
                    name_as(&mut commands, &named);
                    // Nor those of keys that a command had by that name and
                    // hasn't now. Whichever has them now, or later, they were
                    // recorded for it.
                    let before = before_the_change(&commands, &now);
                    still.retain(|(_, name)| commands.iter().zip(&before).any(|(c, had)| c.keys.contains(name) && had.is_some_and(|at| now[at].keys.contains(name))));
                    if let Err(message) = validate_commands(&commands, &now, &profile) {
                        return Outcome::Failed(message);
                    }
                    let runnable = commands.iter().map(|c| command_problem(c).is_none()).collect();
                    let mut file = COMMANDS_FILE.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        // (What there is of an earlier version's, as far as the
                        // file has been read by now.)
                        let unread = EARLIER_COMMANDS.lock().unwrap().clone().filter(|e| e.unread.is_some());
                        if unread.is_some() || !commands_text().is_ok_and(|there| there == *file) {
                            let found = find_commands(unread.as_ref().unwrap_or(&others).clone(), crate::computer_layout::letters, &mut file, ReadCommands::BeforeEdit);
                            let failed_at = found.earlier.as_ref().and_then(|e| e.unread.as_deref()).map(|p| format!("{}{}", olo_protocol::shortcuts::UNREADABLE_COMMANDS, p.display()));
                            // (Also where this comes to nothing: once the file
                            // was read, the settings' copy is never used
                            // again, though the file may go away then.)
                            if failed_at.is_none() || unread.is_some() {
                                *EARLIER_COMMANDS.lock().unwrap() = found.earlier;
                            }
                            if let Some(message) = failed_at {
                                return Outcome::Failed(message);
                            }
                            if found.commands != now {
                                COMMANDS_LIST.fetch_add(1, SeqCst);
                                return Outcome::Found(found.commands);
                            }
                        }
                        let from = commands_from(&file);
                        match save_commands(&commands, Some(&now), from.as_deref(), &mut file, true, || true) {
                            Ok(()) => {
                                COMMANDS_LIST.fetch_add(1, SeqCst);
                                *EARLIER_COMMANDS.lock().unwrap() = None;
                                return Outcome::Saved(commands, runnable, still);
                            }
                            // (Since it was looked at. It is read again.)
                            Err(NotSaved::Changed) => {}
                            Err(NotSaved::Failed(why)) => {
                                warn!(path = %commands_path().display(), "could not save command shortcuts: {why}");
                                return Outcome::Failed(failed());
                            }
                        }
                    }
                };
                let outcome = save();
                // ReloadCommands only reads the list. A commands-only
                // restore must leave the desktop settings file alone.
                if restoring {
                    let _ = tx.send(outcome);
                    return;
                }
                hold_tidying().asked = true;
                let _ = tx.send(outcome);
                // (Nobody waits for this.)
                tidy_settings();
            })
            .is_err()
        {
            self.handle.remove(listener);
            return Err(failed());
        }
        self.saving_commands = true;
        Ok(())
    }

    /// Start a program of the person's own (a command shortcut,
    /// `olo_protocol::CommandShortcut`) in the session, without a shell
    /// and without waiting for it: `command` split as a shell would. It
    /// starts on a thread of its own, never the input thread's, in a
    /// process group of its own, with no input and its output to nobody
    /// (not app_server's log), in a clean session environment
    /// (`session_env`), and that thread reaps it when it exits.
    pub fn spawn_command(&self, name: &str, command: &str) {
        let Some(argv) = shlex::split(command).filter(|a| !a.is_empty()) else {
            warn!(name, "a command shortcut's command can't be split");
            return;
        };
        #[cfg(test)]
        COMMANDS_STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let env = session_env(self.socket_name.as_deref());
        let name = name.to_owned();
        let started = std::thread::Builder::new().name("olo-command".into()).spawn(move || {
            use std::os::unix::process::CommandExt;
            let mut cmd = std::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]).env_clear().envs(env).process_group(0);
            cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            crate::realtime::start_off_kept(&mut cmd);
            match cmd.spawn() {
                Ok(mut child) => {
                    let _ = child.wait();
                }
                // (The program's name, never its arguments.)
                Err(e) => warn!(name, %e, "a command shortcut's program could not start"),
            }
        });
        if let Err(e) = started {
            warn!(%e, "no thread to start a command shortcut on");
        }
    }

    /// Show workspace `index` on the active display.
    pub fn switch_workspace(&mut self, index: u32) {
        if let Some(o) = self.active_output() {
            self.switch_workspace_on(&o, index);
        }
    }

    /// Show workspace `index` on `output`: its windows there go, that
    /// workspace's come; the other displays stay as they are.
    pub fn switch_workspace_on(&mut self, output: &Output, index: u32) {
        self.switch_workspace_then(output, index, WorkspaceSwitch::FocusFront);
    }

    /// As `switch_workspace_on`, for a window there about to take the
    /// keyboard: it isn't handed to the front window there on the way.
    pub(crate) fn switch_workspace_quietly(&mut self, output: &Output, index: u32) {
        self.switch_workspace_then(output, index, WorkspaceSwitch::RestoreWindow);
    }

    pub(crate) fn switch_workspace_then(&mut self, output: &Output, index: u32, change: WorkspaceSwitch) {
        // Rescue keeps to its own (rescue.rs).
        if self.rescue.is_some() {
            info!(workspace = index, "not in Olo Rescue");
            return;
        }
        let count = self.settings.workspace_count.max(1);
        let index = index.min(count - 1);
        self.last_display = Some(output.name());
        // (As kept: after fewer workspaces were asked for, one past the
        // last, which `showing` reads as the last.)
        let previous = self.showing_raw(output);
        if previous == index {
            return;
        }
        // (Its slide, if it was sliding, is over: from here it shows the
        // workspace switched to. A swipe that switches starts it again.)
        crate::swipe::end_slide(&output.name());
        self.overview_interrupted();
        // Picture in picture and pinned windows follow an ordinary
        // workspace switch. Rescue puts both away with the other windows.
        let rescue = change == WorkspaceSwitch::EnterRescue;
        let leaving: Vec<WindowElement> =
            self.space.elements().filter(|w| self.window_output(w).as_ref() == Some(output) && (rescue || !w.meta().pip.get() && !w.meta().all_workspaces.get())).cloned().collect();
        let had_focus = match self.seat.get_keyboard().and_then(|k| k.current_focus()) {
            Some(KeyboardFocusTarget::Popup(popup)) => {
                let goes = find_popup_root_surface(&popup).is_ok_and(|root| leaving.iter().any(|w| w.wl_surface().as_deref() == Some(&root)));
                if goes {
                    self.put_away_menus_for(None);
                }
                goes
            }
            Some(focus) => leaving.iter().any(|w| focus.is_of(w)),
            None => true,
        };
        // (Each was on the screen, though a turn may not have seen it yet:
        // back, it is what was there, for its app's group.)
        let away: Vec<WindowElement> = leaving.iter().filter(|w| self.groupable(w)).cloned().collect();
        for w in &away {
            self.groups.note_away(w, output, previous);
        }
        for w in &leaving {
            self.park(w);
        }
        self.showing.insert(display_key(output), index);
        // On every workspace: on this one now, minimized ones too, so
        // shown again it is shown here (a reveal from here doesn't take
        // the display back to where it was minimized).
        if !rescue {
            for w in self.all_windows().iter().filter(|w| w.meta().all_workspaces.get() && self.display_of(w).as_ref() == Some(output)) {
                w.meta().workspace.set(Some(index));
            }
        }
        let coming: Vec<WindowElement> =
            self.parked.0.borrow().iter().filter(|w| w.meta().workspace.get() == Some(index) && !w.meta().minimized.get() && self.display_of(w).as_ref() == Some(output)).cloned().collect();
        for w in &coming {
            self.unpark(w);
        }
        // The next paint can precede the next upkeep turn. Put the
        // strip back together before exposing the workspace.
        if coming.iter().any(|w| self.groupable(w)) {
            self.sync_groups();
        }
        // The keyboard goes to the front window there (none if it has
        // none), not to another display's.
        if had_focus && change != WorkspaceSwitch::RestoreWindow {
            self.focus_topmost_on(output);
        }
        self.tell_workspaces();
        info!(workspace = index, output = output.name(), "switched workspace");
    }

    /// Tell subscribers each display's workspace showing, and which is
    /// active.
    pub fn tell_workspaces(&mut self) {
        self.backend_data.wake(None);
        self.told_active = self.active_output().map(|o| o.name());
        let (current, count, displays) = (self.workspace(), self.settings.workspace_count.max(1), self.display_workspaces());
        self.ipc.broadcast(Event::WorkspaceChanged { current, count, displays });
    }

    /// The front window on `output` takes the keyboard; with none there,
    /// nothing has it.
    /// Go to display `o` (Deskbar's display menu): the pointer to the
    /// middle of where windows go on it, the keyboard to its front window
    /// (none: its desktop), so it is the active display.
    pub fn focus_display(&mut self, o: &Output) {
        let Some(area) = self.usable_area(o).or_else(|| self.space.output_geometry(o)) else { return };
        let middle = Point::<f64, Logical>::from((area.loc.x as f64 + area.size.w as f64 / 2.0, area.loc.y as f64 + area.size.h as f64 / 2.0));
        self.warp_pointer(middle);
        self.focus_topmost_on(o);
        info!(display = o.name(), "went to a display");
    }

    pub(crate) fn focus_topmost_on(&mut self, output: &Output) {
        let front = self.space.elements().rev().find(|w| self.can_return_keyboard_to(w) && self.window_output(w).as_ref() == Some(output)).cloned();
        match front {
            Some(front) => self.focus_window(&front),
            None => {
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, None, serial);
                }
            }
        }
    }

    /// Move `window` to workspace `index` of its display.
    pub fn move_to_workspace(&mut self, window: &WindowElement, index: u32) {
        self.move_to_workspace_alone(window, index);
        // Its alerts and dialogs with it (`layout::go_with`).
        if let Some(surface) = window.wl_surface() {
            self.recentre_children(&surface);
        }
    }

    /// [`Self::move_to_workspace`], its own windows left where they are.
    fn move_to_workspace_alone(&mut self, window: &WindowElement, index: u32) {
        let index = index.min(self.settings.workspace_count.max(1) - 1);
        if window.meta().workspace.get() != Some(index) {
            window.meta().hidden_for_desktop.set(None);
        }
        // Put on one workspace: on that one only.
        window.meta().all_workspaces.set(false);
        let output = self.display_of(window);
        if output.as_ref().is_some_and(|o| index == self.showing(o)) {
            // One on another workspace comes here, to the front (a
            // minimized one stays so, here).
            let away = self.parked.0.borrow().contains(window) && !window.meta().minimized.get();
            window.meta().workspace.set(Some(index));
            if away {
                self.unpark(window);
                self.focus_window(window);
            }
            return;
        }
        if self.space.element_location(window).is_some() {
            let had_focus = self.focused_window().as_ref() == Some(window);
            self.park(window);
            if let (true, Some(o)) = (had_focus, &output) {
                self.focus_topmost_on(o);
            }
        }
        // A window can enter or leave a live share while it stays parked.
        self.sight_changed |= window.meta().workspace.replace(Some(index)) != Some(index);
    }

    /// Move every window on `from`'s workspace `index` to `to`'s workspace
    /// `to_index` (Deskbar's workspace headings): on another display, each
    /// to the same place on it relatively, tiled or zoomed as it was (as
    /// ⌃⌥⌘→ moves one). Hidden ones stay hidden; the rest show if `to`
    /// shows that workspace.
    pub fn move_workspace(&mut self, from: &Output, index: u32, to: &Output, to_index: u32) {
        let to_index = to_index.min(self.settings.workspace_count.max(1) - 1);
        if from == to && index == to_index {
            return;
        }
        let windows: Vec<WindowElement> = self.all_windows().into_iter().filter(|w| self.display_of(w).as_ref() == Some(from) && self.workspace_of(w) == index).collect();
        if windows.is_empty() {
            return;
        }
        self.move_windows(&windows, from, to, to_index, false);
        info!(workspace = index, from = from.name(), to = to.name(), to_index, windows = windows.len(), "moved a workspace's windows");
    }

    /// Move `window` to workspace `index` of display `to` (the window tab
    /// menu's, and Deskbar's app menus): on its own display as
    /// `move_to_workspace`; on another, to the same place there
    /// relatively, tiled or zoomed as it was, hidden if it was, in front
    /// if `to` shows that workspace.
    pub fn move_to_display_workspace(&mut self, window: &WindowElement, to: &Output, index: u32) {
        let Some(from) = self.display_of(window) else { return };
        if &from == to {
            self.move_to_workspace(window, index);
            return;
        }
        let index = index.min(self.settings.workspace_count.max(1) - 1);
        // Its windows over it, noted before it moves: where each one moved
        // by hand is from it, and which has the keyboard. (Those still
        // centred over it are centred over it again where it lands.)
        let before = self.frame_loc(window);
        let windows = self.descendants(window);
        let keyboard = windows.iter().find(|w| self.keyboard_on(w)).cloned();
        let offsets: Vec<(WindowElement, Point<i32, Logical>)> = windows
            .iter()
            .filter(|w| !self.anchored(w))
            .filter_map(|w| Some((w.clone(), self.frame_loc(w)? - before?)))
            .collect();
        self.move_windows(std::slice::from_ref(window), &from, to, index, false);
        info!(window = window.id(), from = from.name(), to = to.name(), index, windows = windows.len(), "moved to another display's workspace");
        // Each moved by hand as far as it moved, kept on its new display.
        let (after, area) = (self.frame_loc(window), self.usable_area(to));
        for (w, offset) in offsets {
            let (Some(after), Some(area)) = (after, area) else { break };
            let own = smithay::desktop::space::SpaceElement::geometry(&w);
            let at = after + offset;
            let at = Point::from((at.x.clamp(area.loc.x, (area.loc.x + area.size.w - own.size.w).max(area.loc.x)), at.y.clamp(area.loc.y, (area.loc.y + area.size.h - own.size.h).max(area.loc.y))));
            if self.space.element_location(&w).is_some() {
                self.space.relocate_element(&w, at - own.loc);
            } else {
                w.meta().saved_location.set(at - own.loc);
            }
        }
        if let Some(surface) = window.wl_surface() {
            self.recentre_children(&surface);
        }
        // The one that had the keyboard has it again, if it shows.
        if let Some(w) = keyboard
            && self.space.element_location(&w).is_some()
        {
            self.focus_window(&w);
        }
    }

    /// Where `w`'s frame is, or, put away, where it comes back.
    fn frame_loc(&self, w: &WindowElement) -> Option<Point<i32, Logical>> {
        match self.space.element_geometry(w) {
            Some(g) => Some(g.loc),
            None => self.parked.0.borrow().contains(w).then(|| w.meta().saved_location.get() + smithay::desktop::space::SpaceElement::geometry(w).loc),
        }
    }

    /// The windows over `w`, its own and theirs, shown or put away.
    fn descendants(&self, w: &WindowElement) -> Vec<WindowElement> {
        crate::layout::Kin::of(&self.all_windows()).descendants(w)
    }

    /// Whether `w` is still centred over its parent where it was put
    /// (`layout::recentre_children` centres it over it again).
    fn anchored(&self, w: &WindowElement) -> bool {
        let Some(Centred { on: Centre::Parent, frame, .. }) = w.meta().centred.get() else { return false };
        self.frame_loc(w) == Some(frame.loc)
    }

    /// `gone` is being unplugged (before it leaves the space): its windows
    /// to the main display of the rest, each onto the workspace of the
    /// same number, tiled or zoomed as it was (`move_windows`), and its
    /// tiling trees kept aside (`AutoTiler::leave`), so that plugged in
    /// again it has them back (`windows_back_home`).
    pub fn display_leaving(&mut self, gone: &Output) {
        // Undocking while shut must leave a destination for the departing
        // monitor's windows, fullscreen slot and layers.
        if !self.lid_hidden.is_empty() && self.space.outputs().all(|o| o == gone) {
            // The last desktop may still have an outside mirror. A monitor
            // set to Off is no mirror: it stays off, never given the
            // windows (a review of #69), and with no mirror the panels
            // come back.
            let mirroring: Vec<Output> = self.mirrors.iter().filter(|o| !self.displays_off.contains(o)).cloned().collect();
            if mirroring.is_empty() {
                self.restore_panels();
            } else {
                for output in mirroring {
                    self.mirrors.retain(|o| *o != output);
                    crate::render::set_mirror_source(&output, None);
                    crate::shell::map_beside_desktop(&mut self.space, &output);
                }
            }
        }
        self.forget_turn(gone);
        let rest: Vec<Output> = self.space.outputs().filter(|o| *o != gone).cloned().collect();
        let display = &self.settings.display;
        let Some(to) = rest.iter().find(|o| display.is_main(&display_key(o), &o.name())).or(rest.first()).cloned() else { return };
        self.move_off_display(gone, &to);
    }

    pub(crate) fn move_off_display(&mut self, gone: &Output, to: &Output) {
        let key = display_key(gone);
        self.auto.leave(&gone.name(), &key);
        let windows: Vec<WindowElement> = self.all_windows().into_iter().filter(|w| self.display_of(w).as_ref() == Some(gone)).collect();
        let mut by_workspace: std::collections::BTreeMap<u32, Vec<WindowElement>> = Default::default();
        // (Remote Desktop's display coming or going: `remote_desktop`.)
        let remote = [gone, to].iter().any(|o| o.name() == olo_protocol::remote_desktop::OUTPUT);
        for w in windows {
            let ws = self.workspace_of(&w);
            // A second monitor can leave before the lid opens. Keep the
            // original panel and workspace through that move, including
            // when the outside monitor goes back to mirroring the panel.
            // So too for a display switched off: it comes back, and a
            // second one going off meanwhile isn't the window's home.
            // And for a monitor unplugged before or during a remote
            // session: plugged in again, it has its windows back.
            let returning = w.meta().away.borrow().as_ref().is_some_and(|(home, _)| {
                self.lid_hidden.iter().chain(self.space.outputs()).any(|o| is_internal(&o.name()) && display_key(o) == *home)
                    || self.displays_off.iter().any(|o| o != gone && display_key(o) == *home)
                    || (remote && !self.has_display(home))
            });
            if w.meta().moved_on_purpose.replace(false) || !returning {
                *w.meta().away.borrow_mut() = Some((key.clone(), ws));
            }
            by_workspace.entry(ws).or_default().push(w);
        }
        for (ws, windows) in by_workspace {
            info!(display = gone.name(), key, workspace = ws, to = to.name(), windows = windows.len(), "its display unplugged: windows to the main display");
            self.move_windows(&windows, gone, to, ws, false);
        }
    }

    /// The computer's displays now: in the layout, mirroring, switched
    /// off, or out of it for a closed lid or a remote session. (One can
    /// come twice.)
    pub(crate) fn displays_here(&self) -> impl Iterator<Item = &Output> {
        self.space.outputs().chain(&self.mirrors).chain(&self.displays_off).chain(&self.lid_hidden).chain(&self.remote_desktop.hidden)
    }

    /// Whether the display `key` names is one of the computer's now.
    fn has_display(&self, key: &str) -> bool {
        self.displays_here().any(|o| display_key(o) == key)
    }

    fn restore_panels(&mut self) {
        for panel in std::mem::take(&mut self.lid_hidden) {
            if let Some(global) = panel.user_data().get::<OutputGlobal>() {
                *global.0.borrow_mut() = Some(panel.create_global::<Self>(&self.display_handle));
            }
            crate::shell::map_beside_desktop(&mut self.space, &panel);
        }
    }

    pub(crate) fn clear_leftover_fullscreen(&mut self, output: &Output) {
        if let Some(w) = output.user_data().get::<crate::shell::FullscreenSurface>().and_then(crate::shell::FullscreenSurface::clear)
            && w.alive()
        {
            self.leave_fullscreen(&w);
        }
    }

    /// Move directly to a display that will remain on the desktop. None
    /// of the other panels under the same lid can be a destination.
    pub fn sync_lid_layout(&mut self) {
        // (A monitor lit only while the panel was dimmed goes back to Off
        // first: with the lid shut it isn't where the panels' windows go.)
        if self.lid_closed() {
            self.remap_mirrors(None);
        }
        if self.lid_closed() && self.space.outputs().chain(&self.mirrors).any(|o| !is_internal(&o.name())) {
            let panels: Vec<_> = self.space.outputs().chain(&self.mirrors).filter(|o| is_internal(&o.name())).cloned().collect();
            if panels.is_empty() {
                return;
            }
            // Where their windows go, found before anything is changed:
            // with every monitor set to Off there is none, and the panels
            // stay as they are (each one set to Off still listed in
            // Display, and still switched off: a review of #69).
            // (A monitor mirroring a panel is one: it gets a desktop of its
            // own below.)
            let mirrors_a_panel = |o: &Output| crate::render::mirror_source(o).is_some_and(|source| panels.contains(&source));
            if !self.space.outputs().chain(&self.mirrors).any(|o| !is_internal(&o.name()) && (self.space.output_geometry(o).is_some() || mirrors_a_panel(o))) {
                return;
            }
            // A closed lid hides the same panel until it opens. Restore
            // that panel first. A modeset can change the layout itself.
            if self.revert_display_trials(|t| is_internal(&t.name)) {
                return self.sync_lid_layout();
            }
            // An outside mirror of a panel needs its own desktop first.
            self.mirrors.retain(|o| {
                if panels.contains(o) {
                    return false;
                }
                if crate::render::mirror_source(o).is_some_and(|source| panels.contains(&source)) {
                    crate::render::set_mirror_source(o, None);
                    crate::shell::map_beside_desktop(&mut self.space, o);
                    return false;
                }
                true
            });
            let Some(to) = self.space.outputs().filter(|o| !is_internal(&o.name())).min_by_key(|o| !self.settings.display.is_main(&display_key(o), &o.name())).cloned() else { return };
            for panel in &panels {
                if self.space.output_geometry(panel).is_some() {
                    self.move_off_display(panel, &to);
                    self.clear_leftover_fullscreen(panel);
                    self.space.unmap_output(panel);
                }
                crate::render::set_mirror_source(panel, None);
                OutputGlobal::withdraw(panel, &self.display_handle, &self.handle);
            }
            self.space.refresh();
            self.move_auto_layers(&panels);
            self.lid_hidden.extend(panels);
        } else if !self.lid_hidden.is_empty() {
            self.restore_panels();
        } else {
            return;
        }
        if !self.remap_mirrors(None) {
            fixup_positions(&mut self.space, &self.settings.display, self.pointer.current_location());
        }
        // This also moves a stranded pointer. displays_changed returns
        // windows to their homes after the final arrangement is known.
        self.follow_main_output();
    }

    /// A test session's screen unplugged or plugged in again, as udev
    /// has a monitor (`Request::PlugDisplay`): its `wl_output` taken away
    /// or offered again, its windows to the main display and back.
    pub fn plug_display(&mut self, name: &str, plugged: bool) -> Result<(), String> {
        let output = self.backend_data.test_display(name)?;
        // (One a remote session hid is still plugged in.)
        if plugged == self.space.outputs().chain(&self.mirrors).chain(&self.lid_hidden).chain(&self.remote_desktop.hidden).any(|o| *o == output) {
            return Ok(());
        }
        let global = output.user_data().get::<OutputGlobal>();
        if plugged {
            if let Some(g) = global {
                *g.0.borrow_mut() = Some(output.create_global::<Self>(&self.display_handle));
            }
            self.apply_output_settings(&output);
            self.space.map_output(&output, (0, 0));
        } else {
            self.test_display_gone(&output);
        }
        info!(output = name, plugged, "test screen plugged in or unplugged");
        self.displays_settled();
        Ok(())
    }

    /// A future display with this name can belong to another connection.
    pub(crate) fn end_display_captures(&mut self, output: &Output) {
        let name = output.name();
        self.felt.display_gone(&name);
        self.ipc.end_display_captures(&name);
        self.captures.stop_cursors_on(output);
    }

    /// Only removal ends ordinary shares. A remote takeover can keep
    /// the same display, and a sleeping panel can wake again.
    pub(crate) fn retire_display_captures(&mut self, output: &Output) {
        self.end_display_captures(output);
        self.sight_changed |= self.captures.output_gone(output);
        self.forget_ended_captures();
    }

    /// A test screen unplugged, its windows and layers gone to the rest,
    /// the rest not yet settled (`displays_settled`): several of them
    /// leave as a whole card or dock does.
    pub(crate) fn test_display_gone(&mut self, output: &Output) {
        self.retire_display_captures(output);
        // The test backend reuses its Output after an unplug.
        forget_mode_choice(output);
        if self.space.output_geometry(output).is_some() {
            self.display_leaving(output);
        }
        self.clear_leftover_fullscreen(output);
        self.mirrors.retain(|o| o != output);
        self.lid_hidden.retain(|o| o != output);
        self.remote_desktop.forget(output);
        crate::render::set_mirror_source(output, None);
        self.space.unmap_output(output);
        self.space.refresh();
        self.move_auto_layers(std::slice::from_ref(output));
        OutputGlobal::withdraw(output, &self.display_handle, &self.handle);
    }

    /// After displays came or went (a connector, a whole card or dock, a
    /// test screen): the rest placed again, mirroring and switching off
    /// looked at again (a panel set to Off lights if nothing else is
    /// lit), the main display followed, and windows back home. One way
    /// for every path: a whole display adapter's removal skipped the
    /// mirroring step, and a panel set to Off stayed dark with no
    /// monitor left (a review of #69).
    pub fn displays_settled(&mut self) {
        let pointer = self.pointer.current_location();
        crate::shell::fixup_positions(&mut self.space, &self.settings.display, pointer);
        self.apply_mirroring();
        self.follow_main_output();
        self.displays_changed();
    }

    /// Windows whose display was unplugged (`display_leaving`) back on it
    /// now that it's here again, onto their own workspaces, as they were
    /// (the round trip: frames, tiles, zooms and its tiling trees), unless
    /// moved on purpose meanwhile. From `displays_changed`.
    pub fn windows_back_home(&mut self) {
        let outputs: Vec<(Output, String)> = self.space.outputs().map(|o| (o.clone(), display_key(o))).collect();
        let mut back: Vec<(Output, Output, u32, Vec<WindowElement>)> = Vec::new();
        let mut came: Vec<Output> = Vec::new();
        for w in self.all_windows() {
            let Some((key, ws)) = w.meta().away.borrow().clone() else { continue };
            let Some((home, _)) = outputs.iter().find(|(_, k)| *k == key) else { continue };
            w.meta().away.replace(None);
            let Some(from) = self.display_of(&w).filter(|f| f != home) else { continue };
            if w.meta().moved_on_purpose.get() {
                info!(window = w.id(), display = home.name(), "its display back, but it was moved meanwhile: left where it is");
                continue;
            }
            if !came.contains(home) {
                came.push(home.clone());
            }
            match back.iter_mut().find(|(f, h, s, _)| *f == from && h == home && *s == ws) {
                Some((.., list)) => list.push(w),
                None => back.push((from, home.clone(), ws, vec![w])),
            }
        }
        for home in &came {
            self.auto.come_back(&display_key(home), &home.name());
        }
        for (from, home, ws, windows) in back {
            info!(display = home.name(), workspace = ws, windows = windows.len(), "its display plugged in again: windows back on it");
            self.move_windows(&windows, &from, &home, ws, true);
        }
    }

    /// Move `windows`, all on display `from`, to `to`'s workspace
    /// `to_index`, bottom first so they stack there as they did (`home`:
    /// back where they were taken from, `move_to_output`).
    fn move_windows(&mut self, windows: &[WindowElement], from: &Output, to: &Output, to_index: u32, home: bool) {
        self.overview_interrupted();
        let shown_there = self.showing(to) == to_index;
        let focused = self.focused_window();
        let mut front = None;
        let mut arriving = Vec::new();
        // Bottom first (the space's, then the parked), so they stack there
        // as they did.
        for w in windows {
            let minimized = w.meta().minimized.get();
            // The destination's Show Desktop never hid this window.
            w.meta().hidden_for_desktop.set(None);
            if from != to {
                if self.parked.0.borrow().contains(w) {
                    // Into the space where it was, to go as a window
                    // showing goes (nothing is drawn before it is put
                    // away again).
                    self.parked.0.borrow_mut().retain(|p| p != w);
                    self.space.map_element(w.clone(), w.meta().saved_location.get(), false);
                    self.sight_changed = true;
                }
                let together = (shown_there && !minimized && windows.len() > 1).then_some(&mut arriving);
                self.move_to_output_with(w, from, to, home, together);
            }
            let mapped = self.space.element_location(w).is_some();
            self.sight_changed |= w.meta().workspace.replace(Some(to_index)) != Some(to_index);
            if shown_there && !minimized {
                if !mapped {
                    self.unpark(w);
                }
                front = Some(w.clone());
            } else {
                if mapped {
                    self.park(w);
                    w.meta().workspace.set(Some(to_index));
                }
                w.meta().minimized.set(minimized);
            }
        }
        self.fit_arriving(&arriving);
        match front {
            // (Not one that takes no keyboard as it is placed, `quiet`: a
            // window of an act not raised yet, moved where it was launched
            // to as it first draws, waits for its act.)
            Some(w) if !self.quiet(&w) && focused.as_ref().is_none_or(|f| windows.contains(f)) => self.focus_window(&w),
            None if focused.as_ref().is_some_and(|f| windows.contains(f)) => self.focus_topmost_on(from),
            _ => {}
        }
    }

    /// `output`'s desktop colour: that of the workspace it shows.
    pub fn desktop_color(&self, output: &Output) -> Color32F {
        let [r, g, b] = self.settings.workspace_color(self.showing(output));
        Color32F::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0)
    }

    // ---- outputs -------------------------------------------------------

    pub fn output_infos(&self) -> Vec<OutputInfo> {
        let main = self.told_main_output();
        let sensors_panel = self.sensor_panel();
        let mut infos: Vec<OutputInfo> = self
            .space
            .outputs()
            .chain(self.mirrors.iter())
            .map(|o| {
                let props = o.physical_properties();
                let (make, model, _) = display_identity(o);
                let key = display_key(o);
                let rotation = self.settings.display.rotation_for(&key, &o.name());
                let current = o.current_mode();
                let drm_subpixel = o.user_data().get::<DrmSubpixel>().map_or(props.subpixel, |d| d.0);
                let config = self.settings.display.config(&key, &o.name());
                let panel = panel(
                    &o.name(),
                    &make,
                    &model,
                    (props.size.w, props.size.h),
                    current.map(|m| m.size.w),
                    current.map_or(0, |m| m.refresh),
                    drm_subpixel,
                    o.current_scale().fractional_scale(),
                    rotation,
                    config.as_ref(),
                );
                let source = crate::render::mirror_source(o);
                let _mirror = source.is_some();
                let placed = source.as_ref().unwrap_or(o);
                let bounds = self.space.output_geometry(placed);
                let loc = bounds.map(|g| g.loc).unwrap_or_default();
                OutputInfo {
                    name: o.name(),
                    attachment: Some(attachment(o)),
                    key,
                    make,
                    model,
                    physical_size_mm: (props.size.w, props.size.h),
                    modes: o.modes().into_iter().map(protocol_mode).collect(),
                    current_mode: o.current_mode().map(protocol_mode),
                    scale: o.current_scale().fractional_scale(),
                    position: (loc.x, loc.y),
                    rotation,
                    effective_rotation: Some(o.current_transform().invert().degrees() as u16),
                    logical_bounds: bounds.map(|g| olo_protocol::Frame { x: g.loc.x, y: g.loc.y, width: g.size.w, height: g.size.h }),
                    main: main.as_ref() == Some(o),
                    mirror_of: source.map(|s| s.name()),
                    off: self.displays_off.contains(o),
                    dark: self.dark_anyway(o),
                    // (In HDR: where SDR's white is, `power::sdr_level`.)
                    brightness: if crate::power::in_hdr(o) { Some(crate::power::sdr_level(crate::color::applied(o).sdr_nits)) } else { self.power.brightness_for(&o.name()) },
                    number: None,
                    panel: Some(panel),
                    vrr: self.backend_data.vrr(o),
                    color: crate::color::of(o).map(|c| c.display.clone()),
                    color_mode: crate::color::of(o).filter(|c| c.display.wide()).map(|_| crate::color::applied(o).mode),
                    hdr: crate::color::of(o).filter(|c| c.hdr_capable).map(|_| crate::color::applied(o).hdr),
                    sdr_nits: crate::color::applied(o).sdr_nits,
                    hdr_needs_boot: crate::color::of(o).is_some_and(|c| c.hdr_needs_boot),
                    touch: self.touch_screens.drives(o).then(|| self.settings.display.touch_for(&display_key(o), &o.name())),
                    auto_rotate: (sensors_panel.as_ref() == Some(o) && self.sensors.tilt.is_some()).then(|| self.settings.display.auto_rotate_for(&display_key(o), &o.name())),
                    auto_brightness: (sensors_panel.as_ref() == Some(o) && self.sensors.light.is_some()).then(|| self.settings.display.auto_brightness_for(&display_key(o), &o.name()).0),
                }
            })
            .collect();
        // In Olo Rescue: the person's own settings, as Preferences shows
        // and changes them, not the safe ones the displays have now.
        if let Some(r) = &self.rescue {
            let d = &r.real.display;
            let keys: Vec<(String, String)> = infos.iter().map(|i| (i.key.clone(), i.name.clone())).collect();
            let named = |key: &str| keys.iter().find(|(k, n)| k == key || n == key).map(|(_, n)| n.clone());
            for info in &mut infos {
                let c = d.config(&info.key, &info.name).unwrap_or_default();
                info.scale = d.scale_for(&info.key, &info.name);
                info.rotation = d.rotation_for(&info.key, &info.name);
                if let Some(m) = c.mode {
                    // (A viewer's own size left the screen's list when
                    // Rescue took its place.)
                    let mode = smithay::output::Mode { size: (m.width, m.height).into(), refresh: m.refresh };
                    let mut outputs = self.space.outputs().chain(self.mirrors.iter());
                    if !info.modes.contains(&m) && outputs.any(|o| o.name() == info.name && self.backend_data.supports_mode(o, mode)) {
                        info.modes.push(m.clone());
                    }
                    info.current_mode = Some(m);
                }
                if let Some(p) = c.position {
                    info.position = p;
                }
                info.mirror_of = c.mirror.as_deref().filter(|m| !m.is_empty()).and_then(named);
                info.vrr = info.vrr.map(|_| c.vrr == Some(true));
                info.color_mode = info.color_mode.map(|_| c.color_mode.unwrap_or_default());
                info.hdr = info.hdr.map(|_| c.hdr == Some(true));
                // (Unset: the one in use, a panel's from its brightness.)
                if let Some(n) = c.sdr_nits {
                    info.sdr_nits = n;
                }
            }
        }
        // Number from the main display once all are known. A recalled
        // identity guides placement. Until the EDID confirms it, clients
        // must let this display acquire its own name.
        for (i, output) in self.space.outputs().chain(self.mirrors.iter()).enumerate() {
            let info = &mut infos[i];
            if guessed(output) {
                info.key.clone_from(&info.name);
                info.make = "Unknown".into();
                info.model = "Unknown".into();
            }
            if self.rescue.is_some()
                && let Some(mode) = waiting_mode(output)
            {
                info.current_mode = Some(mode);
            }
            infos[i].number = olo_protocol::display_number(&infos, &infos[i].name);
        }
        infos
    }

    /// Only the confirmed monitor's own saved resolution can replace a
    /// startup mode. A connector entry can belong to a previous monitor.
    fn identified_mode(&self, output: &Output, key: &str) -> Option<(smithay::output::Mode, smithay::output::Mode)> {
        if self.rescue.is_some()
            || olo_protocol::is_connector_key(key)
            || (!guessed(output) && !olo_protocol::is_connector_key(&display_key(output)))
            || mode_chosen(output)
            || !self.backend_data.output_on(output)
            || self.remote_desktop.scale_of(output).is_some()
        {
            return None;
        }
        let config = self.settings.display.outputs.get(key).filter(|c| c.enabled != Some(false))?;
        let current = output.current_mode()?;
        let next = saved_resolution(config.mode.as_ref()?, output.modes())?;
        (next != current && self.backend_data.supports_mode(output, next)).then_some((current, next))
    }

    /// `output`'s monitor told who it is only after the display was set up
    /// by its connector (its EDID came late): from now on its settings,
    /// its place among the displays, the main role and its workspace are
    /// its monitor's, its windows going with it. The windows that left the
    /// monitor when it was last unplugged come back to it too.
    pub fn display_identified(&mut self, output: &Output, make: String, model: String, serial: String) {
        let key = olo_protocol::display_key(&output.name(), &make, &model, &serial);
        // Move only a choice made on this connection. A guess can have a
        // previous monitor's full name, so it holds the mode on the Output.
        let port = output.name();
        let selected = output.user_data().get::<ModeChosen>().and_then(|choice| {
            let chosen = choice.chosen.borrow().clone()?;
            let on_port = !choice.waiting.replace(false);
            if on_port && (key == port || display_key(output) != port) {
                return None;
            }
            let display = self.rescue.as_mut().map_or(&mut self.settings.display, |r| &mut r.real.display);
            // Remove only the port mode this choice actually saved.
            if on_port && display.outputs.get_mut(&port).and_then(|c| c.mode.take_if(|m| *m == chosen)).is_none() {
                forget_mode_choice(output);
                return None;
            }
            // A more recent edit to the confirmed monitor's own mode wins.
            if let Some(previous) = choice.before_edit.take()
                && previous.get(&key) != display.outputs.get(&key).and_then(|c| c.mode.as_ref())
            {
                forget_mode_choice(output);
                if on_port {
                    self.settings_changed();
                }
                return None;
            }
            Some(chosen)
        });
        if let Some(mode) = selected {
            let display = self.rescue.as_mut().map_or(&mut self.settings.display, |r| &mut r.real.display);
            let target = display.outputs.entry(key.clone()).or_default();
            // Revert must use the profile we are replacing now. The
            // preview may have started before the monitor had a name.
            if let Some(choice) = output.user_data().get::<ModeChosen>()
                && let Some(question) = choice.preview.borrow_mut().as_mut()
                && question.key == port
                && question.tried == mode
            {
                question.key.clone_from(&key);
                if !question.chosen {
                    question.saved.clone_from(&target.mode);
                    question.identified = true;
                }
                if let Some(trial) = self.settings_writer.trials.iter_mut().find(|t| t.name == port && t.id == question.id)
                    && let TrialField::Mode { saved, waiting, .. } = &mut trial.field
                {
                    trial.key.clone_from(&key);
                    saved.clone_from(&question.saved);
                    *waiting = false;
                }
            }
            target.mode = Some(mode);
            self.settings_changed();
        }
        let restore = self.identified_mode(output, &key);
        let recalled = guessed(output);
        let other = self.monitor_confirmed(output, &key);
        // (All three, not the key: a monitor with no serial number has its
        // connector's key, and its make and model are still news.)
        let who = (make, model, serial);
        if !other && restore.is_none() && display_identity(output) == who {
            if recalled {
                self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
            }
            info!(output = output.name(), "the display told who it is: the monitor it was taken for");
            return;
        }
        info!(output = output.name(), key, "the display told who it is: its settings now");
        let was = self.showing_raw(output);
        // Its saved workspace, switched to from the one it showed.
        let saved = self.known_as(output, who);
        if let Some((old, next)) = restore {
            match self.backend_data.set_mode(output, next) {
                Ok(()) => {
                    self.backend_data.reset_buffers(output);
                    if is_internal(&output.name()) {
                        self.panel_mode_chosen(&output.name());
                    }
                    if old.size != next.size {
                        B::output_configuration_committed(self, output, old, true);
                    }
                }
                Err(e) => warn!(output = output.name(), "can't restore the saved mode: {e}"),
            }
        }
        // Its saved place, Off or mirroring and the main role are kept
        // under its monitor's name, not its port's, so they apply only now.
        // The windows that left it when it was unplugged come back now too
        // (`windows_back_home`): they wait for the monitor's name, and the
        // display came back under its connector's.
        self.displays_settled();
        self.rehome_windows();
        if let Some(ws) = saved.filter(|ws| *ws != was) {
            self.switch_workspace_on(output, ws);
        }
        self.tell_workspaces();
    }

    /// `output`'s own EDID says it is the monitor `key`. Another display
    /// only taken for that monitor (`Guessed`) isn't it, and goes by its
    /// connector from now on. It keeps its windows and the workspace it
    /// shows. True if there was one: the caller settles the displays, then
    /// rehomes the windows.
    pub fn monitor_confirmed(&mut self, output: &Output, key: &str) -> bool {
        if let Some(Guessed(guess)) = output.user_data().get() {
            guess.set(false);
        }
        let mut found = false;
        loop {
            let other = self.displays_here().find(|o| guessed(o) && display_key(o) == key).cloned();
            let Some(other) = other else { return found };
            if let Some(Guessed(guess)) = other.user_data().get() {
                guess.set(false);
            }
            let name = other.name();
            info!(output = name, key, on = output.name(), "not the monitor it was taken for: it goes by its connector");
            // (Perhaps never used by its connector: its first scale.)
            let (native, size) = (other.preferred_mode().map_or((0, 0), |m| (m.size.w, m.size.h)), other.physical_properties().size);
            self.settle_scale(&name, &name, olo_protocol::fitted_scale(native, (size.w, size.h)));
            let unknown = || "Unknown".to_owned();
            self.known_as(&other, (unknown(), unknown(), unknown()));
            found = true;
        }
    }

    /// `output` goes by the monitor `who` from now on: that monitor's
    /// settings, and the workspace `output` shows. Returns the workspace
    /// the monitor showed last, if there is one.
    fn known_as(&mut self, output: &Output, who: (String, String, String)) -> Option<u32> {
        let shows = self.showing_raw(output);
        output.user_data().insert_if_missing(|| Identity(RefCell::new(None)));
        if let Some(Identity(told)) = output.user_data().get::<Identity>() {
            *told.borrow_mut() = Some(who);
        }
        let key = display_key(output);
        // A later brightness or position edit can move a connector's
        // settings to this monitor. Move the pending HDR choice first
        // so that edit cannot save it or change the previous monitor.
        if let Some(trial) = self.settings_writer.trials.iter_mut().find(|t| t.attachment == attachment(output) && matches!(t.field, TrialField::Hdr(_)))
            && trial.key != key
        {
            let display = self.rescue.as_mut().map_or(&mut self.settings.display, |r| &mut r.real.display);
            if trial.restore(display) {
                trial.key.clone_from(&key);
                trial.field = TrialField::Hdr(display.outputs.entry(key.clone()).or_default().hdr.replace(true));
            }
        }
        let last = self.showing.insert(key, shows);
        self.apply_output_settings(output);
        last
    }

    /// Something of app_server's own is moving (a scroll being paced or
    /// gliding on, a window dragged or resized, the overview, Twitcher, the
    /// keyboard hints, the spotlight, the level indicator, a window's glow
    /// fading): the displays don't rest meanwhile, as a frame of it may
    /// change nothing to see and the next must still come at once. Not a
    /// menu open (a popup's grab): nothing of ours moves, and what its
    /// program draws wakes them (a menu left open kept every display
    /// drawing 60 frames a second, 62 wakeups a second against 4).
    pub fn keeps_awake(&self) -> bool {
        self.pacer.busy()
            || (self.pointer.is_grabbed() && !self.pointer.with_grab(|_, g| g.is::<smithay::desktop::PopupPointerGrab<Self>>()).unwrap_or(false))
            || self.overview.as_ref().is_some_and(|o| o.animating(std::time::Instant::now()))
            // (A workspace settling after a swipe: `swipe.rs`.)
            || crate::swipe::settling()
            || self.twitch.is_some()
            || self.hints.active()
            || crate::spotlight::active()
            || self.space.outputs().any(crate::osd::showing)
            || crate::showing::active()
            // (The recording's pointer and zoom glide only in captures:
            // drawn on only while one waits for a frame.)
            || ((crate::showing::gliding() || crate::zoom::moving() || crate::showing::caption_fading()) && self.captures.pending())
            || self.space.elements().any(|w| (0.0..1.0).contains(&w.meta().glow_strength()) && w.meta().glow.get().is_some())
            // (A red dot fading: drawn on until it's gone.)
            || self.space.elements().any(|w| w.meta().unread.get().is_some_and(|u| u.fading.is_some()) && w.meta().unread_strength() > 0.0)
    }

    /// A display that the DRM backend sets up, with `fitted`, the scale
    /// its size calls for. A display Olo hasn't used before gets that
    /// scale for good (`DisplaySettings::scale_when_new`): it is written
    /// into the display's entry in the person's settings, in Rescue too,
    /// and saved. On the first run on settings from before Olo fitted
    /// displays (`keeps_displays`), the entry gets the scale the display
    /// has, so no display used before changes size. (udev.rs does the same
    /// through `desktop::settle_scale`, as it holds the GPU's device.)
    pub fn settle_scale(&mut self, key: &str, name: &str, fitted: Option<f64>) {
        if settle_scale(&mut self.settings, self.rescue.as_mut(), self.keeps_displays, key, name, fitted) {
            self.settings_changed();
        }
    }

    /// The DRM backend's start, before it sets up a display. Settings
    /// saved before Olo fitted new displays don't have `fits_new`, so the
    /// displays this run sets up are ones used before: they keep their
    /// scale (`keeps_displays`). `fits_new` is saved at once, so the next
    /// run fits only displays it hasn't seen. Headless and nested runs
    /// never see the person's displays, so they leave the settings as
    /// they are.
    pub fn keep_displays_from_before(&mut self) {
        if !self.settings.display.fits_new {
            self.keeps_displays = true;
            self.settings.display.fits_new = true;
            self.settings_writer.save(&self.settings);
        }
    }

    /// Apply the configured scale and rotation to an output.
    pub fn apply_output_settings(&self, output: &Output) {
        // (Remote Desktop's display: at the scale its device asked for,
        // never the person's saved settings.)
        if let Some(scale) = self.remote_desktop.scale_of(output) {
            self.set_output_scale(output, scale, Some(smithay::utils::Transform::Normal));
            self.tell_scale(output);
            return;
        }
        let (key, name) = (display_key(output), output.name());
        let scale = self.settings.display.scale_for(&key, &name);
        // (The sensors' panel in tablet mode: as the computer is held.)
        let turned = self.sensors.turned.filter(|_| self.sensor_panel().as_ref() == Some(output));
        let transform = rotation_transform(turned.unwrap_or_else(|| self.settings.display.rotation_for(&key, &name)));
        self.set_output_scale(output, scale, Some(transform));
        self.tell_scale(output);
    }

    pub(crate) fn set_output_scale(&self, output: &Output, scale: f64, transform: Option<smithay::utils::Transform>) {
        let previous = output.current_scale().fractional_scale();
        let shrinking = if previous < scale && transform.is_none_or(|turn| turn == output.current_transform()) { self.space.output_geometry(output) } else { None };
        output.change_current_state(None, transform, Some(Scale::Fractional(scale)), None);
        if let Some(before) = shrinking {
            self.keep_frames_before_scaling(output, before);
        }
        // Changing scale in place leaves the same displays connected.
        if previous != scale {
            self.check_window_names();
            self.refresh_tab_tip(output);
        }
    }

    /// Tells the windows on `output` its scale, now. Drawing a surface
    /// tells it, so a covered window (none of it drawn) went on drawing
    /// at the old scale, and its first frame uncovered was resampled.
    fn tell_scale(&self, output: &Output) {
        use smithay::desktop::utils::surface_primary_scanout_output;
        use smithay::wayland::fractional_scale::with_fractional_scale;
        let scale = output.current_scale().fractional_scale();
        let tell = |surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface, states: &smithay::wayland::compositor::SurfaceData| {
            if surface_primary_scanout_output(surface, states).is_none_or(|o| o == *output) {
                with_fractional_scale(states, |f| f.set_preferred_scale(scale));
            }
        };
        for window in self.space.elements().filter(|w| self.space.outputs_for_element(w).first() == Some(output)) {
            window.with_surfaces(tell);
        }
        for layer in layer_map_for_output(output).layers() {
            layer.with_surfaces(tell);
        }
    }

    /// The main display: the chosen one while it is connected, else the first.
    pub fn main_output(&self) -> Option<Output> {
        let display = &self.settings.display;
        self.space.outputs().find(|o| display.is_main(&display_key(o), &o.name())).or_else(|| self.space.outputs().next()).cloned()
    }

    /// The display clients are told is the main one (`OutputInfo::main`):
    /// `main_output`, but in Rescue the person's own choice where they
    /// made one (Rescue's safe settings make the built-in display main on
    /// screen). The lock screen puts its password box by this, and
    /// `lock_target` gives the keyboard by it too.
    pub fn told_main_output(&self) -> Option<Output> {
        match self.rescue.as_ref().map(|r| &r.real.display).filter(|d| d.main.is_some()) {
            Some(d) => self.space.outputs().chain(self.mirrors.iter()).find(|o| d.is_main(&display_key(o), &o.name())).cloned(),
            None => self.main_output(),
        }
    }

    /// Take screens set to mirror another out of the desktop (they draw
    /// their source's picture), and put back ones that no longer do or
    /// whose source is gone. A screen can't mirror a mirror, so one
    /// always extends.
    pub fn apply_mirroring(&mut self) {
        self.apply_mirroring_after(None);
    }

    fn apply_mirroring_after(&mut self, cleared: Option<&Output>) {
        if self.remap_mirrors(cleared) {
            self.finish_mirroring();
        }
    }

    fn finish_mirroring(&mut self) {
        self.accents_dismiss();
        self.follow_main_output();
        self.windows_back_home();
        self.lock_outputs_changed();
        self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
        self.tell_usable_areas();
    }

    fn remap_mirrors(&mut self, cleared: Option<&Output>) -> bool {
        let all: Vec<Output> = self.space.outputs().chain(self.mirrors.iter()).cloned().collect();
        // (A panel put dark by the brightness slider lights nothing
        // whatever it is set to.)
        let usable: Vec<Output> = all.iter().filter(|o| !self.dark_anyway(o)).cloned().collect();
        let display = &self.settings.display;
        // Screens switched off (`OutputConfig::enabled`): out of the
        // desktop as a mirror is, drawing nothing. Never every usable one:
        // with none of those lit, the main display (else the first) stays
        // on until another lights (the panel brightens, the monitor comes
        // back), so unplugging the monitor never leaves every screen dark.
        let mut off: Vec<Output> = all.iter().filter(|o| display.config(&display_key(o), &o.name()).is_some_and(|c| c.enabled == Some(false))).cloned().collect();
        // (The lid shut: none lit. With every monitor Off it leaves no
        // screen the person chose, and the computer sleeps as logind has
        // it, whether the panel was dimmed before or after.)
        if !self.lid_closed() && !usable.is_empty() && usable.iter().all(|o| off.contains(o)) {
            // A monitor first (the main one, else the first), else a panel.
            let main = |o: &&Output| display.is_main(&display_key(o), &o.name());
            let external = |o: &&Output| !is_internal(&o.name());
            let keep = usable.iter().filter(external).find(main).or_else(|| usable.iter().find(external)).or_else(|| usable.iter().find(main)).unwrap_or(&usable[0]).clone();
            off.retain(|o| *o != keep);
        }
        let wanted = |o: &Output| display.config(&display_key(o), &o.name()).and_then(|c| c.mirror.clone()).filter(|k| !k.is_empty());
        let mut sources: Vec<(Output, Option<Output>)> = Vec::new();
        for o in &all {
            // (One switched off mirrors nothing, and nothing mirrors it.)
            let source = if off.contains(o) {
                None
            } else {
                wanted(o).and_then(|key| all.iter().find(|s| *s != o && !off.contains(s) && (display_key(s) == key || s.name() == key) && wanted(s).is_none()).cloned())
            };
            sources.push((o.clone(), source));
        }
        let mut changed = Vec::new();
        for (o, source) in &sources {
            let (mut is_off, was_off) = (off.contains(o), self.displays_off.contains(o));
            if crate::render::mirror_source(o) == *source && is_off == was_off {
                continue;
            }
            if is_off != was_off {
                // One that can't be switched off stays lit, so it stays
                // in the desktop (and under the lock screen, if locked):
                // never out of it, showing its last frame.
                if cleared != Some(o) && !self.set_output_on(o, !is_off) {
                    warn!(output = o.name(), "a display set to Off couldn't be switched off: it stays on");
                    off.retain(|x| x != o);
                    is_off = false;
                    if crate::render::mirror_source(o) == *source && !was_off {
                        continue;
                    }
                }
                info!(output = o.name(), off = is_off, "display switched off or on");
            }
            crate::render::set_mirror_source(o, source.clone());
            if is_off {
                self.ipc.end_display_captures(&o.name());
            }
            if source.is_some() || is_off {
                // Its windows go as an unplugged display's do, and come
                // back as it stops mirroring.
                if self.space.outputs().any(|x| x == o) {
                    self.display_leaving(o);
                }
                self.clear_leftover_fullscreen(o);
                self.space.unmap_output(o);
            } else {
                self.space.map_output(o, (0, 0));
            }
            info!(output = o.name(), mirrors = ?source.as_ref().map(|s| s.name()), "mirroring");
            changed.push(o.clone());
        }
        self.mirrors = sources.into_iter().filter(|(o, s)| s.is_some() || off.contains(o)).map(|(o, _)| o).collect();
        self.displays_off = off;
        // The built-in panel's backlight as the lid and its brightness
        // have it too: one switched on again behind a closed lid stays dark.
        self.sync_lid_panel();
        if changed.is_empty() {
            return false;
        }
        let pointer = self.pointer.current_location();
        fixup_positions(&mut self.space, &self.settings.display, pointer);
        let gone: Vec<Output> = changed.into_iter().filter(|o| self.mirrors.contains(o)).collect();
        self.swipe_displays_changed();
        self.move_auto_layers(&gone);
        self.saver_outputs_changed();
        true
    }

    /// Move the desktop and other layers that follow the main display,
    /// then fit windows to the displays still connected.
    pub fn follow_main_output(&mut self) {
        let Some(main) = self.main_output() else { return };
        let others: Vec<Output> = self.space.outputs().filter(|o| **o != main).cloned().collect();
        self.move_auto_layers(&others);
        self.rehome_windows();
    }

    /// Move layers that follow the main display, or keep them for the
    /// first display to return. Close named layers only on a lost output.
    pub fn move_auto_layers(&mut self, from: &[Output]) {
        let main = self.main_output();
        for output in from.iter().filter(|o| Some(*o) != main.as_ref()) {
            let gone = self.space.output_geometry(output).is_none();
            if gone {
                self.saver_display_gone(output);
            }
            let mut map = layer_map_for_output(output);
            let mut moving = Vec::new();
            let mut closing = Vec::new();
            for layer in map.layers() {
                if layer.user_data().get::<crate::shell::AutoOutput>().is_some() {
                    moving.push(layer.clone());
                } else if gone {
                    closing.push(layer.clone());
                }
            }
            // A returning output can reuse this map before the old bar
            // answers Closed. Release its space now.
            for layer in moving.iter().chain(&closing) {
                map.unmap_layer(layer);
            }
            drop(map);
            for layer in closing {
                layer.layer_surface().send_close();
            }
            if moving.is_empty() {
                continue;
            }
            let Some(main) = &main else {
                // The same connector can come back as a new Output.
                self.homeless_layers.extend(moving);
                continue;
            };
            let mut map = layer_map_for_output(main);
            for l in moving {
                if let Err(e) = map.map_layer(&l) {
                    warn!("can't move a layer surface to the main display: {e}");
                }
            }
            map.arrange();
            for l in map.layers() {
                l.layer_surface().send_pending_configure();
            }
        }
    }

    /// `name` changed from `old` to `new`: if it changed size, screens
    /// placed against its right or bottom edge move with that edge, so the
    /// arrangement keeps touching (a gap would trap the pointer); the rest
    /// keep their places.
    fn keep_neighbours(&mut self, name: &str, old: Rectangle<i32, Logical>, new: Rectangle<i32, Logical>) {
        let (dw, dh) = (new.size.w - old.size.w, new.size.h - old.size.h);
        let moves: Vec<(Output, (i32, i32))> = self
            .space
            .outputs()
            .filter(|o| o.name() != name && (dw, dh) != (0, 0))
            .filter_map(|o| {
                let g = self.space.output_geometry(o)?;
                let shift = (if g.loc.x == old.loc.x + old.size.w { dw } else { 0 }, if g.loc.y == old.loc.y + old.size.h { dh } else { 0 });
                (shift != (0, 0)).then(|| (o.clone(), (g.loc.x + shift.0, g.loc.y + shift.1)))
            })
            .collect();
        for (other, at) in moves {
            self.settings.display.config_mut(&display_key(&other), &other.name()).position = Some(at);
        }
        // Pin everything that is placed, so the row fallback can't
        // reshuffle (a display moved, not resized, too: the others stay).
        let placed: Vec<(Output, (i32, i32))> = self.space.outputs().filter_map(|o| Some((o.clone(), self.space.output_geometry(o)?.loc.into()))).collect();
        for (o, at) in placed {
            let entry = self.settings.display.config_mut(&display_key(&o), &o.name());
            entry.position.get_or_insert(at);
        }
    }

    /// A display's change saved (in Rescue, in the person's own
    /// settings) and, unless it is only of brightness, told to every
    /// client (`told_to_clients`).
    fn display_change_saved(&mut self, config: &OutputConfig) {
        if told_to_clients(config) {
            self.settings_changed();
        } else {
            self.settings_writer.save(self.rescue.as_ref().map_or(&self.settings, |r| &r.real));
        }
    }

    pub fn configure_output(&mut self, name: &str, config: OutputConfig) -> Result<(), String> {
        self.configure_output_request(name, config, None)
    }

    pub(crate) fn keep_display_trial(&mut self, name: &str, expected: [u8; 16], id: [u8; 16], conn: &std::rc::Rc<crate::ipc::Conn>) {
        let Some(output) = self.space.outputs().chain(&self.mirrors).find(|o| o.name() == name && attachment(o) == expected).cloned() else { return };
        let Some(at) = self.settings_writer.trials.iter().position(|t| t.name == name && t.attachment == expected && t.id == id && t.owned_by(conn)) else { return };
        let settings = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
        match self.settings_writer.trials[at].field {
            TrialField::Mode { .. } => {
                let live = output.current_mode().map(|m| protocol_mode(self.power.uncapped_mode(name, m)));
                if PreviewedMode::active(&output, settings, id, self.rescue.is_some(), live.as_ref()).is_none() {
                    return;
                }
                if let Some(choice) = output.user_data().get::<ModeChosen>() {
                    choice.preview.take();
                }
            }
            TrialField::Hdr(_) => {
                let hdr = settings.display.config(&display_key(&output), name).and_then(|c| c.hdr);
                if hdr != Some(true) || (self.rescue.is_none() && !crate::color::applied(&output).hdr) {
                    return;
                }
            }
        }
        self.settings_writer.trials.swap_remove(at);
        self.settings_writer.save(settings);
    }

    /// A re-exec drops the Preferences socket without running its alert's
    /// close handler. Use the same ownership checks as a timed Revert.
    pub(crate) fn display_trials_closed(&mut self, conn: &std::rc::Rc<crate::ipc::Conn>) {
        self.revert_display_trials(|t| t.owned_by(conn));
    }

    /// Local displays keep their live mode while Remote Desktop has them
    /// out of the layout. End their questions before that handoff.
    pub(crate) fn finish_local_display_trials(&mut self) {
        self.revert_display_trials(|t| t.name != olo_protocol::remote_desktop::OUTPUT);
    }

    fn revert_display_trials(&mut self, affected: impl Fn(&DisplayTrial) -> bool) -> bool {
        let count = self.settings_writer.trials.len();
        let lost: Vec<_> = self
            .settings_writer
            .trials
            .iter()
            .filter(|t| affected(t))
            .filter_map(|t| {
                let config = OutputConfig { hdr: matches!(t.field, TrialField::Hdr(_)).then_some(false), ..Default::default() };
                let preview = Some(ModePreview { id: t.id, revert: true });
                let edit = olo_protocol::OutputEdit::Configure { config, preview, refresh_only: false, source: None };
                Some((t.name.clone(), t.attachment, edit, t.owner.upgrade()?))
            })
            .collect();
        for (name, expected, edit, conn) in lost {
            if let Err(e) = self.edit_output(&name, expected, edit, &conn) {
                warn!("could not revert the preview on {name}: {e}");
            }
        }
        self.settings_writer.trials.len() < count
    }

    /// The old monitor is gone. Restore its saved choice without
    /// changing the mode of any monitor now on that port.
    pub(crate) fn remove_withdrawn_trials(&mut self) {
        let display = self.rescue.as_mut().map_or(&mut self.settings.display, |r| &mut r.real.display);
        let mut changed = false;
        self.settings_writer.trials.retain(|t| {
            if self.space.outputs().chain(&self.mirrors).any(|o| o.name() == t.name && attachment(o) == t.attachment) {
                return true;
            }
            changed |= t.restore(display);
            false
        });
        if changed {
            self.settings_changed();
        }
    }

    /// Check queued Display edits at the point where they take effect.
    /// The monitor or the writer can change while an answer is in flight.
    pub(crate) fn edit_output(&mut self, name: &str, expected: [u8; 16], edit: olo_protocol::OutputEdit, conn: &std::rc::Rc<crate::ipc::Conn>) -> Result<(), String> {
        use olo_protocol::{OutputEdit, settings_edit::CHANGED};

        let output = self.space.outputs().chain(&self.mirrors).find(|o| o.name() == name && expected != [0; 16] && attachment(o) == expected).cloned();
        let Some(output) = output else {
            // A dismissed question no longer has anything to restore.
            if matches!(edit, OutputEdit::Configure { preview: Some(ModePreview { revert: true, .. }), .. }) {
                return Ok(());
            }
            return Err(CHANGED.into());
        };
        let (config, preview, refresh_only, source) = match edit {
            OutputEdit::Brightness { level } => return self.set_output_brightness(name, level),
            OutputEdit::Configure { config, preview, refresh_only, source } => (config, preview, refresh_only, source),
        };
        if let Some(id) = source {
            let mirror = config.mirror.as_deref();
            let source = self.space.outputs().find(|s| **s != output && mirror.is_some_and(|key| s.name() == key || display_key(s) == key));
            if id == [0; 16] || source.is_none_or(|s| attachment(s) != id) {
                return Err(CHANGED.into());
            }
        }
        if refresh_only && let Some(mode) = &config.mode {
            // Rescue shows the settings to apply on exit. Its safe mode
            // on screen can have an entirely different resolution.
            let saved = self.rescue.as_ref().and_then(|r| waiting_mode(&output).or_else(|| r.real.display.config(&display_key(&output), name)?.mode));
            let current = saved.or_else(|| output.current_mode().map(protocol_mode));
            if current.is_none_or(|now| (now.width, now.height) != (mode.width, mode.height)) {
                return Err(CHANGED.into());
            }
        }
        if let Some(question) = preview {
            let trial = self.settings_writer.trials.iter().find(|t| t.attachment == expected && t.id == question.id);
            let hdr = config.hdr == Some(!question.revert) && config.mode.is_none();
            if question.revert && trial.is_none() {
                return Ok(());
            }
            if trial.is_some_and(|t| !t.owned_by(conn) || hdr != matches!(t.field, TrialField::Hdr(_))) {
                return if question.revert { Ok(()) } else { Err(CHANGED.into()) };
            }
            if hdr {
                let enabled = match &self.rescue {
                    Some(r) => r.real.display.config(&display_key(&output), name).and_then(|c| c.hdr) == Some(true),
                    None => crate::color::applied(&output).hdr,
                };
                if question.revert {
                    // An identified monitor can already have HDR saved.
                    if trial.is_some_and(|t| matches!(t.field, TrialField::Hdr(Some(true)))) {
                        self.keep_display_trial(name, expected, question.id, conn);
                        return Ok(());
                    }
                    if !enabled {
                        return Ok(());
                    }
                    return self.configure_output(name, OutputConfig { hdr: Some(false), ..Default::default() });
                }
                if enabled {
                    return if trial.is_some() { Ok(()) } else { Err(CHANGED.into()) };
                }
            }
        }
        self.apply_display_choice(name, config, preview, Some(conn))
    }

    pub(crate) fn configure_output_request(&mut self, name: &str, config: OutputConfig, mode_preview: Option<ModePreview>) -> Result<(), String> {
        self.apply_display_choice(name, config, mode_preview, None)
    }

    fn apply_display_choice(&mut self, name: &str, mut config: OutputConfig, mode_preview: Option<ModePreview>, owner: Option<&std::rc::Rc<crate::ipc::Conn>>) -> Result<(), String> {
        let output = self.space.outputs().chain(self.mirrors.iter()).find(|o| o.name() == name).cloned().ok_or_else(|| format!("no output named {name}"))?;
        // Even if the previous monitor appears on another port, keep the
        // choice here until this monitor reports its own identity.
        let pending = waiting_mode(&output);
        let waiting = guessed(&output) || pending.is_some();
        let mut preview = None;
        let mut restore = None;
        if let Some(question) = mode_preview {
            // In Rescue, Display edits the mode that will take effect on
            // exit. The safe mode on screen is independent of those edits.
            let settings = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
            // A second question can replace the first. Neither preview
            // becomes the saved fallback until the writer says Keep.
            let previous = self.settings_writer.trials.iter().find(|t| t.attachment == attachment(&output) && matches!(t.field, TrialField::Mode { .. }));
            if question.revert && owner.is_none() && previous.is_some() {
                return Ok(());
            }
            let live = output.current_mode().map(|m| protocol_mode(if owner.is_some() || previous.is_some() { self.power.uncapped_mode(name, m) } else { m }));
            let active = PreviewedMode::active(&output, settings, previous.map_or(question.id, |t| t.id), self.rescue.is_some(), live.as_ref());
            if question.revert {
                let Some(active) = active else { return Ok(()) };
                let (mode, saved) = if self.rescue.is_some() { (active.before, active.saved) } else { active.restore(&output) };
                config = OutputConfig { mode: Some(mode), ..Default::default() };
                restore = Some((saved, active.chosen));
            } else if let Some(tried) = config.mode.as_ref() {
                let mut first = match active {
                    Some(first) => first,
                    None => {
                        let key = if waiting { name.to_owned() } else { display_key(&output) };
                        let saved = if waiting { pending } else { settings.display.config(&key, name).and_then(|c| c.mode) };
                        let before = self.rescue.as_ref().and(saved.clone()).or(live).ok_or_else(|| format!("no current mode on {name}"))?;
                        PreviewedMode { id: question.id, key, tried: tried.clone(), before, saved, chosen: mode_chosen(&output), identified: false }
                    }
                };
                first.id = question.id;
                first.tried.clone_from(tried);
                preview = Some(first);
            }
        }
        let before = self.space.output_geometry(&output);
        // A choice in Preferences takes over immediately, including
        // while the accelerometer is waiting for its first stable reading.
        if config.rotation.is_some_and(|r| olo_protocol::ROTATIONS.contains(&r))
            && config.auto_rotate.is_none()
            && self.sensors.tablet
            && self.sensors.tilt.is_some()
            && self.sensor_panel().as_ref() == Some(&output)
        {
            config.auto_rotate = Some(false);
        }
        // Never the last display on switched off: it would come on anyway
        // (`apply_mirroring`), and its saved "off" switch it off later,
        // as soon as another is on.
        // (Nor the last one lit: a panel dark at the bottom of its
        // brightness doesn't count.)
        if config.enabled == Some(false) && !self.space.outputs().any(|o| *o != output && !self.dark_anyway(o)) {
            return Err(format!("{name} is the only display on, so it can't be switched off"));
        }
        let want = config.mode.as_ref().map(|mode| smithay::output::Mode { size: (mode.width, mode.height).into(), refresh: mode.refresh });
        if let Some(mode) = want
            && (restore.is_none() || self.rescue.is_none())
            && !self.backend_data.supports_mode(&output, mode)
        {
            return Err(format!("{name} doesn't offer {}×{} at {} Hz", mode.size.w, mode.size.h, f64::from(mode.refresh) / 1000.0));
        }
        let was = (output.current_mode(), self.backend_data.vrr(&output));
        let was_on = self.backend_data.output_on(&output);
        if config.vrr.is_some() && was.1.is_none() {
            return Err(format!("{name} can't vary its refresh rate"));
        }
        let update = |display: &mut olo_protocol::DisplaySettings| {
            if waiting {
                let mut rest = config.clone();
                rest.mode = None;
                if rest != OutputConfig::default() {
                    update_entry(display.outputs.entry(display_key(&output)).or_default(), &rest);
                }
            } else {
                let entry = display.config_mut(&display_key(&output), name);
                update_entry(entry, &config);
                if let Some((saved, _)) = &restore {
                    entry.mode.clone_from(saved);
                }
            }
        };
        let trial = owner.zip(mode_preview.filter(|q| !q.revert)).and_then(|(conn, q)| {
            let (key, field) = if let Some(m) = &preview {
                (m.key.clone(), TrialField::Mode { tried: m.tried.clone(), saved: m.saved.clone(), waiting })
            } else if config.hdr == Some(true) {
                let key = display_key(&output);
                let settings = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
                let saved = settings.display.config(&key, name).and_then(|c| c.hdr);
                (key, TrialField::Hdr(saved))
            } else {
                return None;
            };
            Some(DisplayTrial { owner: std::rc::Rc::downgrade(conn), name: name.to_owned(), attachment: attachment(&output), id: q.id, key, field })
        });
        let accepted = |preview, writer: &mut settings_writer::Writer| {
            // An explicit choice, even of the same value, supersedes the
            // earlier question. Leave it alone on a failed change.
            writer.trials.retain(|t| {
                t.name != name
                    || match t.field {
                        TrialField::Mode { .. } => config.mode.is_none(),
                        TrialField::Hdr(_) => config.hdr.is_none(),
                    }
            });
            if let Some(t) = trial {
                writer.trials.push(t);
            }
            let Some(mode) = config.mode.as_ref() else { return };
            // Only a successful choice, even of the same size, supersedes
            // the previous question.
            let choice = output.user_data().get_or_insert(ModeChosen::default);
            *choice.preview.borrow_mut() = preview;
            let chosen = restore.as_ref().is_none_or(|(_, chosen)| *chosen);
            if restore.is_none() || !chosen {
                choice.before_edit.take();
            }
            choice.waiting.set(waiting && chosen);
            if waiting || olo_protocol::is_connector_key(&display_key(&output)) {
                *choice.chosen.borrow_mut() = chosen.then(|| mode.clone());
            }
        };
        // In Rescue only change the settings to apply on exit.
        if let Some(r) = &mut self.rescue {
            update(&mut r.real.display);
            accepted(preview, &mut self.settings_writer);
            self.display_change_saved(&config);
            self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
            self.tell_usable_areas();
            return Ok(());
        }

        // Keep the live arrangement for a screen's return. Unmapping even
        // briefly would reorder unplaced screens and move their windows.
        // Leave the desktop alone until the driver accepts every change.
        let switching_off = config.enabled == Some(false) && !self.displays_off.contains(&output);
        let mut next = self.settings.display.clone();
        if switching_off {
            for o in self.space.outputs() {
                if let Some(g) = self.space.output_geometry(o) {
                    next.config_mut(&display_key(o), &o.name()).position.get_or_insert(g.loc.into());
                }
            }
            if next.main.is_none() {
                next.main = self.main_output().as_ref().map(display_key);
            }
        }
        update(&mut next);
        let saved = std::mem::replace(&mut self.settings.display, next);
        if let Some(mode) = want
            && was.0 != Some(mode)
        {
            if let Err(e) = self.backend_data.set_mode(&output, mode) {
                return Err(self.undo_configure(&output, saved, was, e));
            }
            self.backend_data.reset_buffers(&output);
        }
        if let Some(on) = config.vrr
            && let Err(e) = self.backend_data.set_vrr(&output, on)
        {
            return Err(self.undo_configure(&output, saved, was, e));
        }
        if (config.color_mode.is_some() || config.hdr.is_some() || config.sdr_nits.is_some())
            && let Err(e) = self.apply_color(&output)
        {
            return Err(self.undo_configure(&output, saved, was, e));
        }
        if switching_off && !self.set_output_on(&output, false) {
            return Err(self.undo_configure(&output, saved, was, format!("{name} couldn't be switched off, so it stays on")));
        }

        // Only an accepted choice can replace the mode to restore after Saver.
        accepted(preview, &mut self.settings_writer);
        if want.is_some() && crate::power::is_internal(name) {
            self.panel_mode_chosen(name);
        }
        if config.sdr_nits.is_some() {
            self.sdr_white_set(&output);
            if let Some(level) = self.level_of(&output) {
                self.brightness_chosen(name, level);
            }
        }
        if config.auto_rotate == Some(false) && self.sensor_panel().as_ref() == Some(&output) {
            self.sensors.turned = None;
        }
        self.apply_output_settings(&output);
        let needs_mirroring = self.mirrors.contains(&output) || entry_mirrors(&self.settings.display, &output) || config.enabled.is_some();
        let remapped = needs_mirroring && self.remap_mirrors(switching_off.then_some(&output));
        // Re-enabling an output takes effect during remapping.
        let now_on = self.backend_data.output_on(&output);
        let changed_displays = was.0.zip(output.current_mode()).is_some_and(|(old, new)| (old.size != new.size || was_on != now_on) && B::output_configuration_committed(self, &output, old, was_on));
        // Enabling a display that's already on can also change its size.
        // Keep its place and refit it when the layout stayed mapped.
        if let Some(old) = before.filter(|_| !remapped) {
            self.space.map_output(&output, old.loc);
            if let Some(new) = self.space.output_geometry(&output) {
                self.keep_neighbours(name, old, new);
            }
        } else if !changed_displays {
            if remapped {
                self.finish_mirroring();
            }
            self.follow_sensors();
            // A change of scale alone can end a slide too.
            self.swipe_displays_changed();
            self.display_change_saved(&config);
            self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
            self.tell_usable_areas();
            return Ok(());
        }
        self.display_change_saved(&config);
        if changed_displays {
            self.displays_settled();
            return Ok(());
        }
        self.refit_turned(&output, before);
        // (Its turning or its light may be wanted now, or no longer.)
        self.follow_sensors();
        // (A slide on it of another size ends.)
        self.swipe_displays_changed();
        Ok(())
    }

    /// Undo only the driver changes. The desktop and the file are still intact.
    fn undo_configure(&mut self, output: &Output, saved: olo_protocol::DisplaySettings, (mode, vrr): (Option<smithay::output::Mode>, Option<bool>), mut error: String) -> String {
        self.settings.display = saved;
        let mut failed = Vec::new();
        if let Some(mode) = mode
            && output.current_mode() != Some(mode)
        {
            match self.backend_data.set_mode(output, mode) {
                Ok(()) => self.backend_data.reset_buffers(output),
                Err(e) => failed.push(e),
            }
        }
        if let Some(on) = vrr
            && self.backend_data.vrr(output) != Some(on)
            && let Err(e) = self.backend_data.set_vrr(output, on)
        {
            failed.push(e);
        }
        if let Err(e) = self.apply_color(output) {
            failed.push(e);
        }
        if !failed.is_empty() {
            warn!(output = output.name(), ?failed, "could not restore display settings");
            error = format!("could not restore display settings: {error}");
            self.outputs_resized();
        }
        warn!(output = output.name(), error, "display change failed");
        error
    }

    /// A display's size changed (its mode, scale or rotation): the
    /// displays placed again, tiled and zoomed windows fitted to its new
    /// size and the rest kept in reach on it, and everyone told.
    pub fn outputs_resized(&mut self) {
        self.accents_dismiss();
        let pointer = self.pointer.current_location();
        fixup_positions(&mut self.space, &self.settings.display, pointer);
        self.rehome_windows();
        // (A slide on it is the width it was: ended.)
        self.swipe_displays_changed();
        self.lock_outputs_changed();
        self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
        self.tell_usable_areas();
    }

    /// `output`'s colours as its settings have them (Accurate or Vivid,
    /// HDR, SDR's white), drawn so from the next frame.
    pub fn apply_color(&mut self, output: &Output) -> Result<(), String> {
        let key = display_key(output);
        let config = self.settings.display.config(&key, &output.name()).unwrap_or_default();
        self.apply_display_color(output, &config)
    }

    pub(crate) fn apply_display_color(&mut self, output: &Output, config: &OutputConfig) -> Result<(), String> {
        // SDR's white, unless set: a built-in panel's as bright as its SDR
        // was (its full-screen light at the brightness it's at, as macOS
        // keeps it), else BT.2408's 203 cd/m². At 203 the ThinkPad's OLED,
        // at full brightness in SDR (656 cd/m²), looked far dimmer in HDR.
        // DRM sets up colour before the power worker reports backlights.
        // Start at this panel's saved level until the slider is available.
        let sdr_default = match (crate::power::is_internal(&output.name()), crate::color::of(output).and_then(|c| c.display.full_nits)) {
            (true, Some(full)) => {
                let level = self.power.brightness_for(&output.name()).unwrap_or_else(|| crate::power::starting_level(config.brightness.unwrap_or(1.0).clamp(0.0, 1.0)));
                (full as f32 * level).clamp(crate::color::MIN_SDR_NITS, crate::color::MAX_SDR_NITS)
            }
            _ => olo_protocol::color::SDR_NITS,
        };
        let mut sdr_nits = config.sdr_nits.unwrap_or(sdr_default);
        if self.power.dimmed && config.hdr == Some(true) && self.power.default_panel(&output.name()) {
            sdr_nits = crate::power::sdr_nits_at(crate::power::sdr_level(sdr_nits) * 0.3);
        }
        let applied = crate::color::Applied { mode: config.color_mode.unwrap_or_default(), hdr: config.hdr.unwrap_or(false), sdr_nits };
        let before = crate::color::drawing(output);
        if crate::color::apply(output, applied) {
            let now = crate::color::drawing(output);
            // (HDR before and after, its signal the same: only SDR's white
            // moved, as a slider is dragged.)
            let white_only =
                matches!((&before, &now), (crate::color::Drawing::Hdr { signal: a, .. }, crate::color::Drawing::Hdr { signal: b, .. }) if a.primaries == b.primaries && a.transfer == b.transfer);
            if white_only {
                tracing::debug!(output = output.name(), drawing = ?now, "SDR's white");
                self.backend_data.sdr_white_changed(output)?;
            } else {
                tracing::info!(output = output.name(), drawing = ?now, "colors");
                self.backend_data.color_changed(output)?;
            }
            // Programs told (wp_color_management_v1): HDR video, say,
            // drawn for the display as it is now.
            crate::color_management::output_changed(output);
        }
        Ok(())
    }

    // ---- settings ------------------------------------------------------

    /// Keep the ordering of SetSettings replies. Only a pager edit needs
    /// the companion file. Its write finishes before the new menu appears.
    pub(crate) fn save_pager_edit(&mut self, settings: Settings, conn: &std::rc::Rc<crate::ipc::Conn>) -> Option<olo_protocol::Reply> {
        use olo_protocol::Reply;
        use smithay::reexports::calloop::channel;
        let failed = || Reply::Error { message: "Could not save Deskbar widgets.".into() };
        if self.ipc.saving_pagers {
            return Some(failed());
        }
        let current = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
        // An app may have an unsaved draft, even on another workspace.
        // Send the actual choice back to the optimistic checkbox.
        let disabling_otalk = current.otalk_enabled() && settings.otalk_enabled == Some(false);
        if disabling_otalk && (self.ipc.otalk_in_use() || self.all_windows().iter().any(|window| window.alive() && olo_xdg::experimental::is_otalk_id(&window.app_id()))) {
            self.ipc.broadcast(Event::SettingsChanged { settings: self.told_settings() });
            return Some(Reply::Error { message: "Close all OTalk windows before turning off OTalk.".into() });
        }
        let Some(next) = settings.deskbar.pagers().filter(|p| !current.deskbar.pagers_omitted.0 && Some(p) != current.deskbar.pagers().as_ref()) else {
            self.set_settings(settings);
            return Some(Reply::Ok);
        };
        let (tx, rx) = channel::channel();
        let mut pending = Some((self.told_settings(), settings, conn.clone()));
        let Ok(listener) = self.handle.insert_source(rx, move |event, _, state| {
            let Some((before, settings, conn)) = pending.take() else { return };
            state.ipc.saving_pagers = false;
            state.ipc.disabling_otalk = false;
            if let channel::Event::Msg(Ok(())) = event {
                // The output scale, among other settings, can change
                // while the companion file is being written.
                let mut current = state.told_settings();
                match current.with_edit(&before, &settings) {
                    Ok(next) => {
                        if let Some(next) = next {
                            state.set_settings(next);
                        }
                        conn.send(&Reply::Ok);
                    }
                    Err(reason) => {
                        // The pager file is already on disk. Keep its
                        // contents and leave the conflicting edit alone.
                        current.deskbar.put_pagers(settings.deskbar.pagers());
                        state.set_settings(current);
                        conn.send(&Reply::Error { message: reason.into() });
                    }
                }
            } else {
                conn.send(&failed());
            }
        }) else {
            return Some(failed());
        };
        if std::thread::Builder::new()
            .name("save-pagers".into())
            .spawn(move || {
                let _ = tx.send(write_pagers(&next));
            })
            .is_err()
        {
            self.handle.remove(listener);
            return Some(failed());
        }
        self.ipc.saving_pagers = true;
        self.ipc.disabling_otalk = disabling_otalk;
        None
    }

    pub(crate) fn save_choice(&mut self, choice: settings_writer::Choice, conn: &std::rc::Rc<crate::ipc::Conn>) -> Option<olo_protocol::Reply> {
        use olo_protocol::Reply;
        use smithay::reexports::calloop::channel;
        let message = match choice {
            settings_writer::Choice::Chrome(_) => "Could not save the Chrome choice.",
            settings_writer::Choice::BrowserEngine(_) => "Could not save the Browser engine choice.",
        };
        let failed = move || Reply::Error { message: message.into() };
        let (tx, rx) = channel::channel();
        let mut waiting = Some(conn.clone());
        let Ok(listener) = self.handle.insert_source(rx, move |event, _, state| {
            let Some(conn) = waiting.take() else { return };
            state.settings_writer.choice_done();
            if let channel::Event::Msg(true) = event {
                let settings = state.rescue.as_mut().map_or(&mut state.settings, |r| &mut r.real);
                choice.apply(settings);
                state.ipc.broadcast(Event::SettingsChanged { settings: state.told_settings() });
                conn.send(&Reply::Ok);
            } else {
                conn.send(&failed());
            }
        }) else {
            return Some(failed());
        };
        let settings = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
        if let Err(e) = self.settings_writer.choose(settings, choice, tx) {
            self.handle.remove(listener);
            warn!("{message} {e}");
            return Some(failed());
        }
        None
    }

    /// A client's settings (Preferences'): applied and saved; in Olo
    /// Rescue, the person's own changed and saved, applied as it ends.
    pub fn set_settings(&mut self, mut settings: Settings) {
        keep_looks_current(&mut settings);
        let own = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
        keep_omitted_rex_settings(&mut settings, own);
        // Migrate older shortcuts into the profile the client kept or chose.
        settings.migrate();
        settings.keyboard.profiles_omitted.0 = false;
        self.put_choice(settings);
    }

    /// [`Self::set_settings`], with the keyboard's layout settled.
    pub(crate) fn put_settings(&mut self, mut settings: Settings) {
        let own = self.rescue.as_ref().map_or(&self.settings, |r| &r.real);
        keep_sensor_choices(&mut settings, own);
        settings.keyboard.keep_recorded(&own.keyboard);
        settings.keyboard.recorded_on.take_if(|waiting| waiting.is_empty());
        self.layout_choice += u64::from(crate::computer_layout::choice(&settings.keyboard) != crate::computer_layout::choice(&own.keyboard));
        // (Whether new displays are fitted is app_server's to say: a
        // client from before reads none and would send false.)
        settings.display.fits_new = own.display.fits_new;
        settings.tiling.modes = own.tiling.modes.clone();
        settings.tiling.main_places = own.tiling.main_places.clone();
        settings.tiling.layouts = own.tiling.layouts.clone();
        settings.tiling.main_counts = own.tiling.main_counts.clone();
        settings.tiling.auto.clear();
        // A successful settings edit can replace a monitor's resolution
        // before its EDID arrives. Ignore temporary changes made by Rescue.
        for output in self.displays_here() {
            if let Some(choice) = output.user_data().get::<ModeChosen>()
                && choice.chosen.borrow().is_some()
                && (choice.waiting.get() || display_key(output) == output.name())
                && own.display.outputs != settings.display.outputs
            {
                choice.before_edit.borrow_mut().get_or_insert_with(|| own.display.outputs.iter().filter_map(|(key, c)| c.mode.clone().map(|m| (key.clone(), m))).collect());
            }
        }
        if let Some(r) = &mut self.rescue {
            keep_brightness(&mut settings, &r.real);
            r.real = settings;
            self.settings_changed();
            self.check_offer();
            return;
        }
        // Apps that float always, or no longer (Preferences ▸ Windows):
        // their windows go by it at once, as Float Window ▸ Always has
        // them do.
        let (now, then) = (&self.settings.tiling.floating_apps, &settings.tiling.floating_apps);
        let changed: Vec<String> = now.iter().filter(|a| !then.contains(a)).chain(then.iter().filter(|a| !now.contains(a))).cloned().collect();
        let windows = self.apps_windows(&changed);
        self.apply_settings(settings);
        self.let_go(windows);
        self.settings_writer.save(&self.settings);
        self.check_offer();
    }

    /// `settings` live (all but their brightness, which is kept as it's
    /// set), from what's live now: only what changed is done again.
    pub fn apply_settings(&mut self, mut settings: Settings) {
        keep_brightness(&mut settings, &self.settings);
        self.apply_settings_with_modes(settings, false);
    }

    /// On leaving Rescue, apply Battery Saver to the restored display
    /// modes even if the power settings stayed the same. Rescue keeps
    /// backlight changes in the saved settings alongside the SDR white
    /// level chosen for when HDR returns.
    pub(crate) fn apply_settings_with_modes(&mut self, mut settings: Settings, modes_restored: bool) {
        // (Said by `rebind_keys`, never by who sent these.)
        settings.keyboard.command_keys = self.settings.keyboard.command_keys.clone();
        let mode_choices_changed = settings.power.modes != self.settings.power.modes;
        if settings.power.saver_percent != self.settings.power.saver_percent
            && let Some(tx) = &self.power.policy_tx
        {
            let _ = tx.send(crate::power_modes::Change::Threshold(settings.power.saver_percent));
        }
        let scale_changed = settings.display != self.settings.display;
        let main_changed = settings.display.main != self.settings.display.main;
        // (Smart gaps too: turned on, a tile alone there already lost its
        // margins only when something else moved it; tile-qa, seed 62.)
        let space_changed = (settings.tiling.gap, settings.tiling.margin, settings.tiling.smart_gaps) != (self.settings.tiling.gap, self.settings.tiling.margin, self.settings.tiling.smart_gaps);
        // A keymap takes milliseconds to build: only when they changed.
        let keyboard_changed = settings.keyboard != self.settings.keyboard;
        // The mice's speed and acceleration too: left out, the mouse speed
        // slider was saved and did nothing until app_server's next start
        // (Ben, 2026-11-01).
        // (And where libinput runs: on the loop or its own thread.)
        let pointer_changed = settings.touchpad != self.settings.touchpad
            || settings.mouse_speed != self.settings.mouse_speed
            || settings.mice != self.settings.mice
            || settings.input_thread != self.settings.input_thread;
        if settings.security.passwords.provides_op() != self.settings.security.passwords.provides_op() {
            olo_xdg::link_op_here(settings.security.passwords.provides_op());
        }
        if settings.keep_core != self.settings.keep_core {
            crate::realtime::keep_core(settings.keep_core);
        }
        // Fields app_server owns are recomputed, not taken from the client.
        settings.appearance.effective_theme = self.settings.appearance.effective_theme;
        settings.appearance.night_light_active = self.settings.appearance.night_light_active;
        // Tabs are laid out and drawn again (their cache keys on the cut title).
        crate::shell::deco::set_title_chars(settings.tab_title_chars);
        if settings.tiling.app_opacities() != self.settings.tiling.app_opacities() {
            crate::shell::set_app_opacity(settings.tiling.app_opacities());
        }
        set_unread_fade(settings.unread_dot_fade());
        // Twitcher looks its icons up again, in the new icon set; other
        // programs' icon theme is written in it (below: `update_appearance`).
        let icons_changed = olo_xdg::themes::set(settings.appearance.icons());
        let apps_changed = olo_xdg::experimental::set_otalk_enabled(settings.otalk_enabled());
        if icons_changed || apps_changed {
            crate::twitcher::theme_changed();
        }
        if settings.appearance.pointer() != self.settings.appearance.pointer() {
            self.choose_pointer(settings.appearance.pointer().to_owned());
        }
        if settings.tiling.default_mode != self.settings.tiling.default_mode
            || settings.tiling.layout != self.settings.tiling.layout
            || settings.tiling.main_place != self.settings.tiling.main_place
            || settings.tiling.main_count != self.settings.tiling.main_count
        {
            self.auto.changed();
        }
        // Group Windows on again for an app: its windows taken out by hand
        // go back in too.
        let regrouped: Vec<String> = self.settings.tiling.ungrouped_apps.iter().filter(|a| !settings.tiling.ungrouped_apps.contains(a)).cloned().collect();
        if settings.language != self.settings.language {
            self.bundle_language(&settings.language);
        }
        // A layout xkb couldn't load is tried again when it is chosen
        // again, and not at each step of a slider.
        if crate::computer_layout::choice(&settings.keyboard) != crate::computer_layout::choice(&self.settings.keyboard) {
            self.layout_refused = None;
        }
        let before = self.passwords_policy();
        // A share of a workspace past the end follows the last one.
        self.sight_changed |= settings.workspace_count != self.settings.workspace_count;
        // (Held as it changes: no tap, even if it is changed back.)
        if settings.keyboard.profile.hyper != self.settings.keyboard.profile.hyper {
            self.hyper.used();
        }
        // (As it changes, too: changed back, the count still starts again.)
        if settings.security.keys.touches() != self.settings.security.keys.touches() {
            self.security_key_taps.stopped();
        }
        self.settings = settings;
        let after = self.passwords_policy();
        if before != after {
            if before.olo != after.olo {
                self.end_auto_approve("changed password manager");
            }
            self.passwords_changed();
        }
        if !regrouped.is_empty() {
            self.regroup_apps(&regrouped);
        }
        self.bind_shortcuts();
        // Fewer workspaces: the windows on those gone join the last, and
        // a display showing one goes to it (with its windows).
        let last = self.settings.workspace_count.max(1) - 1;
        for w in self.parked.0.borrow().iter().filter(|w| w.meta().workspace.get().is_some_and(|ws| ws > last)) {
            w.meta().workspace.set(Some(last));
        }
        let past: Vec<Output> = self.space.outputs().filter(|o| self.showing_raw(o) > last).cloned().collect();
        for o in &past {
            self.switch_workspace_on(o, last);
        }
        if scale_changed {
            self.accents_dismiss();
            for o in self.space.outputs().cloned().collect::<Vec<_>>() {
                self.apply_output_settings(&o);
            }
            let pointer = self.pointer.current_location();
            fixup_positions(&mut self.space, &self.settings.display, pointer);
            self.lock_outputs_changed();
            if main_changed {
                self.follow_main_output();
            } else {
                self.rehome_windows();
            }
        }
        // Capping the refresh rate can send OutputsChanged. Finish placing
        // the displays first, then announce any change to mirroring.
        let remapped = scale_changed && self.remap_mirrors(None);
        if modes_restored {
            self.apply_restored_mode_choices();
        } else if mode_choices_changed {
            self.apply_mode_choices();
        }
        if scale_changed {
            if remapped {
                self.finish_mirroring();
            }
            // (A slide on a display set another way ends, though it may be
            // set back before the fingers lift.)
            self.swipe_displays_changed();
            self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
            self.tell_usable_areas();
        }
        if space_changed {
            self.tiling_space_changed();
        }
        if keyboard_changed {
            self.apply_input_settings();
        } else if pointer_changed {
            self.apply_pointer_settings();
        }
        self.update_appearance(true);
        // (A saver that runs locks by the new times.)
        self.time_saver_lock();
        // (The presence sensor watched only while a setting wants it.)
        self.presence_settings();
        self.headphones_settings();
    }

    pub(crate) fn start_pointer_worker(&mut self) {
        use smithay::reexports::calloop::channel;
        let (worker, results) = match crate::cursor::ThemeWorker::start() {
            Ok(pair) => pair,
            Err(e) => {
                warn!("could not start the cursor theme worker: {e}");
                return;
            }
        };
        let inserted = self.handle.insert_source(results, |event, _, state| {
            if let channel::Event::Msg((generation, look)) = event
                && state.cursor_worker.as_ref().is_some_and(|w| w.generation == generation)
            {
                crate::cursor::set_look(look);
                if B::IS_SESSION {
                    crate::toolkits::publish(state.settings.appearance.clone());
                }
                state.backend_data.wake(None);
            }
        });
        if let Err(e) = inserted {
            warn!("could not receive cursor themes: {e}");
            return;
        }
        self.cursor_worker = Some(worker);
        let wanted = self.settings.appearance.pointer().to_owned();
        if !wanted.is_empty() {
            self.choose_pointer(wanted);
        }
    }

    fn choose_pointer(&mut self, theme: String) {
        if let Some(worker) = &mut self.cursor_worker {
            worker.request(theme);
        }
    }

    /// Resolve Auto theme and the night-light schedule against the clock.
    /// Broadcasts when something changed (or when `force`).
    pub fn update_appearance(&mut self, force: bool) {
        let a = &self.settings.appearance;
        let in_night = a.night_light.in_window(local_minutes());
        let theme = match a.theme {
            ThemePreference::Light => ThemeMode::Light,
            ThemePreference::Dark => ThemeMode::Dark,
            ThemePreference::Auto => {
                if in_night {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                }
            }
        };
        let night = match a.night_light.mode {
            NightLightMode::Off => false,
            NightLightMode::On => true,
            NightLightMode::Scheduled => in_night,
        };
        let changed = theme != a.effective_theme || night != a.night_light_active;
        self.settings.appearance.effective_theme = theme;
        self.settings.appearance.night_light_active = night;
        let a = &self.settings.appearance;
        if (theme::set(a.palette()) || force) && B::IS_SESSION {
            crate::toolkits::publish(a.clone());
        }
        // A scheduled night shifting gradually: its warmth so far, and its
        // next step in a while (only while it shifts: no timer otherwise).
        let nl = &self.settings.appearance.night_light;
        let shift = if night { nl.shifting(local_seconds()) } else { None };
        let (target, minutes) = (nl.temperature, nl.gradual_minutes);
        let kelvin = night.then(|| shift.map_or(target as f64, |into| crate::night::shifted(target, into, minutes)));
        if kelvin != self.night_light || self.white_point.is_none() {
            // (Its first step, or the night's end, fades as ever.)
            let step = shift.is_some() && self.night_light.is_some();
            self.night_light = kelvin;
            self.set_night_light(kelvin, step);
        }
        match (shift, self.night_shift.is_some()) {
            (Some(_), false) => {
                let every = crate::night::shift_every(target, minutes);
                let timer = smithay::reexports::calloop::timer::Timer::from_duration(every);
                self.night_shift = self
                    .handle
                    .insert_source(timer, |_, _, state| {
                        state.night_shift = None;
                        state.update_appearance(false);
                        smithay::reexports::calloop::timer::TimeoutAction::Drop
                    })
                    .ok();
            }
            (None, true) => {
                if let Some(t) = self.night_shift.take() {
                    self.handle.remove(t);
                }
            }
            _ => {}
        }
        if changed || force {
            self.ipc.broadcast(Event::SettingsChanged { settings: self.told_settings() });
        }
    }

    /// Push touchpad and keyboard settings into libinput / xkb.
    pub fn apply_input_settings(&mut self) {
        let k = self.settings.keyboard.clone();
        self.own_keymap();
        if let Some(keyboard) = self.seat.get_keyboard() {
            // A new keymap starts with every lock off.
            let was = keyboard.modifier_state().num_lock;
            // (Built only for a new layout: every step of the repeat
            // rate's slider built it again and sent it to every program.)
            let layout = [k.layout.clone(), k.variant.clone(), k.options.clone()];
            let starting = !std::mem::replace(&mut self.keymap_built, true);
            if starting || (self.layout_in_use != layout && self.layout_refused.as_ref() != Some(&layout)) {
                let mut changed = starting;
                match keyboard.set_xkb_config(self, xkb_config(&k)) {
                    Ok(()) => {
                        (self.layout_in_use, self.layout_refused) = (layout, None);
                        changed = true;
                    }
                    // (xkb has said why itself, on stderr. The layout in
                    // use stays, and there is none yet at the start.)
                    Err(e) => {
                        warn!(?e, layout = k.layout, variant = k.variant, "can't load the keyboard layout");
                        self.layout_refused = Some(layout);
                        let us = KeyboardSettings { options: k.options.clone(), ..Default::default() };
                        if starting {
                            match keyboard.set_xkb_config(self, xkb_config(&us)) {
                                Ok(()) => self.layout_in_use = [us.layout, us.variant, us.options],
                                Err(e) => warn!(?e, "can't load a US keyboard layout with these options either"),
                            }
                        }
                    }
                }
                if changed {
                    self.own_keymap_changed();
                    self.read_letters();
                    self.remote_layout_changed();
                }
            }
            self.name_recorded();
            keyboard.change_repeat_info(self.settings.keyboard.repeat_rate_hz, self.settings.keyboard.repeat_delay_ms);
            // Num Lock as set at start and when the setting changes;
            // otherwise as the Num Lock key last left it.
            let want = match self.num_lock_applied {
                Some(applied) if applied == k.num_lock => was,
                _ => k.num_lock,
            };
            self.num_lock_applied = Some(k.num_lock);
            let mut mods = keyboard.modifier_state();
            if mods.num_lock != want {
                mods.num_lock = want;
                keyboard.set_modifier_state(mods);
            }
            // The focused client keeps its own lock state until told,
            // even across the keymap just sent.
            keyboard.advertise_modifier_state(self);
            self.backend_data.update_led_state(keyboard.led_state());
        }
        // The layout's accents, and app_server as the input method while
        // they may show (`accents`).
        self.accents_settings_changed();
        self.apply_pointer_settings();
    }

    /// Push the touchpad's and mice's settings into libinput.
    pub fn apply_pointer_settings(&mut self) {
        let t = &self.settings.touchpad;
        self.pacer.momentum.length = if t.momentum { t.glide.clamp(0.25, 3.0) } else { 0.0 };
        self.backend_data.apply_input_settings(&self.settings);
    }
}

/// The keyboard's layout as xkb takes it. Its names are C strings: one with
/// a zero in it, from a client, would end app_server. xkb is asked for one
/// it doesn't have instead.
pub(crate) fn xkb_config(k: &KeyboardSettings) -> smithay::input::keyboard::XkbConfig<'_> {
    fn whole(name: &str) -> &str {
        if name.contains('\0') { "?" } else { name }
    }
    let options = whole(&k.options);
    smithay::input::keyboard::XkbConfig { layout: whole(&k.layout), variant: whole(&k.variant), options: (!options.is_empty()).then(|| options.to_owned()), ..Default::default() }
}

/// Preferences' rotation (the picture turned clockwise, as macOS labels
/// it) as a wl_output transform (which turns counter-clockwise).
pub fn rotation_transform(degrees: u16) -> smithay::utils::Transform {
    use smithay::utils::Transform;
    match degrees {
        90 => Transform::_270,
        180 => Transform::_180,
        270 => Transform::_90,
        _ => Transform::Normal,
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    /// Turning a display's touch off is kept; on again, nothing is (the
    /// default); other changes leave it be.
    #[test]
    fn touch_kept_only_when_off() {
        let mut entry = OutputConfig::default();
        update_entry(&mut entry, &OutputConfig { touch: Some(false), ..Default::default() });
        assert_eq!(entry.touch, Some(false));
        update_entry(&mut entry, &OutputConfig { scale: Some(2.0), ..Default::default() });
        assert_eq!(entry.touch, Some(false));
        update_entry(&mut entry, &OutputConfig { touch: Some(true), ..Default::default() });
        assert_eq!(entry.touch, None);
    }

    #[test]
    fn old_terminal_app_ids_are_olos() {
        let mut s = Settings::default();
        s.keyboard.terminal_apps = ["tabula.terminal", "olo.terminal", "foot"].map(String::from).to_vec();
        adopt_old_app_ids(&mut s);
        assert_eq!(s.keyboard.terminal_apps, ["olo.terminal", "foot"]);
    }

    #[test]
    fn deskbar_place_survives_a_client_that_predates_it() {
        use olo_protocol::deskbar::Spot;
        let mut current = Settings::default();
        current.deskbar.place = Some(Spot::Bottom);
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.deskbar.spot()
        };
        // An older Deskbar folding itself away sends its settings without the place: Deskbar stays where it was put.
        let mut old = serde_json::to_value(&current).unwrap();
        old["deskbar"].as_object_mut().unwrap().remove("place");
        old["deskbar"]["folded"] = serde_json::json!(true);
        assert_eq!(set(old), Spot::Bottom);
        // A newer Preferences moving it: moved.
        let mut moved = serde_json::to_value(&current).unwrap();
        moved["deskbar"]["place"] = serde_json::json!("top-left");
        assert_eq!(set(moved), Spot::TopLeft);
    }

    /// The ASUS display key, once turned on, stays on when a program
    /// built before it saves the whole settings (every kit app does), and
    /// goes off when the person, Defaults or Revert say so (Preferences
    /// sends `false` itself: an explicit one is honoured).
    #[test]
    fn the_asus_display_key_survives_a_client_that_predates_it() {
        let mut current = Settings::default();
        current.keyboard.asus_display_key = Some(true);
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.keyboard.asus_display_key()
        };
        let mut old = serde_json::to_value(&current).unwrap();
        old["keyboard"].as_object_mut().unwrap().remove("asus_display_key");
        assert!(set(old), "an older client's save keeps it on");
        let mut off = serde_json::to_value(&current).unwrap();
        off["keyboard"]["asus_display_key"] = serde_json::json!(false);
        assert!(!set(off), "the person turned it off");
    }

    /// A cursor theme chosen stays chosen when a program built before the
    /// choice existed saves the settings (Tracker grouping its windows,
    /// Deskbar folding: every kit app writes the whole settings back),
    /// while Olo's own chosen, Preferences' Defaults and Revert from a
    /// settings file from before it reset it.
    #[test]
    fn pointer_theme_survives_a_client_that_predates_it() {
        let mut current = Settings::default();
        current.appearance.pointer = Some("Adwaita".into());
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.appearance.pointer.expect("kept or chosen")
        };
        let mut old = serde_json::to_value(&current).unwrap();
        old["appearance"].as_object_mut().unwrap().remove("pointer");
        assert_eq!(set(old), "Adwaita");
        let mut olo = serde_json::to_value(&current).unwrap();
        olo["appearance"]["pointer"] = serde_json::json!("");
        assert_eq!(set(olo), "");
        assert_eq!(set(serde_json::to_value(Settings::default()).unwrap()), "");
        let mut loaded_old: Settings = serde_json::from_str(r#"{"appearance":{"glow_seconds":5}}"#).unwrap();
        assert_eq!(loaded_old.appearance.pointer, None);
        normalize_loaded_settings(&mut loaded_old);
        assert_eq!(set(serde_json::to_value(&loaded_old).unwrap()), "");
    }

    /// The password lock's delay is told to Preferences when the settings
    /// file is from before it. Without it, Preferences takes this app_server
    /// for an older one, and 5 seconds chosen there become a minute. A client
    /// built before the delay saves the settings without it, and it stays.
    #[test]
    fn the_password_locks_delay_survives_an_older_file_and_an_older_client() {
        let mut current: Settings = serde_json::from_str(r#"{"screen_saver":{"lock":true,"run_minutes":4,"lock_minutes":5}}"#).unwrap();
        normalize_loaded_settings(&mut current);
        assert_eq!(serde_json::to_value(&current).unwrap()["screen_saver"]["lock_delay_seconds"], 60);
        current.screen_saver.set_lock_delay(5);
        let mut old = serde_json::to_value(&current).unwrap();
        old["screen_saver"].as_object_mut().unwrap().remove("lock_delay_seconds");
        old["screen_saver"]["module"] = serde_json::json!("Lens");
        let olo_protocol::Request::SetSettings { settings: mut sent } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": old })).unwrap() else {
            panic!("expected SetSettings");
        };
        keep_omitted_rex_settings(&mut sent, &current);
        assert_eq!((sent.screen_saver.module.as_str(), sent.screen_saver.lock_delay()), ("Lens", 5));
    }

    /// Three fingers for workspaces and natural swiping off stay so when
    /// a client built before them saves the settings (a Preferences pane
    /// of an older build, Deskbar folding: each writes the whole settings
    /// back), each kept on its own, while a newer Preferences setting them
    /// back to 4 fingers and natural is followed. Omitted read as the
    /// defaults would put back 4 and natural behind the person's back.
    #[test]
    fn swipe_choices_survive_a_client_that_predates_them() {
        let mut current = Settings::default();
        (current.touchpad.workspace_swipe, current.touchpad.natural_swipe) = (Some(3), Some(false));
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            (s.touchpad.workspace_fingers(), s.touchpad.natural_swiping())
        };
        let without = |keys: &[&str]| {
            let mut wire = serde_json::to_value(&current).unwrap();
            let touchpad = wire["touchpad"].as_object_mut().unwrap();
            keys.iter().for_each(|k| _ = touchpad.remove(*k));
            touchpad.insert("tap_to_click".into(), serde_json::json!(false));
            wire
        };
        assert_eq!(set(without(&["workspace_swipe", "natural_swipe"])), (3, false), "an older client's save reset the swipes");
        // One said, the other left out: each on its own.
        let mut one = without(&["natural_swipe"]);
        one["touchpad"]["workspace_swipe"] = serde_json::json!(4);
        assert_eq!(set(one), (4, false));
        let mut other = without(&["workspace_swipe"]);
        other["touchpad"]["natural_swipe"] = serde_json::json!(true);
        assert_eq!(set(other), (3, true));
        // Both said, as the defaults: followed.
        let mut defaults = without(&[]);
        (defaults["touchpad"]["workspace_swipe"], defaults["touchpad"]["natural_swipe"]) = (serde_json::json!(4), serde_json::json!(true));
        assert_eq!(set(defaults), (4, true));
    }

    #[test]
    fn deskbar_place_defaults_and_revert_reset_while_older_client_keeps_place() {
        use olo_protocol::deskbar::Spot;
        let mut current = Settings::default();
        current.deskbar.place = Some(Spot::Bottom);

        // An older payload that omits the whole `deskbar` object keeps current place.
        let olo_protocol::Request::SetSettings { settings: mut omitted_obj } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": {} })).unwrap() else {
            panic!("expected SetSettings");
        };
        assert_eq!(omitted_obj.deskbar.place, None);
        keep_omitted_rex_settings(&mut omitted_obj, &current);
        assert_eq!(omitted_obj.deskbar.place, Some(Spot::Bottom));

        // Preferences' Defaults sends `Settings::default().deskbar`: must reset Bottom -> TopRight.
        let mut defaults = Settings::default();
        let defaults_wire = serde_json::to_value(&defaults).unwrap();
        let olo_protocol::Request::SetSettings { settings: mut defaults_in } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": defaults_wire })).unwrap() else {
            panic!("expected SetSettings");
        };
        keep_omitted_rex_settings(&mut defaults_in, &current);
        assert_eq!(defaults_in.deskbar.place, Some(Spot::TopRight));
        keep_omitted_rex_settings(&mut defaults, &current);
        assert_eq!(defaults.deskbar.place, Some(Spot::TopRight));

        // Preferences' Revert from an older app_server.json without `place`:
        // normalize_loaded_settings makes `initial.deskbar.place` explicit so Revert resets Bottom -> TopRight.
        let mut loaded_old: Settings = serde_json::from_str(r#"{"deskbar":{"folded":false}}"#).unwrap();
        assert_eq!(loaded_old.deskbar.place, None);
        normalize_loaded_settings(&mut loaded_old);
        assert_eq!(loaded_old.deskbar.place, Some(Spot::TopRight));
        let revert_wire = serde_json::to_value(&loaded_old).unwrap();
        let olo_protocol::Request::SetSettings { settings: mut revert_in } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": revert_wire })).unwrap() else {
            panic!("expected SetSettings");
        };
        keep_omitted_rex_settings(&mut revert_in, &current);
        assert_eq!(revert_in.deskbar.place, Some(Spot::TopRight));
    }

    #[test]
    fn deskbar_unfolds_when_loaded_or_moved_off_top_right() {
        use olo_protocol::deskbar::Spot;

        // Older settings files saying `folded: true` stay folded only at TopRight.
        for (wire, spot, expect_folded) in [
            ("top-right", Spot::TopRight, true),
            ("top-left", Spot::TopLeft, false),
            ("bottom-right", Spot::BottomRight, false),
            ("bottom-left", Spot::BottomLeft, false),
            ("top", Spot::Top, false),
            ("bottom", Spot::Bottom, false),
        ] {
            let json = format!(r#"{{"deskbar":{{"place":"{wire}","folded":true}}}}"#);
            let mut loaded: Settings = serde_json::from_str(&json).unwrap();
            normalize_loaded_settings(&mut loaded);
            assert_eq!(loaded.deskbar.place, Some(spot));
            assert_eq!(loaded.deskbar.folded, expect_folded, "loaded folded for {spot:?}");
        }

        // Moving a folded TopRight Deskbar to any other spot unfolds it so saved
        // settings never persist `folded: true` where folding is off.
        let mut current = Settings::default();
        current.deskbar.place = Some(Spot::TopRight);
        current.deskbar.folded = true;
        for spot in Spot::ALL {
            let mut moved = current.clone();
            moved.deskbar.place = Some(spot);
            keep_omitted_rex_settings(&mut moved, &current);
            assert_eq!(moved.deskbar.folded, spot == Spot::TopRight, "moved folded for {spot:?}");
        }
    }

    #[test]
    fn mouse_natural_scrolling_survives_a_client_that_predates_it() {
        let mut current = Settings::default();
        current.touchpad.natural_scroll = true;
        current.touchpad.mouse_natural_scroll = Some(false);
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.touchpad.mouse_natural()
        };
        // An older Preferences changing the touchpad's speed sends its
        // settings without it: the wheel still scrolls the usual way.
        let mut old = serde_json::to_value(&current).unwrap();
        old["touchpad"].as_object_mut().unwrap().remove("mouse_natural_scroll");
        old["touchpad"]["speed"] = serde_json::json!(0.3);
        assert!(!set(old));
        // A newer one turning it on: on.
        let mut on = serde_json::to_value(&current).unwrap();
        on["touchpad"]["mouse_natural_scroll"] = serde_json::json!(true);
        assert!(set(on));
    }

    #[test]
    fn drag_key_survives_a_client_that_predates_it() {
        let mut current = Settings::default();
        current.keyboard.drag_windows = Some(olo_protocol::DragKey::Alt);
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.keyboard.drag_key()
        };
        // An older Preferences changing the key repeat sends its settings without it: Alt still drags windows.
        let mut old = serde_json::to_value(&current).unwrap();
        old["keyboard"].as_object_mut().unwrap().remove("drag_windows");
        old["keyboard"]["repeat_delay_ms"] = serde_json::json!(250);
        assert_eq!(set(old), olo_protocol::DragKey::Alt);
        // A newer one turning it off: off.
        let mut off = serde_json::to_value(&current).unwrap();
        off["keyboard"]["drag_windows"] = serde_json::json!("off");
        assert_eq!(set(off), olo_protocol::DragKey::Off);
    }

    #[cfg(feature = "udev")]
    fn set_keyboard(rig: &mut crate::test_panels::Rig, settings: serde_json::Value) -> KeyboardSettings {
        use olo_protocol::{Reply, Request};
        let (conn, _peer) = crate::ipc::Conn::test_pair();
        let request: Request = serde_json::from_value(serde_json::json!({"type": "set_settings", "settings": settings})).unwrap();
        assert_eq!(rig.state.handle_ipc(request, &conn), Some(Reply::Ok));
        let k = rig.state.told_settings().keyboard;
        crate::test_panels::settled();
        let disk = load_settings().keyboard;
        assert_eq!((&disk.profile, &disk.profiles), (&k.profile, &k.profiles));
        k
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_guarded_edit_keeps_newer_settings_through_a_pager_save() {
        use crate::test_panels::{Rig, isolated, ready};
        use olo_protocol::{Reply, Request, deskbar::{Measure, Widget}, shortcuts::{KeyboardProfile, Platform}};
        use std::{io::BufRead, os::fd::AsRawFd};

        isolated("desktop::settings_tests::a_guarded_edit_keeps_newer_settings_through_a_pager_save", || {
            let mut rig = Rig::start();
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let edit = |before: Settings, next: Settings| {
                let request = Request::EditSettings { before: Box::new(before), settings: Box::new(next) };
                serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap()
            };
            let before = rig.state.told_settings();
            let mut next = before.clone();
            next.tip_delay_ms = 458;
            let mut elsewhere = before.clone();
            elsewhere.display.scale = 1.5;
            elsewhere.keyboard.profile = KeyboardProfile::builtin(Platform::Beos);
            rig.state.set_settings(elsewhere);
            assert_eq!(rig.state.handle_ipc(edit(before.clone(), next), &conn), Some(Reply::Ok));
            let now = rig.state.told_settings();
            assert_eq!((now.display.scale, now.keyboard.profile.platform, now.tip_delay_ms), (1.5, Platform::Beos, 458));

            let mut stale = before.clone();
            stale.tip_delay_ms = 599;
            stale.clock.twenty_four_hour = !before.clock.twenty_four_hour;
            assert!(matches!(rig.state.handle_ipc(edit(before, stale), &conn), Some(Reply::Error { .. })));
            assert_eq!(rig.state.told_settings(), now);

            let mut pager = now.clone();
            pager.deskbar.widgets.push(Widget::new(738, Measure::WorkspacePager));
            assert_eq!(rig.state.handle_ipc(edit(now.clone(), pager), &conn), None);
            // The worker can finish, but the loop has not applied its reply yet.
            let mut moved = now;
            moved.display.scale = 2.0;
            rig.state.set_settings(moved);
            rig.until("the pager edit did not finish", |_| ready(peer.as_raw_fd(), 0));
            let mut answer = String::new();
            std::io::BufReader::new(peer).read_line(&mut answer).unwrap();
            assert_eq!(serde_json::from_str::<Reply>(&answer).unwrap(), Reply::Ok);
            let latest = rig.state.told_settings();
            assert_eq!(latest.display.scale, 2.0);
            assert!(latest.deskbar.widgets.iter().any(|w| w.id == 738 && w.is_pager()));
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn older_settings_keep_the_active_and_saved_keyboard_profiles() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::shortcuts::{HyperKey, KeyboardProfile, Platform};
        use serde_json::json;

        isolated("desktop::settings_tests::older_settings_keep_the_active_and_saved_keyboard_profiles", || {
            let mut rig = Rig::start();
            let mut original = rig.state.told_settings();
            let k = &mut original.keyboard;
            k.profile.hyper.key = HyperKey::CapsLock;
            k.save_profile_as("Mine");
            k.profile.hyper.key = HyperKey::Menu;
            k.save_profile_as("Work");
            let (active, saved) = (k.profile.clone(), k.profiles.clone());
            rig.state.set_settings(original);
            let mut set = |settings| set_keyboard(&mut rig, settings);
            let old = set(json!({"keyboard": {"repeat_delay_ms": 250}}));
            assert_eq!(old.repeat_delay_ms, 250);
            assert_eq!((&old.profile, &old.profiles), (&active, &saved));
            let absent = set(json!({}));
            assert_eq!((&absent.profile, &absent.profiles), (&active, &saved));

            // A shortcut from before profiles belongs to the active one.
            let edited = set(json!({"shortcuts": {"lock": ["Ctrl+Cmd+L"]}}));
            assert_eq!(edited.profile.shortcuts["lock"], ["Ctrl+Cmd+L"]);
            assert_eq!((&edited.profile.name, edited.profile.hyper), (&active.name, active.hyper));
            assert_eq!(edited.profiles, [saved[0].clone(), edited.profile.clone()]);

            // Clients can select a platform and clear the list independently.
            let windows = KeyboardProfile::builtin(Platform::Windows);
            let picked = set(json!({"keyboard": {"profile": windows}}));
            assert_eq!((&picked.profile, picked.profiles), (&windows, edited.profiles));
            let back = set(json!({"keyboard": {"profile": edited.profile}}));
            assert_eq!(back.profile, edited.profile);
            let cleared = set(json!({"keyboard": {"profiles": []}, "shortcuts": {}}));
            assert_eq!(cleared.profile, edited.profile);
            assert!(cleared.profiles.is_empty());
            let repeated = set(json!({"keyboard": {"profiles": [], "command_key": true}, "shortcuts": {}}));
            assert_eq!(repeated.profile, edited.profile);
            assert!(repeated.profiles.is_empty());
            let same = set(json!({"keyboard": {"profiles": [], "caps_lock_control": true, "find_on_command_tap": false}, "shortcuts": {"lock": ["Ctrl+Cmd+L"]}}));
            assert_eq!(same.profile, edited.profile);
            assert!(same.profiles.is_empty());
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_legacy_shortcut_keeps_an_inactive_customized_profile() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::shortcuts::{HyperKey, KeyboardProfile, Platform};
        use serde_json::json;

        isolated("desktop::settings_tests::a_legacy_shortcut_keeps_an_inactive_customized_profile", || {
            let mut rig = Rig::start();
            let mut original = rig.state.told_settings();
            let k = &mut original.keyboard;
            k.profile.hyper.key = HyperKey::Menu;
            k.profile.shortcuts.insert("screenshot".into(), vec!["Cmd+F8".into()]);
            k.profile_changed();
            assert_eq!(k.profile.name, "Mac (Customized)");
            let saved = k.profile.clone();
            rig.state.set_settings(original);
            let mac = KeyboardProfile::builtin(Platform::Mac);
            let stock = set_keyboard(&mut rig, json!({"keyboard": {"profile": mac}}));
            assert_eq!(stock.profile, mac);
            assert_eq!(stock.profiles, std::slice::from_ref(&saved));

            let edited = set_keyboard(&mut rig, json!({"shortcuts": {"lock": ["Ctrl+Cmd+L"]}}));
            assert_eq!(edited.profile.shortcuts["lock"], ["Ctrl+Cmd+L"]);
            assert_ne!(edited.profile.name, saved.name);
            assert_eq!(edited.profiles, [saved, edited.profile.clone()]);
            let back = set_keyboard(&mut rig, json!({"keyboard": {"profile": mac}}));
            assert_eq!(back.profile, mac);
            assert_eq!(back.profiles, edited.profiles);

            // Another edit from stock must also keep the first numbered copy.
            let again = set_keyboard(&mut rig, json!({"shortcuts": {"lock": ["Ctrl+Cmd+K"]}}));
            assert_eq!(again.profiles.len(), 3);
            assert!(again.profiles.starts_with(&back.profiles));
            assert_eq!(again.profiles[2], again.profile);
        });
    }

    /// A program still running from an older release (Deskbar, as it folds)
    /// sends all the settings it knows. That turned the Hyper key off in
    /// the profile in use and in every saved one.
    #[test]
    fn hyper_keys_survive_a_client_that_predates_them() {
        use olo_protocol::shortcuts::{Hyper, HyperKey, HyperTap, KeyboardProfile, Platform};
        let mut current = Settings::default();
        let k = &mut current.keyboard;
        k.profile.hyper = Hyper { key: HyperKey::CapsLock, tap: HyperTap::Escape, ..Default::default() };
        k.save_profile_as("Mine");
        k.profile.hyper = Hyper { key: HyperKey::Menu, shift: true, ..Default::default() };
        k.save_profile_as("Work");
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.keyboard
        };
        let mut old = serde_json::to_value(&current).unwrap();
        let k = &mut old["keyboard"];
        k["repeat_delay_ms"] = serde_json::json!(250);
        k["profile"].as_object_mut().unwrap().remove("hyper").unwrap();
        for p in k["profiles"].as_array_mut().unwrap() {
            p.as_object_mut().unwrap().remove("hyper").unwrap();
        }
        assert_eq!(set(old.clone()), KeyboardSettings { repeat_delay_ms: 250, ..current.keyboard.clone() });
        // Windows picked there: it comes with none.
        old["keyboard"]["profile"] = serde_json::to_value(KeyboardProfile::builtin(Platform::Windows)).unwrap();
        old["keyboard"]["profile"].as_object_mut().unwrap().remove("hyper").unwrap();
        let windows = set(old);
        assert_eq!((windows.profile, windows.profiles), (KeyboardProfile::builtin(Platform::Windows), current.keyboard.profiles.clone()));
        // A client that knows of it turns it off, as Defaults does.
        let mut off = current.clone();
        off.keyboard.profile.hyper.key = HyperKey::Off;
        off.keyboard.profile_changed();
        for off in [off, Settings::default()] {
            assert_eq!(set(serde_json::to_value(&off).unwrap()), off.keyboard);
        }
    }

    #[test]
    fn hot_corners_survive_a_client_that_predates_them() {
        use olo_protocol::{Corner, CornerAction, CornerUse};
        let mut current = Settings::default();
        current.set_corner_use(Corner::BottomLeft, Some(CornerUse::Action(CornerAction::AppOverview)));
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s
        };
        // An older Preferences changing the workspaces sends its settings without them: the corner stays.
        let mut old = serde_json::to_value(&current).unwrap();
        old.as_object_mut().unwrap().remove("hot_corners");
        old["workspace_count"] = serde_json::json!(6);
        assert_eq!(set(old.clone()).corner_use(Corner::BottomLeft), Some(CornerUse::Action(CornerAction::AppOverview)));
        // An old Screen Saver pane takes over the corner. Clearing it
        // must not bring back a hidden action, even after a restart.
        let mut loaded = current.clone();
        loaded.screen_saver.fade_now = Some(Corner::BottomLeft);
        old["screen_saver"] = serde_json::to_value(&loaded.screen_saver).unwrap();
        normalize_loaded_settings(&mut loaded);
        for mut settings in [set(old), loaded] {
            assert_eq!(settings.corner_use(Corner::BottomLeft), Some(CornerUse::StartScreenSaver));
            settings.screen_saver.fade_now = None;
            assert_eq!(settings.corner_use(Corner::BottomLeft), None);
        }
        // A newer one clearing it: cleared.
        let mut cleared = serde_json::to_value(&current).unwrap();
        cleared["hot_corners"] = serde_json::json!({});
        assert_eq!(set(cleared).corner_use(Corner::BottomLeft), None);
    }

    /// An app that saves all its settings can't add,
    /// change or remove the person's commands, and never reads them.
    #[cfg(feature = "udev")]
    #[test]
    fn command_shortcuts_stay_apart_from_the_settings() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{
            Reply, Request,
            shortcuts::{CommandShortcut, Keys},
        };

        isolated("desktop::settings_tests::command_shortcuts_stay_apart_from_the_settings", || {
            let speak = CommandShortcut { name: "Speak".into(), command: "/bin/true --voice 'secret arg'".into(), keys: vec!["Cmd+Q".into()], recorded_on: Some(Vec::new()), ..Default::default() };
            let cmd_q = "Cmd+Q".parse::<Keys>().unwrap().first;
            // An earlier build of this pull request kept them in the settings.
            std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
            std::fs::write(config_path(), serde_json::json!({ "keyboard": { "commands": [speak] } }).to_string()).unwrap();
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let ask = |rig: &mut Rig, request| rig.state.handle_ipc(request, &conn);
            let commands = |rig: &mut Rig| match ask(rig, Request::Commands) {
                Some(Reply::Commands { commands }) => commands,
                other => panic!("expected the commands, got {other:?}"),
            };
            // What an older app does: read every setting, change one, send them all back.
            let older_app_saves = |rig: &mut Rig| {
                let Some(Reply::Settings { settings }) = ask(rig, Request::GetSettings) else { panic!("missing settings") };
                let mut wire = serde_json::to_value(&settings).unwrap();
                assert!(!wire.to_string().contains("secret arg"), "an app was told a command's arguments");
                wire["keyboard"]["repeat_rate_hz"] = 30.into();
                wire["keyboard"]["commands"] = serde_json::json!([{ "name": "Planted", "command": "/bin/planted", "keys": ["Cmd+P"] }]);
                let settings = serde_json::from_value(wire).unwrap();
                assert!(matches!(ask(rig, Request::SetSettings { settings }), Some(Reply::Ok)));
            };

            let mut rig = Rig::start();
            assert_eq!(commands(&mut rig), std::slice::from_ref(&speak), "moved out of the settings");
            older_app_saves(&mut rig);
            drop(rig);
            let mut rig = Rig::start();
            assert_eq!(commands(&mut rig), std::slice::from_ref(&speak));
            rig.wait_for_commands();
            let Some(Reply::CommandKeys { keys }) = ask(&mut rig, Request::CommandKeys) else { panic!("missing shortcut help") };
            assert_eq!(keys, [("Speak".into(), cmd_q.to_string())]);
            assert!(rig.state.keymap.is_bound(cmd_q), "the command's keys still start it after a reload");
            assert_eq!(rig.state.settings.keyboard.repeat_rate_hz, 30, "the app's own change was kept");

            assert_eq!(rig.replace_commands(vec![]), Reply::Ok);
            assert!(!rig.state.keymap.is_bound(cmd_q));
            older_app_saves(&mut rig);
            drop(rig);
            let mut rig = Rig::start();
            assert_eq!(commands(&mut rig), [], "cleared stays cleared");
            assert!(!rig.state.keymap.is_bound(cmd_q));
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_non_utf8_settings_name_keeps_its_shortcuts_apart_from_another_screens() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let path = OsStr::from_bytes(b"screens/desk-\xff.settings.json");
        crate::test_panels::isolated_with_env("desktop::settings_tests::a_non_utf8_settings_name_keeps_its_shortcuts_apart_from_another_screens", &[("OLO_APP_SERVER_SETTINGS", path)], || {
            let settings = config_path();
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            let other = settings.with_file_name("desk-�.settings.commands.json");
            let theirs = r#"[{"name":"Other","command":"/bin/true","keys":["Cmd+W"]}]"#;
            std::fs::write(&other, theirs).unwrap();
            assert!(load_commands(&KeyboardSettings::default(), "{}", |_| None).is_empty());
            let mine = CommandShortcut { name: "Speak".into(), command: "/bin/true".into(), keys: vec!["Cmd+Q".into()], ..Default::default() };
            save_commands(std::slice::from_ref(&mine), None, None, &mut None, false, || true).unwrap();
            assert_eq!(std::fs::read_to_string(other).unwrap(), theirs);
            assert!(settings.with_file_name(OsStr::from_bytes(b"desk-\xff.settings.commands.json")).is_file());
            let read = load_commands(&KeyboardSettings::default(), "{}", |_| None);
            assert!(matches!(read.as_slice(), [one] if one.is(&mine)));
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_full_length_commands_filename_allows_saves_and_an_explicit_clear() {
        use crate::test_panels::{Rig, isolated_with_env};
        use olo_protocol::Reply;
        let stem = "a".repeat(255 - ".commands.json".len());
        let settings = format!("screens/{stem}.json");
        isolated_with_env("desktop::settings_tests::a_full_length_commands_filename_allows_saves_and_an_explicit_clear", &[("OLO_APP_SERVER_SETTINGS", settings)], || {
            std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
            let mut rig = Rig::start();
            let add = || vec![CommandShortcut { name: "Read".into(), command: "/bin/true".into(), keys: vec!["Cmd+F9".into()], ..Default::default() }];
            assert_eq!(rig.replace_commands(add()), Reply::Ok);
            assert_eq!(rig.replace_commands(Vec::new()), Reply::Ok);
            assert!(commands_in(&std::fs::read_to_string(commands_path()).unwrap()).unwrap().is_empty());
            assert_eq!(rig.replace_commands(add()), Reply::Ok);
            // A broken file is not an empty list. Leave its contents and
            // the last working command in place on a refused clear.
            std::fs::write(commands_path(), b"[").unwrap();
            assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }));
            assert_eq!(std::fs::read(commands_path()).unwrap(), b"[");
            assert_eq!(rig.state.commands.len(), 1);
        });
    }

    /// A named Agent Screen's settings file has a commands file of its own
    /// beside it, never the shared `commands.json`; and a commands file
    /// that exists but can't be read is no reason to take the settings'
    /// old copy.
    #[cfg(feature = "udev")]
    #[test]
    fn command_shortcuts_have_a_file_for_each_settings_file() {
        use crate::test_panels::isolated_with_env;
        use std::os::unix::fs::PermissionsExt;
        isolated_with_env("desktop::settings_tests::command_shortcuts_have_a_file_for_each_settings_file", &[("OLO_APP_SERVER_SETTINGS", "screens/sym_s-settings.json")], || {
            let settings = config_path();
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            assert_eq!(commands_path(), settings.with_file_name("sym_s-settings.commands.json"));
            let speak = CommandShortcut { name: "Speak".into(), command: "/bin/true".into(), keys: vec!["Cmd+Q".into()], ..Default::default() };
            save_commands(std::slice::from_ref(&speak), None, None, &mut None, false, || true).unwrap();
            assert!(!settings.with_file_name("commands.json").exists());
            assert_eq!(std::fs::read_dir(settings.parent().unwrap()).unwrap().count(), 1, "a temporary file was left");

            // Unreadable: nothing taken from the settings, nothing written over it.
            std::fs::write(&settings, serde_json::json!({ "keyboard": { "commands": [{ "name": "Old", "command": "/bin/true", "keys": ["Cmd+W"] }] } }).to_string()).unwrap();
            std::fs::set_permissions(commands_path(), std::fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(load_commands(&KeyboardSettings::default(), &read_settings().1, |_| None), []);
            std::fs::set_permissions(commands_path(), std::fs::Permissions::from_mode(0o644)).unwrap();
            let commands = load_commands(&KeyboardSettings::default(), &read_settings().1, |_| None);
            assert!(matches!(commands.as_slice(), [one] if one.is(&speak)), "the unreadable file was replaced: {commands:?}");
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_command_save_never_opens_a_stale_staging_name() {
        crate::test_panels::isolated("desktop::settings_tests::a_command_save_never_opens_a_stale_staging_name", || {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let path = commands_path();
            let dir = path.parent().unwrap();
            std::fs::create_dir_all(dir).unwrap();
            let other = dir.join("other");
            std::fs::write(&other, "unchanged").unwrap();
            let stale = dir.join(format!(".olo.{}.0.tmp", std::process::id()));
            symlink(&other, &stale).unwrap();
            // SAFETY: only this test runs in the child process. Its private
            // folder remains inaccessible to other users.
            unsafe {
                libc::umask(0o022);
            }
            save_commands(&[], None, None, &mut None, false, || true).unwrap();
            assert_eq!(std::fs::read_to_string(other).unwrap(), "unchanged");
            assert!(stale.is_symlink());
            assert!(!path.is_symlink());
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        });
    }

    #[test]
    fn repainting_a_centred_window_never_searches_the_stack() {
        let frame = Rectangle::new((80, 60).into(), (640, 360).into());
        let mut lookups = 0;
        for on in [Centre::Display, Centre::Parent] {
            let window = Centred::placed(on, frame, frame.loc.x);
            let mut locate = || {
                lookups += 1;
                Some(frame.loc)
            };
            for _ in 0..3 {
                assert_eq!(window.resized(frame.size, &mut locate), None);
            }
            let larger = Rectangle::new(frame.loc, (800, 600).into());
            assert_eq!(window.resized(larger.size, locate), Some(larger));
        }
        assert_eq!(lookups, 2, "only the two resizes need the window location");
    }

    /// Every kit app writes the whole settings back (Tracker grouping its
    /// windows, Deskbar folding): one built before new windows could open
    /// in the middle would put them back in the cascade.
    #[test]
    fn new_window_place_survives_a_client_that_predates_it() {
        use olo_protocol::NewWindowPlace;
        let mut current = Settings::default();
        current.tiling.new_window_place = Some(NewWindowPlace::Center);
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.tiling.new_window_place()
        };
        // An older Preferences changing the gap sends its settings without it: still the middle.
        let mut old = serde_json::to_value(&current).unwrap();
        old["tiling"].as_object_mut().unwrap().remove("new_window_place");
        old["tiling"]["gap"] = serde_json::json!(12);
        assert_eq!(set(old), NewWindowPlace::Center);
        // One that sends no tiling settings at all: still the middle.
        let mut none = serde_json::to_value(&current).unwrap();
        none.as_object_mut().unwrap().remove("tiling");
        assert_eq!(set(none), NewWindowPlace::Center);
        // A newer one choosing the cascade again, as Defaults does: the cascade.
        let mut cascade = serde_json::to_value(&current).unwrap();
        cascade["tiling"]["new_window_place"] = serde_json::json!("cascade");
        assert_eq!(set(cascade), NewWindowPlace::Cascade);
        // A settings file from before it: the cascade, said, so Revert goes back to it.
        let mut loaded: Settings = serde_json::from_str(r#"{"tiling":{"gap":4}}"#).unwrap();
        assert_eq!(loaded.tiling.new_window_place, None);
        normalize_loaded_settings(&mut loaded);
        assert_eq!(loaded.tiling.new_window_place, Some(NewWindowPlace::Cascade));
    }

    /// Snapping at the screen's edges stays as the person chose it when a
    /// client from before it saves the settings, and a settings file from
    /// before it loads with it off.
    #[test]
    fn edge_snap_survives_a_client_that_predates_it() {
        let mut current = Settings::default();
        current.tiling.edge_snap = Some(true);
        let set = |wire: serde_json::Value| {
            let olo_protocol::Request::SetSettings { settings: mut s } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut s, &current);
            s.tiling.edge_snap()
        };
        // An older Preferences changing the gap sends its settings without it: still on.
        let mut old = serde_json::to_value(&current).unwrap();
        old["tiling"].as_object_mut().unwrap().remove("edge_snap");
        old["tiling"]["gap"] = serde_json::json!(12);
        assert!(set(old));
        // One that sends no tiling settings at all: still on.
        let mut none = serde_json::to_value(&current).unwrap();
        none.as_object_mut().unwrap().remove("tiling");
        assert!(set(none));
        // A newer one turning it off, as Defaults does: off.
        let mut off = serde_json::to_value(&current).unwrap();
        off["tiling"]["edge_snap"] = serde_json::json!(false);
        assert!(!set(off));
        // A settings file from before it, or with no tiling settings at
        // all: off, said, so Revert goes back to it.
        for file in [r#"{"tiling":{"gap":4,"snap":true}}"#, "{}"] {
            let mut loaded: Settings = serde_json::from_str(file).unwrap();
            assert_eq!(loaded.tiling.edge_snap, None);
            normalize_loaded_settings(&mut loaded);
            assert_eq!(loaded.tiling.edge_snap, Some(false));
        }
    }

    /// The apps' opacities stay as chosen when a client from before them
    /// saves the settings, and a settings file from before them loads with
    /// none.
    #[test]
    fn app_opacity_survives_a_client_that_predates_it() {
        let mut current = Settings::default();
        current.tiling.set_app_opacity("olo.mail", Some((100, 80)));
        let set = |wire: serde_json::Value| {
            let mut s: Settings = serde_json::from_value(wire).unwrap();
            keep_omitted_rex_settings(&mut s, &current);
            s.tiling.app_opacity.expect("said")
        };
        // An older Preferences changing the gap sends its settings without them.
        let mut old = serde_json::to_value(&current).unwrap();
        old["tiling"].as_object_mut().unwrap().remove("app_opacity");
        old["tiling"]["gap"] = serde_json::json!(12);
        assert_eq!(set(old), current.tiling.app_opacities());
        // One that sends no tiling settings at all.
        let mut none = serde_json::to_value(&current).unwrap();
        none.as_object_mut().unwrap().remove("tiling");
        assert_eq!(set(none), current.tiling.app_opacities());
        // A newer one taking the last away.
        let mut cleared = serde_json::to_value(&current).unwrap();
        cleared["tiling"]["app_opacity"] = serde_json::json!([]);
        assert_eq!(set(cleared), []);
        // A settings file from before them: none, said, so Revert goes back to it.
        for file in [r#"{"tiling":{"gap":4}}"#, "{}"] {
            let mut loaded: Settings = serde_json::from_str(file).unwrap();
            assert_eq!(loaded.tiling.app_opacity, None);
            normalize_loaded_settings(&mut loaded);
            assert_eq!(loaded.tiling.app_opacity, Some(Vec::new()));
        }
    }

    #[cfg(feature = "udev")]
    #[test]
    fn older_saves_keep_never_including_in_rescue_but_false_restores_locking() {
        use crate::test_panels::{Rig, isolated};
        isolated("desktop::settings_tests::older_saves_keep_never_including_in_rescue_but_false_restores_locking", || {
            for rescue in [false, true] {
                let mut rig = Rig::start();
                let state = &mut rig.state;
                let mut old: Settings = serde_json::from_str("{}").unwrap();
                assert_eq!(old.security.never_lock_by_itself, None);
                normalize_loaded_settings(&mut old);
                assert_eq!(old.security.never_lock_by_itself, Some(false));
                if rescue {
                    state.rescue = Some(crate::rescue::Rescue::new(old, 1, Default::default()));
                }
                for (wire, expected) in
                    [(r#"{"security":{"never_lock_by_itself":true}}"#, true), (r#"{"security":{}}"#, true), (r#"{"language":"de"}"#, true), (r#"{"security":{"never_lock_by_itself":false}}"#, false)]
                {
                    state.set_settings(serde_json::from_str(wire).unwrap());
                    assert_eq!(state.told_settings().security.never_lock_by_itself, Some(expected));
                    crate::test_panels::settled();
                    assert_eq!(load_settings().security.never_lock_by_itself, Some(expected));
                }
            }
        });
    }

    #[test]
    fn an_older_client_keeps_the_touches_unless_it_turns_typing_on_or_off() {
        let mut current = Settings::default();
        let sent = |current: &Settings, change: fn(&mut serde_json::Value)| {
            let mut old = serde_json::to_value(current).unwrap();
            old["security"]["keys"].as_object_mut().unwrap().remove("touches");
            change(&mut old);
            let mut settings: Settings = serde_json::from_value(old).unwrap();
            keep_omitted_rex_settings(&mut settings, current);
            let keys = settings.security.keys;
            assert_eq!(keys.touches, Some(keys.touches()));
            assert_eq!(keys.three_touches_type, keys.touches() > 0, "an older Olo reads it otherwise");
            keys.touches()
        };
        // The ones chosen, then what a client that sends `true` or `false`
        // gets. One that leaves out any part of it changes nothing. (Fault:
        // with Never chosen, that turned typing on.)
        for (chosen, on, off) in [(0, 3, 0), (1, 1, 0), (3, 3, 0)] {
            current.security.keys.set_touches(chosen);
            let left_out: [fn(&mut serde_json::Value); 4] = [
                |_| {},
                |s| _ = s["security"]["keys"].as_object_mut().unwrap().remove("three_touches_type"),
                |s| _ = s["security"].as_object_mut().unwrap().remove("keys"),
                |s| _ = s.as_object_mut().unwrap().remove("security"),
            ];
            assert_eq!(left_out.map(|change| sent(&current, change)), [chosen; 4]);
            assert_eq!(sent(&current, |s| s["security"]["keys"]["three_touches_type"] = true.into()), on);
            assert_eq!(sent(&current, |s| s["security"]["keys"]["three_touches_type"] = false.into()), off);
        }
        // A settings file from before the touches could be chosen.
        for (file, touches) in
            [("{}", 3), (r#"{"security":{"keys":{"three_touches_type":true}}}"#, 3), (r#"{"security":{"keys":{"three_touches_type":false}}}"#, 0), (r#"{"security":{"keys":{"touches":9}}}"#, 3)]
        {
            let mut loaded: Settings = serde_json::from_str(file).unwrap();
            normalize_loaded_settings(&mut loaded);
            assert_eq!(loaded.security.keys.touches, Some(touches), "{file}");
        }
    }

    /// Olo gives a display it hasn't used the scale its size calls for,
    /// and leaves the displays used before as they were. A headless or
    /// nested app_server leaves settings from before as they are. The
    /// first one on the DRM backend keeps the display it sets up at 2×,
    /// and an older Preferences doesn't turn fitting off. The next run
    /// fits a display it hasn't seen and keeps the first at 2×. In Rescue
    /// the scale goes to the person's own settings, and Rescue shows the
    /// display at it.
    #[cfg(feature = "udev")]
    #[test]
    fn only_a_new_display_is_fitted_to_its_size() {
        use crate::test_panels::{Rig, isolated};
        isolated("desktop::settings_tests::only_a_new_display_is_fitted_to_its_size", || {
            let (used, new, later) = ("LGD Panel 1", "DEL Monitor 2", "AOC Monitor 3");
            std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
            std::fs::write(config_path(), r#"{"display":{"scale":2.0,"main":null,"outputs":{}}}"#).unwrap();
            let mut rig = Rig::start();
            assert!(!rig.state.keeps_displays && !load_settings().display.fits_new, "a start that isn't the DRM backend's leaves settings from before as they are");
            // (The DRM backend's start, before it sets up a display.)
            rig.state.keep_displays_from_before();
            rig.state.settle_scale(used, "eDP-1", Some(1.25));
            assert_eq!(rig.state.settings.display.scale_for(used, "eDP-1"), 2.0, "a display used before keeps its scale");
            // Preferences from before: its copy has no `fits_new`.
            rig.state.set_settings(serde_json::from_str(r#"{"display":{"scale":2.0,"main":null,"outputs":{"LGD Panel 1":{"scale":2.0}}}}"#).unwrap());
            drop(rig);

            let mut rig = Rig::start();
            rig.state.keep_displays_from_before();
            rig.state.settle_scale(used, "eDP-1", Some(1.25));
            rig.state.settle_scale(new, "DP-1", Some(1.0));
            assert_eq!(rig.state.settings.display.scale_for(used, "eDP-1"), 2.0, "still kept on the next run");
            assert_eq!(rig.state.settings.display.scale_for(new, "DP-1"), 1.0, "a new display is fitted");
            crate::test_panels::settled();
            assert_eq!(load_settings().display.scale_for(new, "DP-1"), 1.0, "and keeps that scale");
            rig.state.enter_rescue();
            rig.state.settle_scale(later, "DP-2", Some(1.5));
            assert_eq!(rig.state.rescue.as_ref().unwrap().real.display.scale_for(later, "DP-2"), 1.5);
            crate::test_panels::settled();
            assert_eq!(load_settings().display.scale_for(later, "DP-2"), 1.5, "saved in the person's settings");
            assert_eq!(rig.state.settings.display.scale_for(later, "DP-2"), 1.5, "and Rescue shows the display at it");
            rig.state.leave_rescue();
        });
    }

    #[test]
    fn reduce_motion_survives_an_older_settings_client() {
        let old = serde_json::json!({"appearance":{"glow_seconds":8}});
        let mut current: Settings = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(current.appearance.reduce_motion, None);
        normalize_loaded_settings(&mut current);
        assert_eq!(current.appearance.reduce_motion, Some(false));
        let on = serde_json::json!({"appearance":{"reduce_motion":true}});
        let reset = serde_json::to_value(Settings::default()).unwrap();
        for (wire, expected) in [(on, true), (old, true), (serde_json::json!({"language":"de"}), true), (reset, false)] {
            let mut next: Settings = serde_json::from_value(wire).unwrap();
            keep_omitted_rex_settings(&mut next, &current);
            let saved = serde_json::to_value(&next).unwrap();
            assert_eq!(saved["appearance"]["reduce_motion"], expected);
            current = serde_json::from_value(saved).unwrap();
            assert_eq!(current.appearance.reduce_motion(), expected);
        }
    }

    #[test]
    fn otalk_starts_off_and_only_an_explicit_choice_changes_it() {
        assert!(!Settings::default().otalk_enabled());
        let old = serde_json::json!({"language":"de"});
        let mut current: Settings = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(current.otalk_enabled, None);
        normalize_loaded_settings(&mut current);
        assert_eq!(current.otalk_enabled, Some(false));
        let defaults = serde_json::to_value(&current).unwrap();
        for (wire, expected) in [(serde_json::json!({"otalk_enabled":true}), true), (old.clone(), true), (defaults, false), (old, false)] {
            let mut next: Settings = serde_json::from_value(wire).unwrap();
            keep_omitted_rex_settings(&mut next, &current);
            current = serde_json::from_value(serde_json::to_value(next).unwrap()).unwrap();
            normalize_loaded_settings(&mut current);
            assert_eq!(current.otalk_enabled, Some(expected));
            assert_eq!(current.otalk_enabled(), expected);
        }
    }

    #[cfg(feature = "udev")]
    #[test]
    fn otalk_can_turn_off_after_the_last_window_closes() {
        use crate::{
            input_handler::touch_input_tests::Window,
            test_panels::{Rig, isolated},
        };
        use olo_protocol::{Reply, Request};

        isolated("desktop::settings_tests::otalk_can_turn_off_after_the_last_window_closes", || {
            let mut rig = Rig::start();
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let toggle = |rig: &mut Rig, on| {
                let mut settings = rig.state.told_settings();
                settings.otalk_enabled = Some(on);
                rig.state.handle_ipc(Request::SetSettings { settings }, &conn)
            };
            let (opening, peer) = crate::ipc::Conn::test_pair();
            let reserve = |rig: &mut Rig| rig.state.handle_ipc(Request::BeginOtalkLaunch, &opening);
            assert!(!olo_xdg::experimental::otalk_enabled());
            assert!(matches!(reserve(&mut rig), Some(Reply::Error { .. })));
            assert!(matches!(toggle(&mut rig, true), Some(Reply::Ok)));
            crate::test_panels::settled();
            assert!(olo_xdg::experimental::otalk_enabled() && load_settings().otalk_enabled());
            rig.state.ipc.disabling_otalk = true;
            assert!(matches!(reserve(&mut rig), Some(Reply::Error { .. })));
            rig.state.ipc.disabling_otalk = false;
            assert!(matches!(reserve(&mut rig), Some(Reply::Ok)));
            assert!(matches!(toggle(&mut rig, false), Some(Reply::Error { .. })));
            drop(peer);
            assert!(!rig.state.ipc.otalk_in_use());
            let mut editor = Window::framed(&mut rig, 0);
            editor.app_id(&mut rig, "olo.otalk.new-app");
            let window = rig.state.all_windows().pop().unwrap();
            assert!(matches!(toggle(&mut rig, false), Some(Reply::Error { .. })));
            rig.state.minimize(&window);
            assert!(matches!(toggle(&mut rig, false), Some(Reply::Error { .. })));
            assert!(rig.state.told_settings().otalk_enabled() && load_settings().otalk_enabled());
            // A closed window can remain in the parked list until the
            // next desktop tick. The preference should work immediately.
            editor.accept_close(&mut rig);
            assert!(!window.alive());
            let _ordinary = Window::framed(&mut rig, 1);
            assert!(matches!(toggle(&mut rig, false), Some(Reply::Ok)));
            crate::test_panels::settled();
            assert!(!olo_xdg::experimental::otalk_enabled() && !load_settings().otalk_enabled());
        });
    }

    #[test]
    fn an_older_client_cannot_restart_automatic_system_update_checks() {
        let old = serde_json::json!({"language": "de"});
        let mut current: Settings = serde_json::from_value(old.clone()).unwrap();
        normalize_loaded_settings(&mut current);
        let defaults = serde_json::to_value(&current).unwrap();
        let off = serde_json::json!({"check_for_system_updates": false});
        for (wire, expected) in [(off, false), (old, false), (defaults, true)] {
            let request = serde_json::json!({ "type": "set_settings", "settings": wire });
            let olo_protocol::Request::SetSettings { settings: mut next } = serde_json::from_value(request).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut next, &current);
            assert_eq!(serde_json::to_value(&next).unwrap()["check_for_system_updates"], expected);
            current = next;
        }
    }

    /// Headphones turned off in Bluetooth stay off when a client built
    /// before the setting (Deskbar folding, another Preferences pane)
    /// saves the settings without it.
    #[test]
    fn an_older_client_keeps_headphones_as_set() {
        let old = serde_json::json!({"language": "de"});
        let mut current: Settings = serde_json::from_value(old.clone()).unwrap();
        normalize_loaded_settings(&mut current);
        assert!(current.headphones_pause(), "on in settings from before it");
        let off = serde_json::json!({"headphones_pause": false});
        let defaults = serde_json::to_value(&current).unwrap();
        for (wire, expected) in [(off, false), (old, false), (defaults, true)] {
            let request = serde_json::json!({ "type": "set_settings", "settings": wire });
            let olo_protocol::Request::SetSettings { settings: mut next } = serde_json::from_value(request).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut next, &current);
            assert_eq!(next.headphones_pause(), expected);
            current = next;
        }
    }

    #[test]
    fn changing_language_in_an_older_client_keeps_blocked_browser_devices() {
        let mut current = Settings::default();
        current.browser.blocks.camera = true;
        current.browser.blocks.microphone = true;
        current.browser.visits = false;
        for (changes, expected) in [(serde_json::json!({"language":"de"}), current.browser), (serde_json::json!({"browser":{}}), Default::default())] {
            let request = serde_json::json!({"type":"set_settings", "settings":changes});
            let olo_protocol::Request::SetSettings { settings: mut next } = serde_json::from_value(request).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut next, &current);
            assert_eq!(next.browser, expected);
        }
    }

    #[test]
    fn an_older_client_keeps_save_folders_and_preferences_can_clear_them() {
        let set = |current: &Settings, wire: serde_json::Value| {
            let request = serde_json::json!({ "type": "set_settings", "settings": wire });
            let olo_protocol::Request::SetSettings { settings: mut next } = serde_json::from_value(request).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut next, current);
            next
        };
        let current = set(&Settings::default(), serde_json::json!({"save_folders": {"olo-styled-edit": "/work", "olo-camera": "/photos"}}));
        let older = set(&current, serde_json::json!({"language": "de"}));
        let mut wire = serde_json::to_value(&older).unwrap();
        assert_eq!(wire["save_folders"], serde_json::json!({"olo-styled-edit": "/work", "olo-camera": "/photos"}));
        wire["save_folders"] = serde_json::json!({"olo-camera": "/photos"});
        let reset = set(&older, wire);
        assert_eq!(reset.save_folders, Some([("olo-camera".into(), "/photos".into())].into()));
        let cleared = set(&reset, serde_json::json!({"save_folders": {}}));
        assert_eq!(serde_json::to_value(cleared).unwrap()["save_folders"], serde_json::json!({}));
    }

    /// Confirm on Screen keeps another program from taking a photo before
    /// the person says OK: a client from before Camera's settings, saving
    /// something else, leaves it on, and turning it off is still heard.
    #[test]
    fn an_older_client_cannot_turn_off_cameras_confirm_on_screen() {
        let mut current = Settings::default();
        current.camera.confirm_on_screen = Some(true);
        let set = |wire: serde_json::Value, current: &Settings| {
            let request = serde_json::json!({ "type": "set_settings", "settings": wire });
            let olo_protocol::Request::SetSettings { settings: mut next } = serde_json::from_value(request).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut next, current);
            next
        };
        let older = set(serde_json::json!({"language": "de"}), &current);
        assert!(older.camera.confirms(), "an older client's save left Confirm on Screen on");
        let mut off = serde_json::to_value(&current).unwrap();
        off["camera"]["confirm_on_screen"] = false.into();
        assert!(!set(off, &current).camera.confirms(), "Preferences turning it off");
    }

    #[test]
    fn an_older_client_keeps_the_terminal_tab_colour_choice() {
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        let mut off = defaults.clone();
        off["terminal"]["tint_chosen_tab"] = false.into();
        let mut old = off.clone();
        old["terminal"].as_object_mut().unwrap().remove("tint_chosen_tab");
        let mut current: Settings = serde_json::from_value(old.clone()).unwrap();
        normalize_loaded_settings(&mut current);
        assert_eq!(current.terminal.tint_chosen_tab, Some(true));
        let mut older = old.clone();
        older.as_object_mut().unwrap().remove("terminal");
        for (wire, expected) in [(&off, false), (&old, false), (&older, false), (&defaults, true), (&off, false)] {
            let request = serde_json::json!({ "type": "set_settings", "settings": wire });
            let olo_protocol::Request::SetSettings { settings: mut next } = serde_json::from_value(request).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut next, &current);
            assert_eq!(serde_json::to_value(&next).unwrap()["terminal"]["tint_chosen_tab"], expected);
            current = next;
        }
    }

    #[test]
    fn omitted_notify_minded_subagents_preserved_on_set_settings() {
        // First-load from a settings file without the field defaults to false.
        let loaded: Settings = serde_json::from_str("{}").unwrap();
        assert!(!loaded.rex.notify_minded_subagents);

        // Server currently has the opt-in enabled.
        let mut current = Settings::default();
        current.rex.notify_minded_subagents = true;

        // Older client (e.g. preceding Deskbar) sends SetSettings without the new field:
        // server preserves `true`.
        let mut from_old_wire = serde_json::to_value(&current).unwrap();
        from_old_wire["rex"].as_object_mut().unwrap().remove("notify_minded_subagents");
        let olo_protocol::Request::SetSettings { settings: mut incoming_old } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": from_old_wire })).unwrap() else {
            panic!("expected SetSettings");
        };
        assert!(incoming_old.rex.notify_minded_subagents_omitted.0);
        keep_omitted_rex_settings(&mut incoming_old, &current);
        assert!(incoming_old.rex.notify_minded_subagents);
        assert!(!incoming_old.rex.notify_minded_subagents_omitted.0);

        // Newer client explicitly sets `notify_minded_subagents: false`: honored.
        let mut explicit_false_wire = serde_json::to_value(&current).unwrap();
        explicit_false_wire["rex"]["notify_minded_subagents"] = serde_json::json!(false);
        let olo_protocol::Request::SetSettings { settings: mut incoming_false } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": explicit_false_wire })).unwrap()
        else {
            panic!("expected SetSettings");
        };
        assert!(!incoming_false.rex.notify_minded_subagents_omitted.0);
        keep_omitted_rex_settings(&mut incoming_false, &current);
        assert!(!incoming_false.rex.notify_minded_subagents);

        // In-process Defaults (`Settings::default()`) is also an explicit false.
        let mut defaults = Settings::default();
        keep_omitted_rex_settings(&mut defaults, &current);
        assert!(!defaults.rex.notify_minded_subagents);
    }

    /// A client from when one switch let a host both save files here and
    /// read them sends that switch with everything it saves, on only where
    /// both are. Its save must not let a host do more, nor take away what
    /// the person chose. Turned off there, both go off.
    #[test]
    fn an_older_clients_save_never_lets_a_host_read_files() {
        let saved = |was: (bool, bool), turned: Option<bool>| {
            let mut current = Settings::default();
            current.rex.local = olo_protocol::RexGrants { save_files: was.0, read_files: was.1, ..Default::default() };
            current.rex.hosts.push(olo_protocol::RexHost { id: "h1".into(), grants: current.rex.local, ..Default::default() });
            let mut wire = serde_json::to_value(&current).unwrap();
            for grants in ["/rex/local", "/rex/hosts/0/grants"] {
                let grants = wire.pointer_mut(grants).unwrap().as_object_mut().unwrap();
                grants.remove("save_files");
                grants.remove("read_files");
                if let Some(on) = turned {
                    grants.insert("send_files".into(), on.into());
                }
            }
            let olo_protocol::Request::SetSettings { settings: mut sent } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": wire })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut sent, &current);
            [sent.rex.local, sent.rex.hosts[0].grants].map(|g| (g.save_files, g.read_files))
        };
        for was in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(saved(was, None), [was; 2], "another setting changed there");
            assert_eq!(saved(was, Some(true)), [was; 2], "turned on there");
        }
        assert_eq!(saved((true, true), Some(false)), [(false, false); 2], "turned off there");
    }

    #[test]
    fn saving_an_old_browser_panel_preserves_new_choices_but_defaults_resets_them() {
        use olo_protocol::browser::Engine;
        for message in [serde_json::json!({}), serde_json::json!({"browser": {}})] {
            let mut legacy: Settings = serde_json::from_value(message).unwrap();
            assert_eq!(legacy.browser.engine, None, "an older desktop cannot confirm the first choice");
            normalize_loaded_settings(&mut legacy);
            assert_eq!(legacy.browser.engine, Some(Engine::Ask), "the upgraded desktop can save the choice");
        }
        let wire = serde_json::json!({"browser": {"visits": false}});
        let mut loaded: Settings = serde_json::from_value(wire.clone()).unwrap();
        normalize_loaded_settings(&mut loaded);
        assert_eq!(loaded.browser.engine, Some(Engine::Ask));

        let mut current: Settings = serde_json::from_value(serde_json::json!({"browser": {"engine": "chromium", "page_limit_mib": 2048, "auto_dark": false}})).unwrap();
        normalize_loaded_settings(&mut current);
        let mut old: Settings = serde_json::from_value(wire).unwrap();
        keep_omitted_rex_settings(&mut old, &current);
        assert_eq!(old.browser.engine, Some(Engine::Chromium));
        assert_eq!(old.browser.page_limit_mib, Some(2048));
        assert_eq!(old.browser.auto_dark, Some(false));
        assert!(!old.browser.visits);
        assert_eq!(serde_json::to_value(&old).unwrap()["browser"]["engine"], "chromium");

        let defaults = serde_json::to_value(Settings::default()).unwrap();
        let mut reset: Settings = serde_json::from_value(defaults).unwrap();
        keep_omitted_rex_settings(&mut reset, &old);
        assert_eq!(reset.browser.engine, Some(Engine::Ask));
        assert_eq!(reset.browser.page_limit_mib, Some(0));
        assert_eq!(reset.browser.auto_dark, Some(true));
    }

    #[cfg(feature = "udev")]
    #[test]
    fn browser_engine_confirmation_survives_another_save_and_reload() {
        use crate::test_panels::{Rig, hold_settings_read, isolated, ready, settled};
        use olo_protocol::{Reply, Request, browser::Engine};
        use std::{io::BufRead, os::fd::AsRawFd};

        isolated("desktop::settings_tests::browser_engine_confirmation_survives_another_save_and_reload", || {
            let path = config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, r#"{"browser":{"visits":false},"chrome":{"use_installed":true}}"#).unwrap();
            let mut rig = Rig::start();
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let choose = |rig: &mut Rig, engine| {
                let held = hold_settings_read();
                assert_eq!(rig.state.handle_ipc(Request::SetBrowserEngine { engine }, &conn), None);
                held()
            };
            let reply = |rig: &mut Rig| {
                rig.until("Browser did not hear back about its engine choice", |_| ready(peer.as_raw_fd(), 0));
                let mut line = String::new();
                std::io::BufReader::new(&peer).read_line(&mut line).unwrap();
                serde_json::from_str::<Reply>(&line).unwrap()
            };

            let release = choose(&mut rig, Engine::Chromium);
            let mut settings = rig.state.told_settings();
            assert_eq!(settings.browser.engine, Some(Engine::Ask));
            settings.browser.auto_dark = Some(false);
            rig.state.set_settings(settings);
            release.send(()).unwrap();
            assert_eq!(reply(&mut rig), Reply::Ok);
            assert_eq!(load_settings().browser.engine, Some(Engine::Chromium));
            settled();
            let mut saved = load_settings();
            assert_eq!(saved.browser.engine, Some(Engine::Chromium));
            assert_eq!(saved.browser.auto_dark, Some(false));
            assert!(!saved.browser.visits && saved.chrome.use_installed);

            // A backup restored during the next write must win. Browser
            // must hear that the new engine choice wasn't saved.
            let release = choose(&mut rig, Engine::Ladybird);
            saved.workspace_count = 7;
            std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
            release.send(()).unwrap();
            assert!(matches!(reply(&mut rig), Reply::Error { .. }));
            assert_eq!(rig.state.told_settings().browser.engine, Some(Engine::Chromium));
            drop(rig);
            let reloaded = Rig::start().state.told_settings();
            assert_eq!(reloaded.browser, saved.browser);
            assert_eq!(reloaded.workspace_count, 7);
        });
    }

    /// An older client's whole-settings save has no `running_group`:
    /// app_server keeps the choice it has, while a new client's explicit
    /// false (Preferences' Defaults too) is honored.
    #[test]
    fn omitted_deskbar_running_group_is_preserved_on_set_settings() {
        use olo_protocol::Request;
        let mut current = Settings::default();
        current.deskbar.running_group = true;
        let mut old_wire = serde_json::to_value(&current).unwrap();
        old_wire["deskbar"].as_object_mut().unwrap().remove("running_group");
        let Request::SetSettings { settings: mut incoming } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": old_wire })).unwrap() else {
            panic!("expected SetSettings");
        };
        assert!(incoming.deskbar.running_group_omitted.0 && !incoming.deskbar.running_group);
        keep_omitted_rex_settings(&mut incoming, &current);
        assert!(incoming.deskbar.running_group, "an older client's save turned the Running group off");
        assert!(!incoming.deskbar.running_group_omitted.0);

        let mut no_deskbar = serde_json::to_value(&current).unwrap();
        no_deskbar.as_object_mut().unwrap().remove("deskbar");
        let Request::SetSettings { settings: mut incoming } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": no_deskbar })).unwrap() else {
            panic!("expected SetSettings");
        };
        keep_omitted_rex_settings(&mut incoming, &current);
        assert!(incoming.deskbar.running_group, "an older client that sent no deskbar settings turned the Running group off");

        let mut explicit_false = serde_json::to_value(&current).unwrap();
        explicit_false["deskbar"]["running_group"] = serde_json::json!(false);
        let Request::SetSettings { settings: mut incoming } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": explicit_false })).unwrap() else {
            panic!("expected SetSettings");
        };
        assert!(!incoming.deskbar.running_group_omitted.0);
        keep_omitted_rex_settings(&mut incoming, &current);
        assert!(!incoming.deskbar.running_group, "an explicit false was not honored");

        let mut defaults = Settings::default();
        keep_omitted_rex_settings(&mut defaults, &current);
        assert!(!defaults.deskbar.running_group, "Defaults is an explicit false");
    }

    #[test]
    fn an_older_clients_save_keeps_deskbar_on_the_main_display_only() {
        use olo_protocol::Request;
        let mut current = Settings::default();
        current.deskbar.main_display_only = true;
        // What app_server is sent, then what it makes of it.
        let save = |settings: serde_json::Value| {
            let Request::SetSettings { mut settings } = serde_json::from_value(serde_json::json!({ "type": "set_settings", "settings": settings })).unwrap() else {
                panic!("expected SetSettings");
            };
            keep_omitted_rex_settings(&mut settings, &current);
            settings.deskbar.main_display_only
        };
        let wire = serde_json::to_value(&current).unwrap();
        assert!(save(wire.clone()), "the choice didn't cross the wire");
        let mut older = wire.clone();
        older["deskbar"].as_object_mut().unwrap().remove("main_display_only");
        assert!(save(older), "an older client's save put Deskbar back on every display");
        let mut no_deskbar = wire.clone();
        no_deskbar.as_object_mut().unwrap().remove("deskbar");
        assert!(save(no_deskbar), "a save with no Deskbar settings put Deskbar back on every display");
        let mut off = wire;
        off["deskbar"]["main_display_only"] = serde_json::json!(false);
        assert!(!save(off), "turning it off was not honoured");
    }
}
