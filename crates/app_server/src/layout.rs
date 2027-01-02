//! Window placement memory, so windows come back where they were when
//! app_server restarts in place (`olo-session reload`) or an app
//! re-executes itself after an upgrade.
//!
//! On exit app_server writes every window's place, and the workspace
//! each display shows, to `$XDG_RUNTIME_DIR/olo-layout-$WAYLAND_DISPLAY.json`; a
//! closing window is remembered in memory too. A new window that is one of those coming
//! back takes its place and size instead of the next cascade slot.
//!
//! The server first matches the app id and restore key. A place without
//! a key keeps its title for matching. A process that reconnects within
//! a minute can also take its newest unkeyed place if the title changed.
//! An app that starts again after its old process ended has a quarter of
//! an hour and needs the key or an exact title match. A window Olo asked
//! to close is gone.
//!
//! Anything else is a new window, and opens where new windows open: on
//! the display in use (under the pointer, or beside the app's focused
//! window). A named floating panel may keep its offset there
//! (shell/panel_positions.rs). It still opens as a new window.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Point},
    wayland::seat::WaylandFocus,
};
use tracing::{info, warn};

use crate::{
    desktop::{Centre, Centred},
    shell::{
        WindowElement,
        bundles::{Bundles, reload},
    },
    state::{AnvilState, Backend},
};

/// A window that went a moment ago, in the stacking as it was then: its
/// place among those that went, its id then, and the ids of what was
/// under and over it (bottom first).
struct Gone<'a> {
    at: usize,
    id: u64,
    under: &'a [u64],
    over: &'a [u64],
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Who {
    /// One showing, by its place among them (bottom first).
    Showing(usize),
    /// One that went, by its place among those ([`Gone::at`]).
    Gone(usize),
}

/// Where a window that went is kept as the layout is saved: in the
/// remembered list (its place there), or with the window itself, back
/// and not shown yet (its place among all the windows).
#[derive(Debug, Clone, Copy, PartialEq)]
enum WasAt {
    Remembered(usize),
    Back(usize),
}

/// The stacking the next app_server is to rebuild, bottom first: the
/// windows showing (`showing`: their ids, bottom first) and, among them,
/// each that went a moment ago (`gone`).
///
/// Apps go one after another, and each window that goes knows only what
/// was around it then: one that went first has those that followed in
/// what was under or over it, and they have nothing of it (it was gone
/// by their turn). So each is put by what it says of those here and by
/// what those here say of it: over the highest that was under it, else
/// under the lowest that was over it, else on top.
fn stacking_order(showing: &[u64], gone: &[Gone<'_>]) -> Vec<Who> {
    let mut order: Vec<(u64, Who, Option<&Gone<'_>>)> = showing.iter().enumerate().map(|(i, id)| (*id, Who::Showing(i), None)).collect();
    for g in gone {
        let (mut over_these, mut under_this) = (None, None);
        for (i, (id, _, said)) in order.iter().enumerate() {
            // (What was under it: it says so, or that one said this was over it.)
            if g.under.contains(id) || said.is_some_and(|other| other.over.contains(&g.id)) {
                over_these = Some(i + 1);
            } else if under_this.is_none() && (g.over.contains(id) || said.is_some_and(|other| other.under.contains(&g.id))) {
                under_this = Some(i);
            }
        }
        let at = over_these.or(under_this).unwrap_or(order.len());
        order.insert(at, (g.id, Who::Gone(g.at), Some(g)));
    }
    order.into_iter().map(|(_, who, _)| who).collect()
}

/// How long a remembered place is offered to a returning window.
const KEEP: Duration = Duration::from_secs(60);
/// How long a closed window's place waits for its app to start again.
const RESTART_KEEP: Duration = Duration::from_secs(15 * 60);
/// At most this many closed windows are remembered.
const MAX_REMEMBERED: usize = 200;
/// `Placement::parent_slot` of an alert or a dialog whose parent wasn't
/// saved with it (closed for good): no window's slot, so its place is
/// no other window's.
const GONE_PARENT: u64 = u64::MAX;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Placement {
    pub app_id: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    /// Its content's size (0: not known).
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    pub workspace: u32,
    /// Tiled by a tiling command (and the part its edges were dragged to).
    #[serde(default)]
    pub tile: Option<olo_protocol::Tile>,
    #[serde(default)]
    pub part: Option<(f32, f32, f32, f32)>,
    /// Windows placed by the same Arrange request or Tile All command.
    /// Older layouts kept only their fractions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrangement: Option<u64>,
    /// Zoomed to a part of its display (0.75, 0.5), and its own frame to
    /// go back to (x, y, width, height): so again after a reload (they
    /// were lost, and a window that fits what it shows took its own size
    /// back from the part: Astra's review, 2026-11-29).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_part: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_frame: Option<(i32, i32, i32, i32)>,
    pub minimized: bool,
    pub focused: bool,
    /// Rolled up to its tab.
    #[serde(default)]
    pub rolled: bool,
    /// Always on Top.
    #[serde(default)]
    pub on_top: bool,
    /// On all workspaces; in the scratchpad.
    #[serde(default)]
    pub all_workspaces: bool,
    #[serde(default)]
    pub scratch: bool,
    /// How far its tab is slid along its top (Fan Out, rolled windows
    /// after Tile All).
    #[serde(default)]
    pub tab_offset: i32,
    /// How it groups (taken out of its group or put in one by hand), and
    /// its tab's place among its group's (0: not known).
    #[serde(default)]
    pub grouping: crate::shell::groups::Grouping,
    #[serde(default)]
    pub tab_order: u64,
    /// Its place in the stacking when saved, bottom first from 1 (0: not
    /// known), so windows back in whatever order their clients reconnect
    /// still stack as they did.
    #[serde(default)]
    pub depth: u32,
    /// The active display's workspace showing when it was saved (the
    /// same in every place saved together); before each display had its
    /// own, the one every display showed.
    #[serde(default)]
    pub showing: Option<u32>,
    /// Each display's (by its `display_key`) workspace showing when it was
    /// saved, so a restart comes back to them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<(String, u32)>,
    /// The window closed or had yet to return when the layout was saved.
    /// Older files give every place the same priority.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) closed: bool,
    /// The window closed since this app_server started.
    #[serde(skip)]
    pub(crate) closed_here: bool,
    /// Seconds since the epoch when it was recorded.
    pub at: u64,
    /// The process that showed it (0: not known, any may take it).
    #[serde(default)]
    pub pid: i32,
    /// An alert or a dialog (it names a parent, or is an alert that names
    /// none): its place is only another such window's, and a window's
    /// only a window's. (A Terminal ended while its "Close it anyway?"
    /// alert was up came back with its window at the alert's place and
    /// size: the alert's was the place remembered under its title.)
    #[serde(default)]
    pub transient: bool,
    /// The window it named as its parent, by its id here (0: none, or
    /// read from the last app_server's file). An alert's or a dialog's
    /// place is taken only by one over the same window, and the place of
    /// one over no window only by another over none. (StyledEdit's alert
    /// over its document, opened as the app came back, took the place of
    /// the run's report, which was over no window, and with it the
    /// report's keyboard hand-back: the document kept the keyboard behind
    /// its alert.)
    #[serde(skip)]
    pub parent: u64,
    /// The slot in the saved list of the window it named as its parent
    /// (0: none, `GONE_PARENT`: one gone for good), by which it finds
    /// that window after a restart, where ids start again.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub parent_slot: u64,
    /// The display it was on: its name and place. Back on that display
    /// unchanged, it is put back exactly; only after the displays changed
    /// is it fitted to them again.
    #[serde(default)]
    pub screen: Option<(String, [i32; 4])>,
    /// That display's key (`display_key`: its monitor, so it is found
    /// on another connector too), if it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_key: Option<String>,
    /// The display it left (switched off, unplugged, under the lid) and
    /// its workspace there, by `display_key`: it goes back when that
    /// display does, after a reload too (`windows_back_home`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away: Option<(String, u32)>,
    /// While away: the frame it had on that display (connector, the
    /// display's usable area, the frame), so it goes back at its own size
    /// rather than the one a smaller screen cut it down to; and whether it
    /// was moved by hand meanwhile, so it stays where it was put.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<crate::shell::tiling::Left>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
    /// Zoomed to fill its display, and the frame Restore goes back to
    /// (x, y, width, height): so again after a reload, rather than a
    /// window of the display's size that a display coming back leaves at
    /// that size.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zoomed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_zoom: Option<(i32, i32, i32, i32)>,
    /// Floated over auto-tiled windows (true) or tiled (false) by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating: Option<bool>,
    /// Its number in the saved list (from 1), which the saved auto-tiling
    /// trees name its tile by (0: none).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub slot: u64,
    /// A new window on this connection cannot claim the place again.
    #[serde(skip)]
    pub client: Option<smithay::reexports::wayland_server::backend::ClientId>,
    /// The windows under it and over it as it went (bottom first; None:
    /// not shown), so one whose app came back on its own (it lost its
    /// GPU, or only it was upgraded) is stacked among the rest as it was;
    /// and its id then, for those to be stacked beside it.
    #[serde(skip)]
    pub stacking: Option<(Vec<u64>, Vec<u64>)>,
    #[serde(skip)]
    pub id: u64,
    /// When its client disconnected without closing this window first.
    #[serde(skip)]
    pub(crate) disconnected: Option<std::time::Instant>,
    /// The key its app gave the window to be known by when it comes back
    /// (`restore_key`): found by that first, whatever its title says by
    /// then or however many have the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Travels only with a unique keyed window in this login's layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) window_name: Option<Box<crate::window_name::WindowName>>,
    /// Only a keyed window can take this part of a placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bundle: Option<Box<reload::SavedTab>>,
    /// The window was private (`WindowInfo::private`): its title is left
    /// out of what is saved (`save_layout`).
    #[serde(skip)]
    pub private: bool,
    /// The person had marked it private (`WindowMeta::marked_private`):
    /// marked again as it comes back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marked_private: bool,
}

/// The key a window's app gave it to be known by across its restarts and
/// upgrades: the xdg-toplevel-tag word `restore:KEY` (the kit's
/// `WindowOptions::restore_key`; Terminal's, a number it keeps per
/// window). A title can't tell windows apart: many may have the same, and
/// a window's may come only after it's shown (Terminal's, its shell's).
pub fn restore_key(w: &WindowElement) -> Option<String> {
    use smithay::wayland::{compositor, xdg_toplevel_tag::XdgToplevelTagSurfaceData};
    let surface = w.wl_surface()?;
    compositor::with_states(&surface, |s| {
        let tag = s.data_map.get::<XdgToplevelTagSurfaceData>()?.tag()?;
        tag.split_whitespace().find_map(|t| t.strip_prefix("restore:")).map(str::to_owned)
    })
}

/// Save unclaimed places in reverse lookup order. If another reload
/// comes before the app reconnects, all these places will be marked
/// closed and searched from the end. Keep the original indices for
/// stacking depth and the order within each set.
fn in_save_order(list: &[Placement]) -> impl DoubleEndedIterator<Item = (usize, &Placement)> {
    let all = list.iter().enumerate();
    let closed = all.clone().filter(|(_, p)| p.closed && !p.closed_here);
    let open = all.clone().filter(|(_, p)| !p.closed && !p.closed_here);
    let recent = all.filter(|(_, p)| p.closed_here);
    closed.chain(open).chain(recent)
}

fn matching_place(list: &[Placement], matches: impl Fn(&Placement) -> bool) -> Option<usize> {
    in_save_order(list).rfind(|(_, p)| matches(p)).map(|(i, _)| i)
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    Some(olo_xdg::legacy::runtime_file(std::path::Path::new(&dir), &format!("olo-layout-{display}.json")))
}

// olo-session removes the layout at logout and before a new login.
// Read the counters before load() consumes that file. Even an empty
// layout can have numbers in use earlier in this login.
pub(crate) fn load_bundles() -> Bundles {
    let mut bundles = Bundles::default();
    let Some(layout) = path() else { return bundles };
    let file = layout.with_extension("bundles.json");
    if let Ok(bytes) = std::fs::read(&file) {
        let _ = std::fs::remove_file(file);
        if layout.exists()
            && let Ok(session) = std::env::var("OLO_SESSION_PID")
            && let Ok(login) = serde_json::from_slice(&bytes)
        {
            bundles.resume(&session, login);
        }
    }
    bundles
}

/// Where the auto-tiling trees go, beside the layout.
fn trees_path() -> Option<PathBuf> {
    path().map(|p| p.with_extension("tiles.json"))
}

/// Where the DRM backend keeps the monitor last seen on each connector,
/// beside the layout (`udev::seen_monitors`).
pub(crate) fn monitors_path() -> Option<PathBuf> {
    path().map(|p| p.with_extension("monitors.json"))
}

/// The auto-tiling trees saved with the layout, if it was saved moments
/// ago (`load` comes first and says).
pub fn load_trees() -> Vec<crate::shell::autotile::SavedTree> {
    let Some(p) = trees_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&p) else { return Vec::new() };
    let _ = std::fs::remove_file(&p);
    serde_json::from_str(&text).unwrap_or_default()
}

/// Places saved by the previous app_server, if it exited moments ago.
pub fn load() -> Vec<Placement> {
    let Some(p) = path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&p) else { return Vec::new() };
    let _ = std::fs::remove_file(&p);
    let mut list: Vec<Placement> = serde_json::from_str(&text).unwrap_or_default();
    // Left by an app_server from before the rename (Tabula).
    for e in &mut list {
        e.app_id = olo_xdg::legacy::new_app_id(&e.app_id);
    }
    reload::check_places(&mut list);
    let fresh: Vec<Placement> = list.into_iter().filter(|e| now().saturating_sub(e.at) < RESTART_KEEP.as_secs()).collect();
    info!(windows = fresh.len(), "restoring window layout");
    // The groups made by hand that are coming back keep their numbers:
    // none given to a group formed before their windows show (an app's,
    // just after the restart), or two groups had one number (auto-fuzz
    // seed 41: tab places [0, 0, 1, 1] in "group 2"). Their tab places
    // too: a raise group's block of them made before they show comes
    // after theirs.
    for p in &fresh {
        crate::shell::groups::reserve_restored(&p.grouping, p.tab_order);
        if let Some(id) = p.arrangement {
            crate::shell::tiling::reserve_arrangement(id);
        }
    }
    fresh
}

/// The workspace each display showed when `list` was saved (of
/// `count`), to start on, by `display_key`; saved before each display had
/// its own, the one they all showed (under [`EVERY`]).
pub fn showing(list: &[Placement], count: u32) -> std::collections::HashMap<String, u32> {
    let last = count.max(1) - 1;
    let mut map: std::collections::HashMap<String, u32> =
        list.iter().find(|p| !p.displays.is_empty()).map(|p| p.displays.iter().map(|(k, ws)| (k.clone(), (*ws).min(last))).collect()).unwrap_or_default();
    if map.is_empty()
        && let Some(ws) = list.iter().find_map(|p| p.showing)
    {
        map.insert(EVERY.to_owned(), ws.min(last));
    }
    map
}

/// The key in `AnvilState::showing` for every display without one of its
/// own (as a layout saved before each display had its own workspaces
/// says).
pub const EVERY: &str = "*";

/// How long after a restart windows coming back wait for the display they
/// were on (DRM finds displays a second or so after the clients
/// reconnect; a display gone for good is waited for this long at most).
pub const DISPLAY_WAIT: std::time::Duration = std::time::Duration::from_secs(8);
/// How long after that what came back is checked against what was saved.
pub const CHECK_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

impl<B: Backend + 'static> AnvilState<B> {
    pub(crate) fn placement_of(&self, w: &WindowElement, focused: Option<&WlSurface>) -> Option<Placement> {
        let meta = w.meta();
        let app_id = w.app_id();
        // (Picture in picture opens in its corner, and its title, its
        // opener's, would put another window there.)
        if app_id.is_empty() || meta.pip.get() {
            return None;
        }
        // Not shown yet, it is only waiting in a cascade slot: if it is
        // one coming back, its place is the one it claimed (app_server
        // restarting just as an upgraded app reconnects mustn't lose it);
        // else it has none.
        if !meta.placed.get() {
            let p = meta.returning.borrow().clone()?;
            info!(app_id = %p.app_id, x = p.x, y = p.y, "a window coming back, not shown yet: keeping its place");
            let owner = meta.owner.borrow().clone();
            return Some(Placement {
                closed: false,
                closed_here: false,
                at: now(),
                pid: owner.as_ref().map_or(p.pid, |(pid, _)| *pid),
                client: owner.map(|(_, c)| c).or(p.client.clone()),
                private: p.private || self.is_private(w),
                ..p
            });
        }
        // Away (minimized, on a workspace not showing): where it comes back
        // to, along with its display if that moved meanwhile (`unpark`).
        let loc = self.space.element_location(w).unwrap_or_else(|| {
            let mut loc = meta.saved_location.get();
            let left = meta.left_among.borrow().clone();
            if !left.is_empty() && left != self.display_frames() {
                loc += self.display_moved(smithay::utils::Rectangle::new(loc, smithay::desktop::space::SpaceElement::geometry(w).size), &left);
            }
            loc
        });
        let size = w.content_size();
        let (tile, part) = Self::tile_state(w);
        let to_part = Self::part_zoomed(w);
        let own_frame = to_part.and_then(|_| self.own_frame(w)).map(|r| (r.loc.x, r.loc.y, r.size.w, r.size.h));
        // (A zoom along one axis or to a part is kept as those.)
        let zoomed = to_part.is_none() && Self::zoomed_axis(w).is_none() && self.is_zoomed(w);
        let pre_zoom = zoomed.then(|| Self::pre_zoom(w)).flatten().map(|r| (r.loc.x, r.loc.y, r.size.w, r.size.h));
        // (Before the decoration is borrowed below: the geometry borrows it.)
        let screen = self.screen_of(w);
        let screen_key = self.display_of(w).map(|o| crate::desktop::display_key(&o));
        Some(Placement {
            tile,
            part,
            arrangement: Self::arranged_part(w).and_then(|p| p.arrangement),
            to_part,
            own_frame,
            app_id: olo_xdg::legacy::new_app_id(&app_id),
            title: w.title(),
            x: loc.x,
            y: loc.y,
            width: size.w,
            height: size.h,
            workspace: self.workspace_of(w),
            minimized: meta.minimized.get(),
            focused: focused.is_some() && w.wl_surface().as_deref() == focused,
            rolled: w.rolled(),
            on_top: meta.on_top.get(),
            all_workspaces: meta.all_workspaces.get(),
            scratch: meta.scratch.get(),
            tab_offset: w.decoration().tab_offset,
            grouping: meta.grouping.borrow().clone(),
            tab_order: meta.tab_order.get(),
            depth: 0,
            showing: None,
            displays: Vec::new(),
            closed: false,
            closed_here: false,
            at: now(),
            pid: meta.owner.borrow().as_ref().map_or(0, |(pid, _)| *pid),
            transient: meta.opened_as_alert.get() || crate::shell::groups::placed_as_dialog(w),
            parent: self.parent_id(w),
            parent_slot: 0,
            client: meta.owner.borrow().as_ref().map(|(_, c)| c.clone()),
            screen,
            screen_key,
            away: meta.away.borrow().clone(),
            left: meta.away.borrow().as_ref().and_then(|_| crate::shell::tiling::trip_left(w)),
            moved: meta.away.borrow().is_some() && meta.moved_on_purpose.get(),
            zoomed,
            pre_zoom,
            key: restore_key(w),
            window_name: w.save_window_name(),
            bundle: self.bundles.save_tab(w.id()).map(Box::new),
            floating: Self::float_override(w),
            slot: 0,
            stacking: None,
            disconnected: None,
            id: w.id(),
            private: self.is_private(w),
            marked_private: meta.marked_private.get(),
        })
    }

    /// The display `p` was saved on, if it is here: by its monitor (it may
    /// be on another connector now), else by its connector.
    pub(crate) fn saved_display(&self, p: &Placement) -> Option<smithay::output::Output> {
        let (name, _) = p.screen.as_ref()?;
        let by_key = p.screen_key.as_ref().filter(|k| *k != name).and_then(|k| self.space.outputs().find(|o| crate::desktop::display_key(o) == *k));
        by_key.or_else(|| self.space.outputs().find(|o| o.name() == *name)).cloned()
    }

    /// Where `p` goes: the same place on the display it was saved on,
    /// wherever that display is now (the displays may be arranged
    /// otherwise for now: found one by one after a restart, each shifting
    /// the rest; or set up in another order). Else where it was saved.
    pub(crate) fn saved_location(&self, p: &Placement) -> Point<i32, smithay::utils::Logical> {
        Point::from((p.x, p.y)) + self.saved_shift(p)
    }

    /// How far what `p` saved moves to be on its display as the displays
    /// are now: its frame, and the own frame a part zoom kept (none: its
    /// display isn't here, or it saved none).
    pub(crate) fn saved_shift(&self, p: &Placement) -> Point<i32, smithay::utils::Logical> {
        let on = |o: smithay::output::Output| {
            let (_, [x, y, _, _]) = p.screen.as_ref()?;
            let g = self.space.output_geometry(&o)?;
            Some(display_shift(Point::from((*x, *y)), g.loc))
        };
        self.saved_display(p).and_then(on).unwrap_or_default()
    }

    /// The display `w` is on (away, the one it left), its name and place.
    fn screen_of(&self, w: &WindowElement) -> Option<(String, [i32; 4])> {
        let o = self.display_of(w)?;
        let g = self.space.output_geometry(&o)?;
        Some((o.name(), [g.loc.x, g.loc.y, g.size.w, g.size.h]))
    }

    /// The id of the window `w` names as its parent (0: none): the one it
    /// was over, though that went a moment before it.
    fn parent_id(&self, w: &WindowElement) -> u64 {
        if !w.0.toplevel().is_some_and(|t| t.parent().is_some()) {
            return 0;
        }
        self.parent_window(w).map_or_else(|| w.meta().parent_went.get(), |p| p.id())
    }

    /// Remember a window that is going away (it may come straight back, as
    /// when an app re-executes itself after an upgrade). Not one closed by
    /// hand: a window of the same title its app opens later is a new one
    /// (StyledEdit's next "Untitled 1" opens where the person is, not
    /// where the last one was closed).
    pub fn remember_placement(&mut self, w: &WindowElement, disconnected: bool) {
        if w.meta().closed_by_hand() {
            return;
        }
        let focused = self.seat.get_keyboard().and_then(|k| k.current_focus()).and_then(|f| f.wl_surface().map(|s| s.into_owned()));
        if let Some(mut p) = self.placement_of(w, focused.as_ref()) {
            p.closed = true;
            p.closed_here = true;
            p.disconnected = disconnected.then(std::time::Instant::now);
            // Destroying the toplevel on a live connection closes this window.
            // Its geometry may still be useful if the app starts again.
            if !disconnected {
                p.window_name = None;
            }
            // A client's windows go one after another as it disconnects:
            // each is placed among them all, by the stacking before the
            // first went.
            let client = w.meta().owner.borrow().as_ref().map(|(_, c)| c.clone());
            let ids = match (&self.closing_stack, &client) {
                (Some((ids, c, at)), Some(client)) if c == client && at.elapsed() < Duration::from_millis(500) && ids.contains(&w.id()) => ids.clone(),
                _ => {
                    let ids: Vec<u64> = self.space.elements().map(|e| e.id()).collect();
                    self.closing_stack = client.map(|c| (ids.clone(), c, std::time::Instant::now()));
                    ids
                }
            };
            p.stacking = ids.iter().position(|&id| id == w.id()).map(|i| (ids[..i].to_vec(), ids[i + 1..].to_vec()));
            // One put back after a restart a moment ago keeps the depth
            // it was put back at: while the others are still coming
            // back, what's around it here isn't yet what it is to be
            // among (an app told to become its new version after it had
            // come back to the new app_server found nothing under it,
            // and returned to the bottom of the stack).
            // (One that went before it was shown has the depth it claimed
            // already, `placement_of`.)
            if let Some((depth, _)) = w.meta().restored_depth.get().filter(|(_, at)| at.elapsed() < KEEP) {
                p.depth = depth;
            }
            info!(window = w.id(), app_id = %p.app_id, depth = p.depth, under = ?p.stacking.as_ref().map(|s| s.0.clone()), "a window went: its place remembered");
            self.layout.retain(|e| now().saturating_sub(e.at) < RESTART_KEEP.as_secs());
            if self.layout.len() >= MAX_REMEMBERED {
                self.layout.remove(0);
            }
            self.layout.push(p);
            reload::check_places(&mut self.layout);
        }
    }

    /// Write every window's place for the next app_server.
    pub fn save_layout(&mut self) {
        let Some(path) = path() else { return };
        let focused = self.seat.get_keyboard().and_then(|k| k.current_focus()).and_then(|f| f.wl_surface().map(|s| s.into_owned()));
        // Bottom-most first, so restoring in order rebuilds the stacking
        // (one not shown yet keeps the depth it is coming back to).
        // Among those showing, the windows that went a moment ago and
        // are coming back to the next app_server (their apps told to
        // become their new versions as this one is told to go: an
        // upgrade): each where it was (`Placement::stacking`). Without a
        // depth they came back in whatever order their app showed them,
        // and two windows of one app changed places under a third, four
        // upgrades in six.
        let showing: Vec<u64> = self.space.elements().map(|w| w.id()).collect();
        // A returning window waits offscreen for its display or its
        // parent. It already claimed its place from self.layout.
        let mut windows = self.all_windows();
        for w in self.waiting_for_display.iter().chain(&self.waiting_for_parent) {
            if w.alive() && w.meta().returning.borrow().is_some() && !windows.contains(w) {
                windows.push(w.clone());
            }
        }
        // Those that went: still away (remembered), or back already and
        // not shown yet (one that reconnected just as this app_server is
        // told to go keeps the place it claimed, `placement_of`).
        let back: Vec<(usize, Placement)> = windows.iter().enumerate().filter(|(_, w)| !w.meta().placed.get()).filter_map(|(i, w)| w.meta().returning.borrow().clone().map(|p| (i, p))).collect();
        let away = self.layout.iter().enumerate().filter(|(_, p)| now().saturating_sub(p.at) < KEEP.as_secs()).map(|(at, p)| (WasAt::Remembered(at), p));
        let went: Vec<(WasAt, &Placement)> = away.chain(back.iter().map(|(i, p)| (WasAt::Back(*i), p))).filter(|(_, p)| p.stacking.is_some()).collect();
        let gone: Vec<Gone<'_>> = went.iter().enumerate().filter_map(|(at, (_, p))| p.stacking.as_ref().map(|(under, over)| Gone { at, id: p.id, under, over })).collect();
        let order = stacking_order(&showing, &gone);
        let depth_of = |who: Who| order.iter().position(|w| *w == who).map_or(0, |i| i as u32 + 1);
        let depth_of_gone = |was: WasAt| went.iter().position(|(w, _)| *w == was).map_or(0, |at| depth_of(Who::Gone(at)));
        // (With each open window's ids, for the places over them: its
        // own, and the id and the slot it came back from.)
        struct Open {
            id: u64,
            was: u64,
            slot: u64,
        }
        let (here, mut list): (Vec<Open>, Vec<Placement>) = windows
            .iter()
            .enumerate()
            .filter_map(|(i, w)| {
                let p = self.placement_of(w, focused.as_ref())?;
                let depth = if i < showing.len() && w.meta().placed.get() {
                    depth_of(Who::Showing(i))
                } else {
                    match depth_of_gone(WasAt::Back(i)) {
                        0 => p.depth,
                        depth => depth,
                    }
                };
                let meta = w.meta();
                Some((Open { id: w.id(), was: meta.was.get(), slot: meta.slot.get() }, Placement { depth, ..p }))
            })
            .unzip();
        let open = list.len();
        list.extend(in_save_order(&self.layout).map(|(at, p)| {
            let depth = match depth_of_gone(WasAt::Remembered(at)) {
                0 => p.depth,
                depth => depth,
            };
            // Even a window open at the last save can still be missing
            // at this one. Its place now follows every open window.
            Placement { depth, closed: true, closed_here: false, ..p.clone() }
        }));
        // The slot each came back from after the last restart (0: none),
        // which a place over it read from that file still names.
        let came_from: Vec<u64> = list
            .iter()
            .enumerate()
            .map(|(i, p)| match p.slot {
                0 if i < open => here[i].slot,
                slot => slot,
            })
            .collect();
        let (active, displays) = (self.workspace(), self.showing.iter().map(|(k, ws)| (k.clone(), *ws)).collect::<Vec<_>>());
        for (i, p) in list.iter_mut().enumerate() {
            p.showing = Some(active);
            p.displays = displays.clone();
            p.slot = i as u64 + 1;
        }
        // Each alert's or dialog's place names its parent's slot: the
        // window open by its id, by the id it came back from, or (back but
        // not shown yet) by the id of the place it claimed; the one
        // remembered by its id then; or the one back from the slot it
        // names after the last restart.
        let parent_slots: Vec<u64> = list
            .iter()
            .map(|p| {
                let is_parent = |j: usize| match (p.parent, p.parent_slot) {
                    (0, 0) => false,
                    (0, slot) => came_from[j] == slot,
                    (id, _) => list[j].id == id || (j < open && (here[j].id == id || here[j].was == id)),
                };
                match (0..list.len()).find(|&j| is_parent(j)) {
                    Some(j) => j as u64 + 1,
                    None if p.parent != 0 || p.parent_slot != 0 => GONE_PARENT,
                    None => 0,
                }
            })
            .collect();
        for (p, slot) in list.iter_mut().zip(parent_slots) {
            p.parent_slot = slot;
        }
        // During an upgrade several programs can re-exec before app_server
        // stops. Ignore the keyboard handoffs between those disconnects.
        // Leave a later choice alone, and skip clients that closed their
        // windows or exited.
        let reconnecting: std::collections::HashSet<u64> = list
            .iter()
            .filter(|p| p.id != 0 && p.disconnected.is_some_and(|t| t.elapsed() < KEEP && !self.chose_since(t)) && p.pid > 0 && std::path::Path::new(&format!("/proc/{}", p.pid)).exists())
            .map(|p| p.id)
            .collect();
        if let Some(first) = list.iter().filter(|p| p.focused && reconnecting.contains(&p.id)).min_by_key(|p| p.disconnected).map(|p| p.id) {
            for p in list.iter_mut().filter(|p| !p.closed || reconnecting.contains(&p.id)) {
                p.focused = p.id == first;
            }
        }
        let layouts = self.auto_trees_as_laid_out(&reconnecting, &mut list);
        // Each tile names its window's slot or all its group's slots.
        let slot_of = |id: u64| here.iter().position(|w| w.id == id).map(|i| list[i].slot);
        // A tile with only an app and title must name the slot the
        // returning window will claim.
        let like = |app_id: &str, title: &str| matching_place(&list, |p| p.app_id == app_id && p.title == title).map(|i| list[i].slot);
        let slots = |id: u64| -> Vec<u64> {
            let Some(w) = windows.iter().find(|w| w.id() == id) else {
                // A title can change between the last layout and the close.
                // The old id stays on the placement until a returning
                // window is shown. Then the window keeps it in `was`.
                if let Some(p) = list.iter().find(|p| p.id == id) {
                    return vec![p.slot];
                }
                if let Some(slot) = windows.iter().find(|w| w.meta().was.get() == id).and_then(|w| slot_of(w.id())) {
                    return vec![slot];
                }
                return self.auto_known(id).and_then(|(app_id, title)| like(&app_id, &title)).into_iter().collect();
            };
            let group = self.groups.place(w).map(|(n, _)| n);
            let mut out: Vec<u64> = slot_of(id).into_iter().collect();
            // Its tabs: its group's windows on its display's workspace.
            let here = |o: &WindowElement| self.workspace_of(o) == self.workspace_of(w) && self.display_of(o) == self.display_of(w);
            if let Some(g) = group {
                out.extend(windows.iter().filter(|o| o.id() != id && self.groups.place(o).map(|(n, _)| n) == Some(g) && here(o)).filter_map(|o| slot_of(o.id())));
            }
            out
        };
        let trees: Vec<crate::shell::autotile::SavedTree> = layouts
            .into_iter()
            .map(|((workspace, output), t)| {
                // (Its main window pinned and any locked slots: by saved place.)
                let key = (workspace, output.clone());
                let pinned = self.pinned_main_of(&key).and_then(|id| slots(id).first().copied());
                let locked = self.locked_slots_of_key(&key).into_iter().filter_map(|(id, tile)| Some((slots(id).first().copied()?, tile))).collect();
                crate::shell::autotile::SavedTree { workspace, output, tree: crate::shell::autotile::SavedNode::of(&t, &slots, &like), pinned, locked }
            })
            .collect();
        if let Some(tp) = trees_path() {
            match serde_json::to_string(&trees) {
                Ok(text) if !trees.is_empty() => {
                    if let Err(e) = std::fs::write(&tp, text) {
                        warn!(?e, "could not save the auto-tiling trees");
                    }
                }
                _ => {
                    let _ = std::fs::remove_file(&tp);
                }
            }
        }
        reload::check_places(&mut list);
        let file = path.with_extension("bundles.json");
        if let Some(login) = self.bundles.login(std::env::var("OLO_SESSION_PID").unwrap_or_default()) {
            if let Err(e) = serde_json::to_vec(&login).map_err(std::io::Error::other).and_then(|bytes| std::fs::write(&file, bytes)) {
                let _ = std::fs::remove_file(file);
                warn!(?e, "could not save tab bundle numbers");
            }
        } else {
            let _ = std::fs::remove_file(file);
        }
        // The tile tree above can use a title to find a closed window's slot.
        // On disk the key suffices. Older readers still require a string.
        // A private window's title is kept nowhere (`WindowInfo::private`):
        // it comes back by its key, or as its process's (`take_placement`).
        for p in &mut list {
            if p.key.is_some() || p.private {
                p.title.clear();
            }
        }
        match serde_json::to_string(&list) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    warn!(?e, "could not save window layout");
                } else {
                    info!(windows = list.len(), depths = ?list.iter().map(|p| (p.slot, p.depth)).collect::<Vec<_>>(), "saved window layout");
                }
            }
            Err(e) => warn!(?e, "could not encode window layout"),
        }
    }

    /// The remembered place `window` is coming back to, if it is one
    /// coming back (see the top of this file); taken from the list.
    fn take_placement(&mut self, window: &WindowElement) -> Option<Placement> {
        if self.layout.is_empty() {
            return None;
        }
        let (app_id, title) = (window.app_id(), window.title());
        if app_id.is_empty() {
            return None;
        }
        // Places are kept under new app ids: a program from before the
        // rename (Tabula) has its old one until it re-executes.
        let app_id = olo_xdg::legacy::new_app_id(&app_id);
        let owner = window.meta().owner.borrow().clone();
        let age = |e: &Placement| now().saturating_sub(e.at);
        // The same process, reconnected or re-executed.
        let same = |e: &Placement| age(e) < KEEP.as_secs() && owner.as_ref().is_none_or(|(pid, _)| e.pid == 0 || e.pid == *pid);
        // An alert or a dialog of an app started again is a new one: in
        // the middle of the screen or over its parent, not where the last
        // one was (which may have been on a screen of another size).
        let transient = crate::shell::groups::placed_as_dialog(window);
        // The app started again: its old process is gone.
        let restarted = |e: &Placement| {
            !transient && age(e) < RESTART_KEEP.as_secs() && e.pid > 0 && owner.as_ref().is_some_and(|(pid, _)| e.pid != *pid) && !std::path::Path::new(&format!("/proc/{}", e.pid)).exists()
        };
        // Over a window, only the place of one that was over that window:
        // by its id here, the id it came back from, or the slot it came
        // back from after a restart. (Not found, it names one gone: no
        // place is its.) Over none, only the place of one over none.
        let parent = window.0.toplevel().is_some_and(|t| t.parent().is_some()).then(|| {
            self.parent_window(window).map_or((0, 0, 0), |p| {
                let meta = p.meta();
                let back = meta.returning.borrow();
                (p.id(), back.as_ref().map_or(meta.was.get(), |b| b.id), back.as_ref().map_or(meta.slot.get(), |b| b.slot))
            })
        });
        let over = |e: &Placement| match parent {
            Some((id, was, slot)) => (e.parent != 0 && (e.parent == id || e.parent == was)) || (e.parent_slot != 0 && e.parent_slot == slot),
            None => e.parent == 0 && e.parent_slot == 0,
        };
        // By the key its app gave it, if it gave one: that window's place,
        // and no other's.
        let key = restore_key(window);
        let theirs = |e: &Placement| e.app_id == app_id && e.transient == transient && over(e) && owner.as_ref().is_none_or(|(_, client)| e.client.as_ref() != Some(client));
        let eligible = |e: &Placement| theirs(e) && (same(e) || restarted(e));
        let i = key.as_ref().and_then(|_| matching_place(&self.layout, |e| e.key == key && eligible(e)));
        let i = i.or_else(|| matching_place(&self.layout, |e| e.key.is_none() && e.title == title && eligible(e)));
        // Titles can change (a terminal's follows its directory). An
        // alert's or a dialog's can't: it is all that tells it from another
        // over the same window. (StyledEdit's alert over its document took
        // the place of the Header & Footer dialog that had been over the
        // document, 20 points off its own centre.)
        let i = i.or_else(|| matching_place(&self.layout, |e| !transient && e.key.is_none() && theirs(e) && same(e)))?;
        let claimed = self.layout.remove(i);
        // Reload lost the old connection id. A window that was open then
        // can have closed twins in the file. Keep them for a disconnect,
        // but a new window on this connection must open as new.
        if !claimed.closed
            && let Some((_, client)) = &owner
        {
            for p in &mut self.layout {
                if p.closed && !p.closed_here && p.pid == claimed.pid && p.key == claimed.key && (p.key.is_some() || p.title == claimed.title) && theirs(p) {
                    p.client = Some(client.clone());
                }
            }
        }
        Some(claimed)
    }

    /// On a window's first commit, before its first configure: if it is
    /// coming back, claim its place and ask for its old size.
    pub fn claim_placement(&mut self, surface: &WlSurface) {
        let Some(window) = self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned() else { return };
        if window.meta().placed.get() || window.meta().returning.borrow().is_some() || window.meta().pip.get() {
            return;
        }
        if window.meta().launch_place.borrow().is_some() {
            self.fit_first_screen_configure(surface, &window);
            return;
        }
        let Some(p) = self.take_placement(&window) else {
            self.fit_first_screen_configure(surface, &window);
            return;
        };
        // Back into a group on screen: the group's size now, not the one
        // saved (`returning_group_size`).
        let display = self.saved_display(&p);
        let group = self.returning_group_size(&window, &p.grouping, display.as_ref());
        // A fixed-size window (an alert) is the size it asks for now: its
        // text, or the version drawing it, may have changed since.
        if p.width > 0
            && p.height > 0
            // A fullscreen request before the first commit already set the size of its output.
            && !window.meta().fullscreen.get()
            && crate::shell::tiling::resizable(&window)
            && let Some(toplevel) = window.0.toplevel()
        {
            let size = group.unwrap_or_else(|| (p.width, p.height).into());
            // Never under the least it says it needs now: the version back
            // may need more room than the one whose size was kept.
            let least = smithay::wayland::compositor::with_states(surface, |s| s.cached_state.get::<smithay::wayland::shell::xdg::SurfaceCachedState>().current().min_size);
            let size: smithay::utils::Size<i32, smithay::utils::Logical> = (size.w.max(least.w), size.h.max(least.h)).into();
            if size != group.unwrap_or_else(|| (p.width, p.height).into()) {
                info!(window = window.id(), app_id = window.app_id(), w = size.w, h = size.h, "back: at least the size it needs now");
            }
            if group.is_some_and(|g| g != (p.width, p.height).into()) {
                info!(window = window.id(), app_id = window.app_id(), w = size.w, h = size.h, "back into its group: at the group's size");
            }
            toplevel.with_pending_state(|state| state.size = Some(size));
        }
        // (The person's mark comes back with it, before it is next listed.)
        if p.marked_private {
            window.meta().marked_private.set(true);
        }
        *window.meta().returning.borrow_mut() = Some(p);
    }

    /// On a window's first showing: put it back where it was, if it is
    /// coming back. True when it isn't, so it is still to be placed.
    pub fn restore_placement(&mut self, surface: &WlSurface) -> bool {
        let Some(window) = self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned() else {
            return false;
        };
        let meta = window.meta();
        let (before, active) = meta.focus_before.take();
        if meta.placed.replace(true) {
            return false;
        }
        // Claimed at its first commit, or (its title came later) now.
        let claimed = meta.returning.borrow_mut().take();
        if meta.launch_place.borrow().is_some() {
            self.layout.extend(claimed);
            return true;
        }
        let Some(mut p) = claimed.or_else(|| self.take_placement(&window)) else { return true };
        // (Coming back: its place decides its keyboard, below, not what
        // was kept for it as a new window: `focus_when_drawn`.)
        meta.focus_when_drawn.set(None);
        // An app started again whose windows are pinned (the window
        // menu's Pin ▸): its pin is where it goes, on the display and
        // workspace it opens on now, not where its window was
        // (`place_by_app_pin`). The same process coming back (app_server
        // restarted, the app re-executed for an upgrade) is as it was.
        let started_again = p.pid > 0 && meta.owner.borrow().as_ref().is_some_and(|(pid, _)| *pid != p.pid);
        if started_again && self.settings.tiling.app_pin(&window.app_id()).is_some() {
            self.restore_window_name(&window, &mut p);
            info!(window = window.id(), app_id = window.app_id(), "started again and pinned: to its pin, not where it was");
            return true;
        }
        // An app can request full screen on a different display before it draws.
        // The first configure and the later placement check must agree on that display.
        if meta.fullscreen.get()
            && let Some(at) = self.space.element_location(&window)
        {
            (p.x, p.y) = (at.x, at.y);
            p.screen = self.screen_of(&window);
            p.screen_key = self.display_of(&window).map(|o| crate::desktop::display_key(&o));
        }
        // Its display not found yet (just after a restart: DRM finds them
        // after the clients are back): it waits out of sight, its place
        // kept, rather than be fitted onto another (`displays_changed`).
        if let Some((name, _)) = &p.screen
            && self.display_wait_until.is_some_and(|t| std::time::Instant::now() < t)
            && self.saved_display(&p).is_none()
        {
            info!(window = window.id(), app_id = window.app_id(), display = %name, "back before its display: waiting for it");
            meta.placed.set(false);
            *meta.returning.borrow_mut() = Some(p);
            self.space.unmap_elem(&window);
            if !self.waiting_for_display.contains(&window) {
                self.waiting_for_display.push(window.clone());
            }
            return false;
        }
        self.restore_window_name(&window, &mut p);
        // Back in the tile kept for it (`auto_claim_returning`): where
        // that is now, at its size, not where it was saved.
        let in_tile = self.in_auto_tile(&window);
        // A hidden Scrolling column can lie wholly beyond either edge. Without
        // its strip, fit the whole column before the tile solver moves its
        // edges independently and squeezes it to the client's minimum width.
        if !in_tile
            && !meta.fullscreen.get()
            && p.tile == Some(olo_protocol::Tile::Cell)
            && p.arrangement.is_none()
            && let Some((x, y, width, height)) = p.part
            && (x < 0.0 || x + width > 1.0)
            && let Some(output) = self.saved_display(&p).or_else(|| self.window_output(&window))
            && let Some(area) = self.tile_area(&output)
        {
            // Scrolling recorded the frame after taking out the gap.
            let width = width.min(1.0);
            let visible = (x.clamp(0.0, 1.0 - width), y, width, height);
            let frame = crate::shell::tiling::part(area, visible, 0);
            p.part = Some(crate::shell::tiling::fraction_of(area, frame, self.tile_gap()));
            let at = frame.loc - self.saved_shift(&p);
            (p.x, p.y) = (at.x, at.y);
        }
        let at = self.space.element_location(&window).filter(|_| in_tile).unwrap_or_else(|| self.saved_location(&p));
        // A later window of an act not raised yet, or a window of a group
        // superseded: the act gives the keyboard (raise_group.rs), and
        // this window takes none, nor is made the active one, nor kept as
        // one coming back with the keyboard.
        let quiet = self.quiet(&window);
        let focused = p.focused && !quiet;
        self.space.map_element(window.clone(), at, focused);
        info!(window = window.id(), app_id = window.app_id(), slot = p.slot, key = ?p.key, tab_order = p.tab_order, x = at.x, y = at.y, display = ?p.screen_key.as_ref().or(p.screen.as_ref().map(|s| &s.0)), "put back where it was");
        if p.bundle.is_some() {
            self.bundles.claim(window.id(), &window.app_id(), restore_key(&window).as_deref(), &p);
        }
        self.restored.push((window.clone(), p.clone()));
        meta.used_saved_place.set(true);
        meta.put_back.set(true);
        self.auto_note_returning(&window);
        meta.slot.set(p.slot);
        meta.was.set(p.id);
        if p.floating.is_some() {
            Self::restore_float_override(&window, p.floating);
        }
        meta.restored_part.set(p.tile.map(|t| p.part.unwrap_or(t.fraction())));
        if !in_tile {
            let part = p.part.map(|fraction| crate::shell::tiling::ArrangedPart { fraction, arrangement: p.arrangement });
            Self::restore_tile(&window, p.tile, part);
            // (Zoomed to a part again, with its own frame to go back to.)
            if let Some(part) = p.to_part {
                Self::set_zoomed_to_part(&window, Some(part));
                // (On its display as it is now, as its place is: kept
                // as saved, with the displays changed round since, Restore
                // took it to the one now where its display was: Astra's
                // review, 2026-11-29.)
                if let Some((x, y, w, h)) = p.own_frame {
                    let at = Point::from((x, y)) + self.saved_shift(&p);
                    Self::keep_own_frame(&window, smithay::utils::Rectangle::new(at, (w, h).into()));
                }
            }
        }
        window.decoration().rolled = p.rolled;
        window.meta().on_top.set(p.on_top);
        window.meta().all_workspaces.set(p.all_workspaces);
        window.meta().scratch.set(p.scratch);
        // (Its home while that display is away, as before the reload.)
        if p.away.is_some() {
            window.meta().away.replace(p.away.clone());
            window.meta().moved_on_purpose.set(p.moved);
        }
        window.decoration().tab_offset = p.tab_offset;
        // A window of an app started again is another window that only
        // has the same title ("Untitled 2"): its place, not a group it
        // was put in by hand (it would join another app's windows).
        let restarted = p.pid > 0 && meta.owner.borrow().as_ref().is_some_and(|(pid, _)| *pid != p.pid);
        let grouping = match &p.grouping {
            crate::shell::groups::Grouping::With(_) if restarted => crate::shell::groups::Grouping::Auto,
            g => g.clone(),
        };
        crate::shell::groups::note_restored(&grouping, p.tab_order);
        *meta.grouping.borrow_mut() = grouping;
        if p.tab_order > 0 {
            meta.tab_order.set(p.tab_order);
        }
        // A wider floating dialog can move its center onto the next
        // display. Fit it on the saved display before refit chooses one.
        if !in_tile && !p.zoomed && window.0.toplevel().is_some_and(crate::shell::groups::is_dialog) {
            let fitted = self.rechecked_location(&window, &p);
            if fitted != at {
                self.space.relocate_element(&window, fitted);
            }
        }
        // The displays may have changed since it was there: in its tile on
        // the display it is on, or else onto one if it is out of reach. A
        // window of its own size back on the display it was on, as it was,
        // is exactly as it was (one bigger than the room beside Deskbar,
        // which may not be back yet, isn't squeezed into it).
        // (Its display by who it is and its size: where the displays are
        // arranged doesn't matter, it went back to the same place on it.)
        let size = |s: &(String, [i32; 4])| (s.1[2], s.1[3]);
        let same_size = p.screen.as_ref().map(size) == self.screen_of(&window).as_ref().map(size);
        let its_display = self.saved_display(&p).is_some_and(|o| self.display_of(&window).as_ref() == Some(&o));
        if !in_tile && (!self.own_size(&window) || !same_size || !its_display) {
            self.refit(&window);
        }
        // Zoomed again, Restore going back to the frame it had.
        if p.zoomed && !in_tile && !meta.fullscreen.get() {
            let pre = p.pre_zoom.map(|(x, y, w, h)| smithay::utils::Rectangle::new(Point::from((x, y)) + self.saved_shift(&p), (w, h).into()));
            self.zoom_restored(&window, pre);
        }
        // The trip it was on, after its zoom: the arrangement it goes back
        // to with its display is the one it has now, zoomed or not.
        if let Some(left) = p.left.as_ref().filter(|_| p.away.is_some()) {
            Self::restore_trip(&window, left);
        }
        meta.restored_focus.set(focused.then(std::time::Instant::now));
        // Its app came back on its own (the same process on a new
        // connection: it lost its GPU, or only it was upgraded) while the
        // other windows stayed.
        // (`id`: remembered by this app_server, not from the last one's file.)
        let alone = p.id != 0 && p.pid > 0 && meta.owner.borrow().as_ref().is_some_and(|(pid, _)| *pid == p.pid);
        // It (or one opened after it, not shown yet) still has the
        // keyboard it took as it opened: not given since to one put back
        // focused. (A quiet window took none.)
        let took = !quiet && self.focused_window().is_some_and(|f| f == window || !f.meta().placed.get());
        // The window whose keyboard this gives, and where it went (to it,
        // or to an alert over it): checked again once stacked, below.
        let mut gave: Option<(WindowElement, WindowElement)> = None;
        // A dialog with the keyboard. A new one that hasn't drawn yet
        // takes the keyboard back as it draws, below.
        let child = self.focused_dialog(&window, p.id == 0 && !p.closed);
        let newcomer = child.as_ref().filter(|(c, drawn)| !drawn && !self.held(c) && !c.meta().placed.get() && c.meta().returning.borrow().is_none()).map(|(c, _)| c.clone());
        if p.minimized {
            // Minimized, on its own workspace (showing or not).
            self.minimize(&window);
            if p.workspace != self.workspace_of(&window) {
                self.move_to_workspace(&window, p.workspace);
            }
        } else if p.workspace != self.workspace_of(&window) {
            self.move_to_workspace(&window, p.workspace);
        } else if quiet {
            // (Above.)
        } else if let Some((child, true)) = child {
            // An alert or a dialog it opened as its app started, shown
            // before it, has the keyboard: it keeps it, over it. (An
            // alert shown over it comes before a dialog: `alert_over`.)
            let over = self.is_or_over(child.clone(), &window);
            let to = self.alert_over(&window).filter(|_| over).unwrap_or(child);
            self.focus_window(&to);
            gave = over.then(|| (window.clone(), to));
        } else if p.focused {
            // (To the alert shown over it, if one is: `alert_over`.)
            let to = self.alert_over(&window).unwrap_or_else(|| window.clone());
            self.focus_window(&to);
            gave = Some((window.clone(), to));
        } else if alone {
            // (Below.)
        } else {
            // New windows come up focused, but while windows are coming
            // back after a restart, the one that had focus keeps it. (Not
            // later: a dialog opened again a minute on must come up in
            // front, not under that window.)
            // (Not a later window of an act not raised yet: the act gives
            // the keyboard, raise_group.rs.)
            // (To the alert shown over that window, if one is, though:
            // `alert_over`.)
            let coming_back = |w: &&WindowElement| !self.held(w) && w.meta().restored_focus.get().is_some_and(|t| t.elapsed() < KEEP);
            let front = self.space.elements().rev().find(coming_back).cloned().unwrap_or_else(|| window.clone());
            let to = self.alert_over(&front).unwrap_or_else(|| front.clone());
            self.focus_window(&to);
            gave = Some((front, to));
        }
        let chain_gave = gave.is_some();
        // It took the keyboard as it opened, as new windows do, and became
        // the active window (and putting it away may have handed them on):
        // back to what had them. Not to a later window of an act not
        // raised yet, which the act gives them (raise_group.rs): it keeps
        // them till then.
        let held_surface = |s: &WlSurface| self.window_for_surface(s).map_or_else(|| self.raise_groups.held(s, None), |w| self.held(&w));
        let to_held = before.as_ref().and_then(|b| b.wl_surface()).is_some_and(|s| held_surface(&s)) || active.as_ref().is_some_and(|w| self.held(w));
        // An alert over the window that had them, or over a window over
        // that one (beside another alert over it), keeps them, and the
        // front one of those alerts has them once stacked (below). Handed
        // back, they went to its parent behind it, and Return typed into
        // StyledEdit's document instead of answering its alert. (A dialog
        // that isn't an alert, a Find panel, gives them back.)
        let parent = self.parent_window(&window).filter(|_| crate::shell::groups::is_alert(&window));
        let before_window = before.as_ref().and_then(|b| b.wl_surface()).and_then(|s| self.window_for_surface(&s));
        let over_before = parent.as_ref().zip(before_window).is_some_and(|(parent, b)| self.is_or_over(b, parent));
        if alone && !p.focused && took && !to_held && over_before && gave.is_none() {
            gave = parent.map(|parent| (parent, window.clone()));
        }
        if alone && !p.focused && took && !to_held && !over_before {
            if let Some(keyboard) = self.seat.get_keyboard()
                && let Some(before) = before.filter(smithay::utils::IsAlive::alive)
                && keyboard.current_focus().as_ref() != Some(&before)
            {
                keyboard.set_focus(self, Some(before), smithay::utils::SERIAL_COUNTER.next_serial());
            }
            let active = active.filter(|w| self.space.element_location(w).is_some());
            for w in self.space.elements() {
                smithay::desktop::space::SpaceElement::set_activate(w, active.as_ref() == Some(w));
            }
        }
        // By its depth after a restart (one that came back, went again
        // and is back once more among those still returning included);
        // else, back on its own, by what was around it as it went.
        info!(window = window.id(), app_id = %p.app_id, depth = p.depth, alone, was = p.id, by_ids = p.stacking.is_some(), shown = self.space.element_location(&window).is_some(), "its place in the stacking");
        if p.depth > 0 && self.space.element_location(&window).is_some() {
            meta.restored_depth.set(Some((p.depth, std::time::Instant::now())));
            self.restack_returning(&window, p.depth);
        } else if alone
            && let Some((under, over)) = &p.stacking
            && self.space.element_location(&window).is_some()
        {
            self.restack_alone(&window, under, over);
        }
        // Stacked again, another alert over the window whose keyboard
        // this gave may be in front of the one given it (two alerts back
        // over a document in another order than they were stacked): the
        // front one takes it, as the person sees them.
        if let Some((base, to)) = gave
            && self.focused_window().as_ref() == Some(&to)
            && let Some(front) = self.alert_over(&base).filter(|f| *f != to)
        {
            self.focus_window(&front);
        }
        // A new dialog over it, not drawn yet, gave up the
        // keyboard to a window that isn't an alert: it takes it back as it
        // draws, if that window still has it (`give_when_drawn`). (Given
        // to an alert instead, the keyboard stays with the alert.)
        if chain_gave
            && let Some(newcomer) = newcomer
            && let Some(now) = self.focused_window().filter(|f| *f != newcomer && !crate::shell::groups::is_alert(f))
        {
            newcomer.meta().focus_when_drawn.set(Some(crate::desktop::FocusWhenDrawn::From(now.id())));
        }
        // A quiet window stays behind the window with the keyboard, as it
        // opened: mapping it here put it on top, and its act, or none if
        // its group was superseded, places it from there (raise_group.rs).
        if quiet
            && let Some(front) = self.focused_window().or_else(|| self.focused_bundle()).filter(|f| *f != window)
            && self.space.elements().position(|w| *w == window) > self.space.elements().position(|w| *w == front)
        {
            self.stack_under(&window, &front);
        }
        false
    }

    /// Put `window`, back on its own, where it was among the others (by
    /// their ids, `Placement::stacking`): at the bottom if it was; else
    /// over the highest of those under it still here; else under the
    /// lowest of those over it. (Its app's other windows come back too,
    /// in any order, each finding its place among those here.)
    fn restack_alone(&mut self, window: &WindowElement, under: &[u64], over: &[u64]) {
        let stack: Vec<WindowElement> = self.space.elements().filter(|w| *w != window).cloned().collect();
        let at = |id: &u64| stack.iter().position(|w| w.id() == *id || w.meta().was.get() == *id);
        if under.is_empty() {
            self.space.lower_element(window);
        } else if let Some(i) = under.iter().rev().find_map(at) {
            self.space.raise_element_above(window, &stack[i], false);
        } else if let Some(i) = over.iter().find_map(at) {
            match i.checked_sub(1) {
                Some(below) => self.space.raise_element_above(window, &stack[below], false),
                None => self.space.lower_element(window),
            }
        }
        self.keep_children_above();
    }

    /// Put the windows back before `window` (at `depth`) that were over it
    /// just over it again, highest first, so the stacking comes back
    /// whatever order their clients reconnected in. Windows opened since
    /// stay where they are.
    fn restack_returning(&mut self, window: &WindowElement, depth: u32) {
        let mut over: Vec<(u32, WindowElement)> =
            self.space.elements().filter(|w| *w != window).filter_map(|w| w.meta().restored_depth.get().filter(|(d, t)| *d > depth && t.elapsed() < KEEP).map(|(d, _)| (d, w.clone()))).collect();
        over.sort_by_key(|(d, _)| std::cmp::Reverse(*d));
        // A tab can reconnect after the one above it, while the app
        // that had the keyboard is still starting. Give the visible tab
        // the keyboard before restoring the rest of the stack.
        if self.focused_window().as_ref() == Some(window) && self.groupable(window)
            && let Some(key) = self.group_key(window)
            && let Some((_, front)) = over.iter().find(|(_, w)| {
                self.groupable(w) && self.group_key(w).as_ref() == Some(&key) && self.window_output(w) == self.window_output(window) && self.can_return_keyboard_to(w)
            })
        {
            self.focus_window(front);
        }
        for (_, w) in &over {
            self.space.raise_element_above(w, window, false);
        }
        self.keep_children_above();
    }

    /// A window tagged `under-pointer` (a tab torn off a strip): its tab
    /// under the pointer, as a browser's torn-off tab opens, its top on
    /// the display's usable area, and on its own (not in its app's window
    /// group, as a window dragged out of it).
    pub fn place_under_pointer(&mut self, surface: &WlSurface) {
        if !opens_under_pointer(surface) {
            return;
        }
        let Some(window) = self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned() else { return };
        let (Some(loc), Some(g)) = (self.space.element_location(&window), self.space.element_geometry(&window)) else { return };
        let at = self.pointer.current_location().to_i32_round();
        // Grabbed by its tab, a little in from its left, as it was dragged.
        let grip = Point::from((g.loc.x - loc.x + 40, g.loc.y - loc.y + 10));
        let mut want = at - grip;
        // Its tab under the pointer though the rest hangs off the screen
        // (it moves with the pointer from here, `Cx::begin_move`), but
        // not above the screen's top, where its tab couldn't be reached.
        if let Some(out) = self.space.output_under(at.to_f64()).next().cloned().and_then(|o| self.usable_area(&o)) {
            want.y = want.y.max(out.loc.y - (g.loc - loc).y);
        }
        // Where it was let go, on its own: not into its app's group.
        *window.meta().grouping.borrow_mut() = crate::shell::groups::Grouping::Alone;
        self.space.relocate_element(&window, want);
    }

    /// `new_toplevel` already put the window in the stack and chose the
    /// active tab. A first buffer only tells us where the dialog fits.
    /// Raising it again can cover another program's prompt while that
    /// prompt still receives the keys.
    fn position_dialog(&mut self, window: &WindowElement, to: Point<i32, smithay::utils::Logical>) {
        self.space.relocate_element(window, to);
        if !crate::shell::groups::is_alert(window) {
            return;
        }
        // Focus and auto-tiling can already have lifted an undrawn alert
        // over a tile. Keep it behind until it or its parent comes forward.
        if let Some(front) = self.focused_window().or_else(|| self.focused_bundle()).filter(|w| w != window) {
            window.meta().kept_back.set(true);
            if self.space.elements().position(|w| w == window) > self.space.elements().position(|w| *w == front) {
                self.stack_under(window, &front);
            }
        }
    }

    /// Place an independent dialog or alert over the document that had the keyboard
    /// when it opened, if both belong to the same app on the same
    /// connection. This chooses a position only. An alert of the app
    /// still outlives the document. A service or a desktop alert opens
    /// in the middle of the display under the pointer.
    pub(crate) fn place_independent_dialog(&mut self, window: &WindowElement, document: Option<&WindowElement>) {
        use smithay::reexports::wayland_server::Resource as _;
        if window.0.toplevel().is_some_and(|t| t.parent().is_some()) || !crate::shell::groups::placed_as_dialog(window) {
            return;
        }
        if let Some(doc) = document
            && !self.quiet(window)
            && window.meta().born_in.get().is_none()
            && window.meta().launch_place.borrow().is_none()
            && crate::shell::live(doc)
            && self.space.element_location(doc).is_some()
            && !doc.tab_only()
            && !crate::shell::groups::is_alert(doc)
            && self.parent_window(doc).is_none()
            && let Some(owner) = window.wl_surface().and_then(|s| s.client())
            && doc.wl_surface().and_then(|s| s.client()).is_some_and(|client| client.id() == owner.id())
            && window.app_id() == doc.app_id()
        {
            let g = smithay::desktop::space::SpaceElement::geometry(window);
            if let Some(at) = self.child_frame(doc, g.size) {
                self.position_dialog(window, at.frame.loc - g.loc);
                return;
            }
        }
        self.place_in_display_middle(window);
    }

    /// `window` in the middle of the display the pointer is on, kept off
    /// what Deskbar keeps for itself. A quiet window opens directly
    /// under the window with the keyboard.
    fn place_in_display_middle(&mut self, window: &WindowElement) {
        let (Some(loc), Some(g)) = (self.space.element_location(window), self.space.element_geometry(window)) else { return };
        let at = self.pointer.current_location();
        let Some(output) = self.space.output_under(at).next().cloned().or_else(|| self.space.outputs().next().cloned()) else { return };
        let (Some(screen), Some(usable)) = (self.space.output_geometry(&output), self.usable_area(&output)) else { return };
        // In the middle of the screen, kept off what Deskbar keeps for
        // itself.
        let x = (screen.loc.x + (screen.size.w - g.size.w) / 2).min(usable.loc.x + usable.size.w - g.size.w).max(usable.loc.x);
        let y = (screen.loc.y + (screen.size.h - g.size.h) / 2).min(usable.loc.y + usable.size.h - g.size.h).max(usable.loc.y);
        *window.meta().grouping.borrow_mut() = crate::shell::groups::Grouping::Alone;
        let to = loc + Point::from((x - g.loc.x, y - g.loc.y));
        if !self.quiet(window) {
            self.position_dialog(window, to);
            return;
        }
        self.space.relocate_element(window, to);
        // (Kept back before it is stacked: `stack_under` keeps its app's
        // alerts over its windows, which would lift it over the front.)
        window.meta().kept_back.set(crate::shell::groups::is_parentless_alert(window));
        if let Some(front) = self.focused_window().or_else(|| self.focused_bundle()).filter(|f| f != window) {
            self.stack_under(window, &front);
        }
    }

    /// A new window, drawn now, that a window coming back took the
    /// keyboard from before it drew (`restore_placement`,
    /// `focus_when_drawn`): it takes it back, if the window that took it
    /// still has it and this one is shown. A window the person went to
    /// meanwhile keeps it, as it does from one put away with a window on
    /// another workspace that it moved to (`go_with`).
    pub(crate) fn give_when_drawn(&mut self, window: &WindowElement) {
        use crate::desktop::FocusWhenDrawn;
        let Some(from) = window.meta().focus_when_drawn.take() else { return };
        let available = match from {
            FocusWhenDrawn::From(id) => self.focused_window().is_some_and(|w| w.id() == id),
            FocusWhenDrawn::Vacant => !self.lock.locked() && !crate::rescue::active() && self.seat.get_keyboard().is_some_and(|k| k.current_focus().is_none()),
        };
        if available && self.space.element_location(window).is_some() && !self.quiet(window) && !self.held(window) {
            self.focus_window(window);
        }
    }

    /// A new alert (not one put back), drawn now in front of the alerts
    /// over its window (or over an alert over it): in the minute after a
    /// restart, the keyboard it took as it opened may have gone to that
    /// window or to an alert over it, as another window came back
    /// (`restore_placement`). It takes the keyboard again, or Return would
    /// answer the alert behind it.
    pub(crate) fn new_alert_shown(&mut self, alert: &WindowElement) {
        if !crate::shell::groups::is_alert(alert) || self.quiet(alert) {
            return;
        }
        // The window at the foot of those it is over (an alert over an
        // alert over a document: the document), no further than there are
        // windows.
        let Some(mut root) = self.parent_window(alert) else { return };
        let most = self.space.elements().count() + self.parked.0.borrow().len() + self.waiting_for_parent.len();
        for _ in 0..most {
            match self.parent_window(&root) {
                Some(parent) if parent != *alert => root = parent,
                _ => break,
            }
        }
        let coming_back = |w: &WindowElement| w.meta().restored_focus.get().is_some_and(|t| t.elapsed() < KEEP);
        let family_back = self.space.elements().any(|w| coming_back(w) && self.is_or_over(w.clone(), &root));
        if family_back
            && let Some(focused) = self.focused_window()
            && focused != *alert
            && self.is_or_over(focused.clone(), &root)
            // Restoring focus can lift an older sibling over the new
            // alert while it waits for its first buffer.
            && self.alert_over(&root).is_some_and(|front| front == *alert || (front == focused && focused.id() < alert.id()))
        {
            self.focus_window(alert);
        }
    }

    /// The front-most alert shown over `base` (or over an alert over it),
    /// which takes the keyboard given to `base` as windows come back:
    /// given to the window behind it, Return typed into StyledEdit's
    /// document instead of answering its alert. Read from what is shown,
    /// whatever order the windows came back in: not one held for an act,
    /// nor one not drawn yet (begun, it is in the space before its first
    /// content) or unmapped since. A dialog that isn't an alert (a Find
    /// panel) leaves the keyboard to its window.
    pub(crate) fn alert_over(&self, base: &WindowElement) -> Option<WindowElement> {
        let shown = |w: &WindowElement| w.meta().placed.get() && !w.meta().no_buffer.get() && !self.held(w);
        self.space.elements().rev().find(|w| *w != base && crate::shell::groups::is_alert(w) && shown(w) && self.is_or_over((*w).clone(), base)).cloned()
    }

    /// A dialog that should keep the keyboard as `window` returns, and
    /// whether it has drawn. Rex can ask about an interrupted move before
    /// it draws its main window. Return and Escape must reach the alert.
    /// A returning Find panel, on the other hand, gives the keyboard back
    /// to its window or to an alert over it.
    fn focused_dialog(&self, window: &WindowElement, reloading: bool) -> Option<(WindowElement, bool)> {
        use smithay::reexports::wayland_server::Resource;
        // (Drawn: one only begun, before its first commit or after it,
        // shows nothing. One drawn before its window was placed waits for
        // it, unplaced: `hold_for_parent`.)
        let drawn = |f: &WindowElement| (f.meta().placed.get() || self.waiting_for_parent.contains(f)) && !f.meta().no_buffer.get() && !self.held(f);
        let focused = self.focused_window().filter(|f| f != window)?;
        let new_or_alert = crate::shell::groups::is_alert(&focused) || !focused.meta().used_saved_place.get();
        let names_it = new_or_alert && focused.0.toplevel().and_then(|t| t.parent()).is_some_and(|p| window.wl_surface().as_deref() == Some(&p));
        let client = |w: &WindowElement| w.wl_surface().and_then(|s| s.client()).map(|c| c.id());
        let its_apps_alert = crate::shell::groups::is_parentless_alert(&focused) && client(&focused).is_some() && client(&focused) == client(window);
        // The portal can open a file chooser without a parent between
        // a returning window's first configure and its first buffer.
        // IDs follow creation order on this server, unlike draw order.
        let new_panel = reloading
            && focused.id() > window.id()
            && !focused.meta().used_saved_place.get()
            && focused.meta().returning.borrow().is_none()
            && !self.quiet(&focused)
            && focused.0.toplevel().is_some_and(|t| t.parent().is_none() && crate::shell::groups::is_dialog(t));
        let drawn = drawn(&focused);
        (names_it || its_apps_alert || new_panel).then_some((focused, drawn))
    }

    /// `parent` has just been placed (put back where it was, or where a
    /// new window goes), or app_server has moved it (into a group of
    /// tabs, to another workspace): each of its windows held for it
    /// (`hold_for_parent`) is placed over it now, and each centred over
    /// it before it showed (`place_over_parent`) and not moved since goes
    /// over it as it is now, and theirs over them. One opened as its app
    /// started had been centred over where the window was before it
    /// showed (its cascade slot, a window with no size yet), and sat at
    /// the screen's corner while the window came back elsewhere (Opus
    /// 5.5's look at the Move window, 2026-11-25); an alert over a new
    /// folder stayed at the folder's cascade slot as the folder went
    /// into Tracker's group of tabs (design review, 2026-12-19).
    ///
    /// One walk down from `parent`, each window visited once: its held
    /// windows placed, then each of its own over it or with it, then
    /// theirs. As one placement pass (`in_placing_pass`): an act a
    /// window released completes is raised once the walk is done.
    pub fn recentre_children(&mut self, parent: &WlSurface) {
        self.in_placing_pass(|state| state.recentre_children_now(parent));
    }

    fn recentre_children_now(&mut self, top: &WlSurface) {
        // (Each window and each one's own: looked up once for the walk.)
        let mut kin = Kin::of(&self.all_windows());
        // (Its frame where it was put: `place_over_parent_as` keeps it.)
        let unmoved = |state: &Self, w: &WindowElement| match w.meta().centred.get() {
            Some(Centred { on: Centre::Parent, frame, .. }) => match state.space.element_geometry(w) {
                Some(g) => g.loc == frame.loc,
                None => state.parked.0.borrow().contains(w) && w.meta().saved_location.get() + smithay::desktop::space::SpaceElement::geometry(w).loc == frame.loc,
            },
            _ => false,
        };
        let mut stack = vec![top.clone()];
        while let Some(parent) = stack.pop() {
            // (One going, its toplevel destroyed, is gone: what it held
            // is placed without it.)
            let parent_window = kin.window(&parent).filter(|w| w.alive()).cloned();
            for child in self.release_held_for(&parent, parent_window.as_ref()) {
                if let Some(s) = child.wl_surface().map(std::borrow::Cow::into_owned) {
                    kin.know(&child);
                    stack.push(s);
                }
            }
            // (A parent gone has only its held windows to see to.)
            let Some(parent_window) = parent_window else { continue };
            for child in kin.take_children(&parent) {
                let Some(surface) = child.wl_surface().map(std::borrow::Cow::into_owned) else { continue };
                if !child.alive() || !child.meta().placed.get() {
                    continue;
                }
                if unmoved(self, &child) {
                    // (Moved, not raised or made active: placed again as its
                    // parent came, it was raised over the window the person
                    // had gone to meanwhile, and looked active over the one
                    // typed into: Astra's review, 2026-11-28.)
                    self.place_over_parent_as(&surface, false);
                }
                // Moved by the person, it keeps its place, but not a
                // workspace its parent has left.
                self.go_with(&child, &parent_window);
                stack.push(surface);
            }
        }
    }

    /// Open a window that names a parent (an alert, a dialog) over it, as
    /// Haiku's BAlert does: centred across, a quarter of the way down.
    /// (Over a short window its tab is on the window's head, About's
    /// wordmark; its tab put a quarter of the way down instead, its top
    /// cut a line of the window's text through, half of it showing beside
    /// the tab: both of Opus's looks, 2026-11-24. BeOS's alerts have no
    /// tab, B_MODAL_WINDOW_LOOK: in the TODO.)
    pub fn place_over_parent(&mut self, surface: &WlSurface) {
        self.place_over_parent_as(surface, true);
        // With it on its workspace, as it first shows.
        let window = self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned();
        if let Some((window, parent)) = window.and_then(|w| self.parent_window(&w).map(|p| (w, p))) {
            self.go_with(&window, &parent);
        }
    }

    /// The window `window` names as its parent, if it is there: shown,
    /// put away, or waiting for its display or for its own parent.
    pub(crate) fn parent_window(&self, window: &WindowElement) -> Option<WindowElement> {
        let parent = window.0.toplevel().and_then(|t| t.parent()).filter(|p| p.alive())?;
        // (A window whose toplevel has gone is no parent, though its
        // surface lives on a moment: `toplevel_destroyed`.)
        let is = |w: &&WindowElement| w.alive() && w.wl_surface().as_deref() == Some(&parent);
        let found = self.space.elements().find(is).cloned().or_else(|| self.parked.0.borrow().iter().find(is).cloned());
        found.or_else(|| self.waiting_for_display.iter().find(is).cloned()).or_else(|| self.waiting_for_parent.iter().find(is).cloned())
    }

    /// Whether the keyboard is with `parent` or with a window over it, its
    /// own or theirs.
    pub(crate) fn keyboard_over(&self, parent: &WindowElement) -> bool {
        self.focused_window().is_some_and(|at| self.is_or_over(at, parent))
    }

    /// Whether the window the placing pass gives the keyboard as it ends
    /// (`RaiseGroups::held_keyboard`, while it still may) is `parent` or
    /// over it, as `keyboard_over` asks of the window with the keyboard.
    pub(crate) fn keyboard_coming_over(&self, parent: &WindowElement) -> bool {
        self.keyboard_coming().is_some_and(|at| self.is_or_over(at.clone(), parent))
    }

    /// Whether `at` is `parent` or a window over it, its own or theirs:
    /// up from `at` through the parents.
    fn is_or_over(&self, mut at: WindowElement, parent: &WindowElement) -> bool {
        // (No further than there are windows.)
        let most = self.space.elements().count() + self.parked.0.borrow().len() + self.waiting_for_parent.len();
        for _ in 0..=most {
            if at == *parent {
                return true;
            }
            match self.parent_window(&at) {
                Some(p) => at = p,
                None => return false,
            }
        }
        false
    }

    /// Whether a window names `parent` as its parent: shown, put away or
    /// waiting for it.
    pub(crate) fn has_children(&self, parent: &WlSurface) -> bool {
        let names = |w: &WindowElement| w.0.toplevel().and_then(|t| t.parent()).as_ref() == Some(parent);
        self.space.elements().any(names) || self.parked.0.borrow().iter().any(names) || self.waiting_for_parent.iter().any(names)
    }

    /// The same position and display limits apply whether a dialog's
    /// owner was named or an app alert opened over its current document.
    fn child_frame(&self, parent: &WindowElement, size: smithay::utils::Size<i32, smithay::utils::Logical>) -> Option<Centred> {
        let pg = self.parent_frame(parent)?;
        let over = over_parent(pg, size);
        let Point { mut x, mut y, .. } = over;
        // Leave room for the screen margin so keep_on_screen won't
        // move a newly centred child away from its anchor.
        let centre = (pg.loc + Point::from((pg.size.w / 2, pg.size.h / 2))).to_f64();
        if let Some(out) = self.space.output_under(centre).next().cloned().and_then(|o| self.usable_area(&o)) {
            use crate::shell::ON_SCREEN_MARGIN as MARGIN;
            x = x.min(out.loc.x + out.size.w - size.w - MARGIN).max(out.loc.x);
            y = y.min(out.loc.y + out.size.h - size.h - MARGIN).max(out.loc.y);
        }
        let frame = smithay::utils::Rectangle::new((x, y).into(), size);
        Some(Centred { over: Some(pg), ..Centred::placed(Centre::Parent, frame, over.x) })
    }

    /// A tile, a zoom or a new display scale can move the parent without
    /// changing this dialog’s size. Leave a dialog moved by hand alone.
    pub(crate) fn follow_parent_frame(&mut self, child: &WindowElement, parent: &WindowElement) {
        let Some(Centred { over: Some(was), frame, .. }) = child.meta().centred.get() else { return };
        if child.meta().move_in_hand.get() || self.parent_frame(parent) == Some(was) {
            return;
        }
        if self.space.element_geometry(child).is_some_and(|g| g.loc != frame.loc) {
            child.meta().centred.set(None);
            return;
        }
        if let Some(surface) = child.wl_surface() {
            self.place_over_parent_as(&surface, false);
        }
    }

    /// Where `parent` is, or, put away, where it comes back: the frame its
    /// windows are placed over.
    fn parent_frame(&self, parent: &WindowElement) -> Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>> {
        if let Some(mut g) = self.space.element_geometry(parent) {
            // (The size it is going to: one put into a group of tabs is
            // asked its group's and hasn't drawn it yet.)
            if let Some(size) = crate::shell::groups::size_on_the_way(parent) {
                g.size = size;
            }
            return Some(g);
        }
        if !self.parked.0.borrow().contains(parent) {
            return None;
        }
        let g = smithay::desktop::space::SpaceElement::geometry(parent);
        Some(smithay::utils::Rectangle::new(parent.meta().saved_location.get() + g.loc, g.size))
    }

    /// Holds `window`, drawn for the first time, when it names a parent
    /// not placed yet (an alert of a chain drawn before the alert under
    /// it, a dialog of a window yet to draw). It stays out of sight and
    /// unplaced, so no frame shows it anywhere but over its parent, until
    /// the parent is placed (`place_held_children`) or goes
    /// (`release_held`). Returns whether it held the window. Only windows
    /// of Olo's own programs wait, since their parents always draw.
    /// Another program's parent may never draw (a window kept out of
    /// sight), so its child is placed at once, as before.
    pub(crate) fn hold_for_parent(&mut self, window: &WindowElement) -> bool {
        use smithay::reexports::wayland_server::Resource;
        let ours = window.wl_surface().and_then(|s| s.client()).and_then(|c| c.get_data::<crate::state::ClientState>().map(|c| c.ours.load(std::sync::atomic::Ordering::Relaxed)));
        if ours != Some(true) || !self.parent_window(window).is_some_and(|p| !p.meta().placed.get()) {
            return false;
        }
        window.meta().placed.set(false);
        // (The first time: held again for another parent, it is still
        // waiting since then.)
        if window.meta().held_at.get().is_none() {
            window.meta().held_at.set(Some(self.keyboard_moves));
        }
        if let Some(at) = self.space.element_location(window) {
            window.meta().saved_location.set(at);
        }
        self.space.unmap_elem(window);
        self.parked.0.borrow_mut().retain(|w| w != window);
        if !self.waiting_for_parent.contains(window) {
            self.waiting_for_parent.push(window.clone());
            self.acts_changed();
        }
        info!(window = window.id(), app_id = window.app_id(), "drawn before its parent was placed: waiting for it");
        true
    }

    /// Places each window held for `parent` (`hold_for_parent`) as its
    /// first content would have been placed, one at a time: each is taken
    /// off the list only as it is placed, so the others are still found
    /// meanwhile (`member`). `parent_window` is `parent`'s, shown or put
    /// away, if it is either. Returns those placed (not held again).
    fn release_held_for(&mut self, parent: &WlSurface, parent_window: Option<&WindowElement>) -> Vec<WindowElement> {
        if self.waiting_for_parent.is_empty() {
            return Vec::new();
        }
        // (The parent isn't placed yet, so they keep waiting.)
        let waiting = |w: &WindowElement| w.alive() && w.wl_surface().as_deref() == Some(parent);
        if parent_window.is_some_and(|w| !w.meta().placed.get()) || self.waiting_for_parent.iter().any(waiting) {
            return Vec::new();
        }
        let names = |w: &WindowElement| w.alive() && w.0.toplevel().and_then(|t| t.parent()).as_ref() == Some(parent);
        let held: Vec<WindowElement> = self.waiting_for_parent.iter().filter(|w| names(w)).cloned().collect();
        let mut placed = Vec::new();
        for child in held {
            // (Placed meanwhile by another way in.)
            if !self.waiting_for_parent.contains(&child) {
                continue;
            }
            self.waiting_for_parent.retain(|w| *w != child);
            self.acts_changed();
            self.place_held(&child);
            if child.meta().placed.get() {
                placed.push(child);
            }
        }
        self.waiting_for_parent.retain(|w| w.alive());
        placed
    }

    /// `parent` went (or another was named in its place) before the
    /// windows held for it were placed: each placed now, over the parent
    /// it names if that one is placed, else as a window naming none would
    /// be, in the middle of the display, and theirs over them.
    pub(crate) fn release_held(&mut self, parent: &WlSurface) {
        self.recentre_children(parent);
    }

    /// `child`, held for its parent, placed: over its parent if that is
    /// placed now, held again if it names another not placed yet, in the
    /// middle of the display if its parent has gone. It ends where it
    /// would be had it shown as it first drew (design review,
    /// 2026-12-19, finding 7): in front with the keyboard if the keyboard
    /// hasn't gone to another window since it was held, or is with it,
    /// its parent or a window over its parent (the keyboard given as the
    /// pass ends, `RaiseGroups::held_keyboard`); else without it, directly
    /// over its parent and over any held for it placed so before it (or
    /// in the middle of the display, under the window with the keyboard)
    /// and kept back, as a quiet window is. A window
    /// of an act goes as its act says (`quiet`). Minimized before it was
    /// placed, it is placed quietly and put away minimized again. The
    /// windows held for it are the caller's to place
    /// (`recentre_children`).
    pub(crate) fn place_held(&mut self, child: &WindowElement) {
        let Some(surface) = child.wl_surface().map(std::borrow::Cow::into_owned) else { return };
        let minimized = child.meta().minimized.get();
        // (Where it was put as it opened, for now; above the rest, as a
        // new window is, until its placing settles where.)
        self.space.map_element(child.clone(), child.meta().saved_location.get(), false);
        if self.hold_for_parent(child) {
            return;
        }
        let held_at = child.meta().held_at.take();
        child.meta().placed.set(true);
        let names = child.0.toplevel().and_then(|t| t.parent()).is_some();
        let parent = self.parent_window(child);
        // (The keyboard on its way to a window placed in this pass counts
        // as there: a dialog over a held dialog that comes up with it
        // comes up with it too; code review, 2026-12-19, FIX 4's finding
        // 4.)
        let keyboard_here = held_at.is_none_or(|at| at == self.keyboard_moves) || self.keyboard_on(child) || parent.as_ref().is_some_and(|p| self.keyboard_over(p) || self.keyboard_coming_over(p));
        let quietly = minimized || !keyboard_here;
        let before = if quietly { self.raise_groups.placing.replace(surface.clone()) } else { self.raise_groups.placing.clone() };
        // (Its parent gone, or let go of with no other named: code
        // review, 2026-12-19, FIX 4's finding 7.)
        if parent.is_none() {
            info!(window = child.id(), app_id = child.app_id(), quietly, names, "its parent went or let it go before it was placed: in the middle of the display");
            self.place_in_display_middle(child);
        } else {
            if quietly {
                info!(window = child.id(), app_id = child.app_id(), minimized, "the keyboard went elsewhere while it waited for its parent: placed without it");
            }
            self.place_first_content_now(&surface, child);
        }
        self.raise_groups.placing = before;
        if quietly {
            // (Made with the keyboard and held out of sight, it kept its
            // active look as the keyboard went elsewhere.)
            smithay::desktop::space::SpaceElement::set_activate(child, false);
            if !minimized && let Some(parent) = parent.as_ref() {
                self.over_quiet_siblings(child, parent);
            }
        }
        if self.focused_window().as_ref() == Some(child) {
            self.finish_launch(child);
        }
        // The keyboard, once the pass ends (`RaiseGroups::held_keyboard`):
        // to the last placed of those that come up with it.
        if !quietly && !self.held(child) && !self.quiet(child) && self.space.element_location(child).is_some() {
            self.raise_groups.held_keyboard = Some((child.clone(), self.keyboard_moves));
        }
        self.check_window_names();
        if self.groupable(child) && self.has_children(&surface) {
            self.sync_groups();
        }
        if minimized && self.space.element_location(child).is_some() {
            let parent = self.parent_window(child);
            self.put_back_minimized(child, parent.as_ref());
        }
        self.raise_placed();
        self.raise_due();
    }

    /// `child`, held for `parent` and placed quietly directly over it, put
    /// over the others held for it and placed so before it: they stack in
    /// the order they drew, the later over the earlier, under the window
    /// with the keyboard, as they would have had each shown as it drew
    /// (design review, 2026-12-19).
    fn over_quiet_siblings(&mut self, child: &WindowElement, parent: &WindowElement) {
        let Some(named) = parent.wl_surface().map(std::borrow::Cow::into_owned) else { return };
        if self.space.element_location(child).is_none() {
            return;
        }
        let sibling = |w: &WindowElement| w.meta().kept_back.get() && w.0.toplevel().and_then(|t| t.parent()).as_ref() == Some(&named);
        let mut anchor = None;
        for w in self.space.elements().skip_while(|w| *w != parent).skip(1).filter(|w| *w != child) {
            if !sibling(w) {
                break;
            }
            anchor = Some(w.clone());
        }
        if let Some(anchor) = anchor {
            self.space.raise_element_above(child, &anchor, false);
        }
    }

    /// [`Self::place_over_parent`]. On first showing (`raise`), keep the
    /// opening order unless it is quiet (`RaiseGroups::quiet`: then directly
    /// over its parent, without the keyboard, wherever that is among the
    /// others, and kept back, `WindowMeta::kept_back`); else (placed
    /// again) only moved, where it is among the others and as active as
    /// it was. Over a parent put away (on another workspace, minimized),
    /// over where it comes back. A window of a superseded act opening
    /// over the window with the keyboard takes it (design review,
    /// 2026-12-19: else Return would go to the folder under an alert
    /// in front of it). Which workspace it goes to, and its own windows,
    /// are the caller's (`go_with`, `recentre_children`).
    fn place_over_parent_as(&mut self, surface: &WlSurface, raise: bool) {
        let is = |w: &&WindowElement| w.wl_surface().as_deref() == Some(surface);
        let shown = self.space.elements().find(is).cloned();
        let Some(window) = shown.clone().or_else(|| self.parked.0.borrow().iter().find(is).cloned()) else {
            return;
        };
        let Some(parent) = self.parent_window(&window) else { return };
        let g = smithay::desktop::space::SpaceElement::geometry(&window);
        let Some(at) = self.child_frame(&parent, g.size) else {
            // A client can show its dialog while the parent waits for
            // a display. Remember where it first appeared so the parent
            // can bring it along unless someone moved it meanwhile.
            if raise
                && !parent.meta().placed.get()
                && let Some(frame) = self.parent_frame(&window)
            {
                window.meta().centred.set(Some(Centred::placed(Centre::Parent, frame, frame.loc.x)));
            }
            return;
        };
        let to = at.frame.loc - g.loc;
        window.meta().centred.set(Some(at));
        let parent_shows = self.space.element_location(&parent).is_some();
        let quiet = self.quiet(&window);
        let takes_it = quiet && self.raise_groups.is_superseded(surface) && !window.meta().minimized.get() && self.focused_window().as_ref() == Some(&parent);
        match shown {
            None => window.meta().saved_location.set(to),
            Some(_) if !parent_shows => self.space.relocate_element(&window, to),
            Some(_) if raise && (!quiet || takes_it) => {
                self.position_dialog(&window, to);
                if takes_it {
                    info!(window = window.id(), "a superseded act's window over the window with the keyboard: it takes it");
                    self.focus_window(&window);
                }
            }
            Some(_) if raise => {
                // (`map_element_above` keeps a mapped window where it was.)
                self.space.relocate_element(&window, to);
                self.space.raise_element_above(&window, &parent, false);
                // Not lifted over the window with the keyboard by Focus or
                // auto-tiling either, till it or its parent is given it.
                window.meta().kept_back.set(true);
            }
            Some(_) => self.space.relocate_element(&window, to),
        }
    }

    /// `window` on the workspace and display its parent `parent` is on,
    /// as its parent went there or came back (or placed while it was
    /// away): put away with it, or back with it, never raised or given
    /// the keyboard by this (`move_to_workspace` would give it the
    /// keyboard). Moved only across workspaces: a parent minimized where
    /// it is leaves its window showing, as it does. A window minimized
    /// itself stays minimized, on its parent's workspace. Only `window`:
    /// its own windows are the caller's (`recentre_children`, one walk
    /// down the whole chain).
    pub(crate) fn go_with(&mut self, window: &WindowElement, parent: &WindowElement) {
        let Some(display) = self.display_of(parent) else { return };
        let ws = self.workspace_of(parent);
        let here = self.space.element_location(window).is_some();
        let there = ws != self.showing(&display);
        if here && there {
            let had_focus = self.focused_window().as_ref() == Some(window);
            // (Put away first: `park` keeps the workspace its display
            // shows, which it is leaving.)
            self.park(window);
            window.meta().workspace.set(Some(ws));
            *window.meta().parked_on.borrow_mut() = Some(display.name());
            // With the keyboard and in no act whose raise will take the
            // display to it: the keyboard to the front window here.
            if had_focus && !self.in_act(window) {
                self.focus_topmost_on(&display);
            }
        } else if !here && self.parked.0.borrow().contains(window) {
            // Where its parent is is where it comes back, minimized or
            // not: never left naming a display its parent has left
            // (`display_of` reads `parked_on`).
            let output = display.name();
            if window.meta().workspace.get() != Some(ws) || window.meta().parked_on.borrow().as_ref() != Some(&output) {
                // Show Desktop on the destination never hid this child.
                window.meta().hidden_for_desktop.set(None);
            }
            window.meta().workspace.set(Some(ws));
            *window.meta().parked_on.borrow_mut() = Some(output);
            if !there && !window.meta().minimized.get() {
                // (Back with its parent; over it, without the keyboard.)
                self.unpark(window);
                if self.space.element_location(parent).is_some() {
                    self.space.raise_element_above(window, parent, false);
                }
            }
        }
    }

    /// A window centred over its parent that changed its own size since
    /// (a look sized to its picture once loaded, from 720 × 560): centred
    /// again, until it has been moved or is being resized by the person.
    /// A window opened in the middle of its display (`place_in_middle`)
    /// keeps its middle the same way. Once the person has pressed on it or
    /// typed in it (`WindowMeta::in_use`), it keeps its top instead
    /// (`keep_top`), so what they pressed stays under the pointer.
    pub fn keep_centred(&mut self, surface: &WlSurface, window: &WindowElement) {
        let Some(anchor) = window.meta().centred.get() else { return };
        let size = smithay::desktop::space::SpaceElement::geometry(window).size;
        let Some(g) = anchor.resized(size, || self.space.element_location(window)) else { return };
        let resizing = smithay::wayland::compositor::with_states(surface, |s| {
            s.data_map.get::<std::cell::RefCell<crate::shell::SurfaceData>>().is_some_and(|d| !matches!(d.borrow().resize_state, crate::shell::ResizeState::NotResizing))
        });
        if g.loc != anchor.frame.loc || resizing {
            window.meta().centred.set(None);
            return;
        }
        match (anchor.on, window.0.toplevel().is_some_and(|t| t.parent().is_some())) {
            (Centre::Parent, true) | (Centre::Display, false) if window.meta().in_use.get() => self.keep_top(window, anchor, size),
            (Centre::Parent, true) => {
                self.place_over_parent_as(surface, false);
                self.recentre_children(surface);
            }
            (Centre::Display, false) => self.keep_in_middle(window, anchor.frame, g.size),
            // Losing a parent does not turn a dialog into a window that
            // opened in the middle of the display.
            _ => window.meta().centred.set(None),
        }
    }

    /// A window in use that changed its own size: its top kept, and its
    /// middle across as it was placed, both held inside its display's
    /// usable area. It moves up only as far as keeps its foot on the area,
    /// and stays there when it shrinks again; across, it goes back to its
    /// middle once it is narrow enough to. Its right and bottom edges stay
    /// `ON_SCREEN_MARGIN` inside the area, where `keep_on_screen` leaves
    /// the window alone.
    fn keep_top(&mut self, window: &WindowElement, anchor: Centred, size: smithay::utils::Size<i32, smithay::utils::Logical>) {
        use crate::shell::ON_SCREEN_MARGIN as MARGIN;
        let mut to = Point::from(((anchor.middle2 - size.w).div_euclid(2), anchor.frame.loc.y));
        // (The display it was placed on: at its new size and its old
        // place, its middle can lie on the next one.)
        if let Some(area) = self.frame_output(window, Some(anchor.frame)).and_then(|o| self.usable_area(&o)) {
            to.x = to.x.min(area.loc.x + area.size.w - size.w - MARGIN).max(area.loc.x);
            to.y = to.y.min(area.loc.y + area.size.h - size.h - MARGIN).max(area.loc.y);
        }
        window.meta().centred.set(Some(Centred { frame: smithay::utils::Rectangle::new(to, size), ..anchor }));
        self.space.relocate_element(window, to);
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// [`Self::displays_changed`]'s windows waiting for their display:
    /// put back where they were if it is here (or anywhere, once the wait
    /// is over), each one's own windows over it, and those of a display
    /// unplugged back on it if it is here again.
    fn place_waiting_for_display(&mut self) {
        let over = self.display_wait_until.is_none_or(|t| std::time::Instant::now() >= t);
        let waiting = std::mem::take(&mut self.waiting_for_display);
        for window in waiting {
            if !smithay::utils::IsAlive::alive(&window) {
                continue;
            }
            let wanted = window.meta().returning.borrow().as_ref().and_then(|p| p.screen.as_ref().map(|(n, _)| n.clone()));
            let here = window.meta().returning.borrow().as_ref().is_none_or(|p| p.screen.is_none() || self.saved_display(p).is_some());
            if !here && !over {
                self.waiting_for_display.push(window);
                continue;
            }
            if !here {
                info!(window = window.id(), app_id = window.app_id(), display = ?wanted, "its display didn't come back: placing it on another");
            }
            let Some(surface) = window.wl_surface().map(|s| s.into_owned()) else { continue };
            // (Mapped where it was for now; restoring it puts it exactly.)
            let at = window.meta().returning.borrow().as_ref().map(|p| self.saved_location(p));
            if let Some(at) = at {
                self.space.map_element(window.clone(), at, false);
            }
            self.restore_placement(&surface);
            self.check_window_names();
            // (Its dialogs, over it where it is now, moved but not raised:
            // centred as its first content came, they found it unmapped
            // and stayed where they were put meanwhile: Astra's review,
            // 2026-11-29.)
            self.recentre_children(&surface);
        }
        if over {
            self.display_wait_until = None;
        }
        // Windows of a display unplugged, back on it if it's here again.
        self.windows_back_home();
        // A window of an act that waited for its display is placed now:
        // the act is raised if it was the last (raise_group.rs), as the
        // pass this is in ends.
        self.raise_placed();
        self.raise_due();
    }

    /// The displays changed (one found, one gone), or the wait for them
    /// ended: windows waiting for theirs that are here now (or all, once
    /// the wait is over) are put back.
    pub fn displays_changed(&mut self) {
        self.accents_dismiss();
        // The last display can leave while a share is still open.
        self.sight_changed = true;
        self.sync_lid_layout();
        // (A display plugged in or a lid opened while a remote device has
        // the session stays out of the layout, dark.)
        self.remote_hide_others();
        self.saver_outputs_changed();
        self.remove_withdrawn_trials();
        if self.space.outputs().next().is_none() {
            self.felt.no_display();
        }
        self.sync_lid_panel();
        self.sync_lid_inhibit();
        // A display sliding under a swipe that is gone, hidden by the lid
        // or not as it was: its slide ends.
        self.swipe_displays_changed();
        // A window in hand at an edge of a display that is out: what shows
        // is on the one left.
        self.snap_catch_up();
        self.follow_sensors();
        self.refresh_touch_outputs();
        self.discover_brightness();
        // A display that moved or changed scale still has its panels.
        // Forget their places only when the display leaves the space.
        self.layer_areas.retain(|output, _| self.space.output_geometry(output).is_some());
        // Layer surfaces that came before any display: on the main one.
        if !self.homeless_layers.is_empty()
            && let Some(main) = self.main_output()
        {
            let layers: Vec<_> = std::mem::take(&mut self.homeless_layers).into_iter().filter(smithay::utils::IsAlive::alive).collect();
            let mut map = smithay::desktop::layer_map_for_output(&main);
            for l in &layers {
                if let Err(e) = map.map_layer(l) {
                    warn!("can't put a layer surface on the main display: {e}");
                }
            }
            map.arrange();
            for l in &layers {
                l.layer_surface().send_configure();
            }
        }
        // One placement pass (`in_placing_pass`): an act a window waiting
        // for its display completes is raised once every window still
        // waiting is back on the list, not halfway through.
        self.in_placing_pass(|state| state.place_waiting_for_display());
        // Moving windows can also move focus. Give the lock surface on
        // the surviving desktop the keyboard after all the moves.
        if self.lock.locked() {
            let keyboard = self.seat.get_keyboard().unwrap();
            let target = self.lock_target();
            keyboard.set_focus(self, target.map(crate::focus::KeyboardFocusTarget::Surface), smithay::utils::SERIAL_COUNTER.next_serial());
            self.lock_outputs_changed();
        }
        // A display came or went: told at once (Deskbar puts a bar on it,
        // and the tiles there stop beside it), not only when something
        // else about the displays happens to change; and where windows go
        // on each (a display with no panel on it never has a layer commit
        // to tell it: Astra's and Neon's reviews, 2026-11-29).
        self.ipc.broadcast(olo_protocol::Event::OutputsChanged { outputs: self.output_infos() });
        self.tell_usable_areas();
        self.check_window_names();
        self.remote_displays_changed();
    }

    /// Once the windows that came back after a restart have settled: each
    /// compared with what was saved (display, workspace, place, minimized),
    /// and any that ended up elsewhere (put there by something after it was
    /// put back: a display's fitting, a group's placing) put back as saved
    /// again, and said in the log. Auto-tiled windows (and those behind
    /// them in their groups) are their tiles' (the tiling trees came back
    /// as they were, and have moved since), so only said; one moved on
    /// purpose since (by hand, a shortcut, an agent) is left as it is.
    pub fn check_restored(&mut self) {
        // The windows are back: from here on one that goes and returns
        // is put among the others as they are then, not by the depths
        // of a stacking that the person may have changed since.
        for w in self.all_windows() {
            w.meta().restored_depth.set(None);
        }
        let restored = std::mem::take(&mut self.restored);
        let (mut same, mut fixed) = (0, 0);
        for (window, p) in restored {
            // (Gone, or moved since on purpose: as it is now.)
            if !smithay::utils::IsAlive::alive(&window) || window.meta().moved_on_purpose.get() {
                continue;
            }
            let shown = self.space.element_location(&window);
            let workspace = self.workspace_of(&window);
            let minimized = window.meta().minimized.get();
            let on = self.screen_of(&window).map(|(n, _)| n);
            let wanted_display = p.screen.as_ref().map(|(n, _)| n.clone());
            // (Where it was to go: its place on its display as the
            // displays are now, as `restore_placement` put it, not the
            // place saved: Astra's review, 2026-11-29.)
            let target = self.rechecked_location(&window, &p);
            let place_ok = minimized || shown.is_none() || shown == Some(target);
            let ok = place_ok && workspace == p.workspace && minimized == p.minimized && (shown.is_none() || wanted_display.is_none() || on == wanted_display);
            if ok {
                same += 1;
                continue;
            }
            // A tile, or behind one in its group (moved, it would come
            // to the front of it, where its tile isn't).
            let tiled = self.auto_tiled(&window) || self.groups.mates(&window).iter().any(|m| self.auto_tiled(m));
            warn!(
                window = window.id(), app_id = window.app_id(),
                was = ?(target.x, target.y, p.workspace, p.minimized, &wanted_display),
                now = ?(shown.map(|l| (l.x, l.y)), workspace, minimized, &on),
                tiled,
                "came back from the restart other than it was"
            );
            if tiled {
                continue;
            }
            // Put back as saved.
            if p.workspace != workspace {
                self.move_to_workspace(&window, p.workspace);
            }
            if !p.minimized && !minimized && self.space.element_location(&window).is_some() {
                self.space.map_element(window.clone(), target, false);
                self.keep_children_above();
            }
            fixed += 1;
        }
        if same + fixed > 0 {
            info!(same, fixed, "windows back after the restart, checked against what was saved");
        }
    }
}

/// Its app asked for the window to open under the pointer, as a tab torn
/// off a strip does (its xdg toplevel tag holds `under-pointer`).
pub(crate) fn opens_under_pointer(surface: &WlSurface) -> bool {
    use smithay::wayland::{compositor, xdg_toplevel_tag::XdgToplevelTagSurfaceData};
    compositor::with_states(surface, |s| s.data_map.get::<XdgToplevelTagSurfaceData>().is_some_and(|d| d.tag().is_some_and(|t| t.split_whitespace().any(|t| t == "under-pointer"))))
}

/// How far a display saved at `then` has moved, being at `now`: what was
/// saved on it moves as much.
pub(crate) fn display_shift(then: Point<i32, smithay::utils::Logical>, now: Point<i32, smithay::utils::Logical>) -> Point<i32, smithay::utils::Logical> {
    now - then
}

/// Where a child window of `size` goes over its parent `parent` (both
/// as the space has them, their tabs over them): across the parent's
/// middle, its top a quarter down the parent less a third of its own
/// height, but never on the parent's tab: at least a tab and 8 points
/// under the parent's top, so the parent's tab stays whole behind it
/// (at the parent's top, a short parent's tab ran on from the alert's,
/// "Erase|ks ⧉": Opus's look, 2026-11-28).
pub(crate) fn over_parent(parent: smithay::utils::Rectangle<i32, smithay::utils::Logical>, size: smithay::utils::Size<i32, smithay::utils::Logical>) -> Point<i32, smithay::utils::Logical> {
    let x = parent.loc.x + (parent.size.w - size.w) / 2;
    let under_tab = parent.loc.y + olo_theme::deco::TAB_HEIGHT + 8;
    Point::from((x, (parent.loc.y + parent.size.h / 4 - size.h / 3).max(under_tab)))
}

/// Windows by their surfaces, and the windows naming each as their
/// parent, from one look at each: what a walk through windows and theirs
/// needs, with no scan of every window at each step.
// (An ObjectId hashes by its number, serial and client, none of which
// changes.)
#[allow(clippy::mutable_key_type)]
#[derive(Default)]
pub(crate) struct Kin {
    by_surface: std::collections::HashMap<smithay::reexports::wayland_server::backend::ObjectId, WindowElement>,
    children: std::collections::HashMap<smithay::reexports::wayland_server::backend::ObjectId, Vec<WindowElement>>,
}

impl Kin {
    /// `windows`, each listed once (`all_windows`): each known by its
    /// surface, and as a child of the parent it names.
    pub(crate) fn of(windows: &[WindowElement]) -> Self {
        use smithay::reexports::wayland_server::Resource;
        let mut kin = Self::default();
        for w in windows {
            kin.know(w);
            if let Some(p) = w.0.toplevel().and_then(|t| t.parent()) {
                kin.children.entry(p.id()).or_default().push(w.clone());
            }
        }
        kin
    }

    /// `w` known by its surface only: a window held for its parent, placed
    /// in a walk, whose own are found from it (`window`) but which isn't
    /// among its parent's children, so the walk doesn't place it again.
    pub(crate) fn know(&mut self, w: &WindowElement) {
        use smithay::reexports::wayland_server::Resource;
        if let Some(s) = w.wl_surface() {
            self.by_surface.insert(s.id(), w.clone());
        }
    }

    pub(crate) fn window(&self, surface: &WlSurface) -> Option<&WindowElement> {
        use smithay::reexports::wayland_server::Resource;
        self.by_surface.get(&surface.id())
    }

    /// The windows naming `parent` as their parent, taken: a walk sees
    /// each once.
    pub(crate) fn take_children(&mut self, parent: &WlSurface) -> Vec<WindowElement> {
        use smithay::reexports::wayland_server::Resource;
        self.children.remove(&parent.id()).unwrap_or_default()
    }

    /// The windows over `w`, its own and theirs, each once.
    pub(crate) fn descendants(&self, w: &WindowElement) -> Vec<WindowElement> {
        use smithay::reexports::wayland_server::Resource;
        let mut found: Vec<WindowElement> = Vec::new();
        #[allow(clippy::mutable_key_type)]
        let mut seen = std::collections::HashSet::new();
        let mut parents = vec![w.clone()];
        while let Some(p) = parents.pop() {
            let Some(surface) = p.wl_surface() else { continue };
            for c in self.children.get(&surface.id()).into_iter().flatten() {
                if c.wl_surface().is_some_and(|s| seen.insert(s.id())) {
                    found.push(c.clone());
                    parents.push(c.clone());
                }
            }
        }
        found
    }
}

#[cfg(all(test, feature = "udev"))]
mod reload_tests {
    use super::*;
    use crate::{
        input_handler::touch_input_tests::Window,
        test_panels::{Rig, isolated_with_env},
    };

    const FIRST: (i32, i32) = (38, 54);
    const SECOND: (i32, i32) = (172, 116);

    fn window(rig: &Rig, n: i32) -> WindowElement {
        rig.state.space.elements().find(|w| w.app_id() == format!("olo.test.touch-{n}")).unwrap().clone()
    }

    fn close_from_app(rig: &mut Rig) {
        let mut client = Window::framed(rig, 0);
        let first = window(rig, 0);
        rig.state.space.map_element(first.clone(), FIRST, false);
        // Cmd+W goes to the app. The server never asked it to close.
        assert!(!first.meta().closed_by_hand());
        client.accept_close(rig);
        assert_eq!(rig.state.layout.len(), 1);
        let p = &rig.state.layout[0];
        assert_eq!((p.x, p.y), FIRST);
    }

    fn reopen(rig: &mut Rig) -> (Window, WindowElement) {
        close_from_app(rig);
        // The fixture gives each window a separate connection. Give the
        // closed window the new one's client id to model a single client.
        let mut closed = rig.state.layout.pop().unwrap();
        let client = Window::framed(rig, 0);
        let w = window(rig, 0);
        closed.client = Some(w.meta().owner.borrow().as_ref().unwrap().1.clone());
        rig.state.layout.push(closed);
        assert!(rig.state.take_placement(&w).is_none());
        rig.state.space.map_element(w.clone(), SECOND, false);
        (client, w)
    }

    fn save_and_load(rig: &mut Rig, client: Option<Window>) {
        rig.state.save_layout();
        if let Some(mut client) = client {
            client.accept_close(rig);
        }
        rig.state.layout = load();
    }

    fn reload(rig: &mut Rig, client: Option<Window>) -> Placement {
        save_and_load(rig, client);
        let _back = Window::framed(rig, 0);
        // Window::framed moves the window to the test panel after mapping.
        // Check the placement the server used when the window came back.
        rig.state.restored.pop().unwrap().1
    }

    #[test]
    fn reload_keeps_the_reopened_windows_position() {
        isolated_with_env("layout::reload_tests::reload_keeps_the_reopened_windows_position", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (client, _) = reopen(&mut rig);
            let p = reload(&mut rig, Some(client));
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    #[test]
    fn two_reloads_before_reconnect_keep_the_reopened_windows_position() {
        isolated_with_env("layout::reload_tests::two_reloads_before_reconnect_keep_the_reopened_windows_position", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (client, _) = reopen(&mut rig);
            save_and_load(&mut rig, Some(client));
            let p = reload(&mut rig, None);
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    fn group_at_second(rig: &mut Rig, w: &WindowElement) -> Window {
        let client = Window::framed(rig, 2);
        let other = window(rig, 2);
        rig.state.space.map_element(other.clone(), SECOND, false);
        assert!(rig.state.put_in_group(w, &other, None));
        assert!(matches!(*w.meta().grouping.borrow(), crate::shell::groups::Grouping::With(_)));
        client
    }

    #[test]
    fn reload_keeps_the_reopened_windows_tab() {
        isolated_with_env("layout::reload_tests::reload_keeps_the_reopened_windows_tab", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (client, w) = reopen(&mut rig);
            let _other = group_at_second(&mut rig, &w);
            let group = w.meta().grouping.borrow().clone();
            let order = w.meta().tab_order.get();
            let p = reload(&mut rig, Some(client));
            assert_eq!((p.grouping, p.tab_order), (group, order));
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    #[test]
    fn two_reloads_before_reconnect_keep_the_reopened_windows_tab() {
        isolated_with_env("layout::reload_tests::two_reloads_before_reconnect_keep_the_reopened_windows_tab", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (mut client, w) = reopen(&mut rig);
            let mut other = group_at_second(&mut rig, &w);
            let group = w.meta().grouping.borrow().clone();
            let order = w.meta().tab_order.get();
            rig.state.save_layout();
            client.accept_close(&mut rig);
            other.accept_close(&mut rig);
            rig.state.layout = load();
            let p = reload(&mut rig, None);
            assert_eq!((p.grouping, p.tab_order), (group, order));
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    #[test]
    fn a_second_reload_keeps_a_window_waiting_for_its_display() {
        isolated_with_env("layout::reload_tests::a_second_reload_keeps_a_window_waiting_for_its_display", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let _client = Window::framed(&mut rig, 0);
            let w = window(&rig, 0);
            let mut place = rig.state.placement_of(&w, None).unwrap();
            place.client = None;
            place.screen = Some(("DP-9".into(), [0, 0, 640, 480]));
            place.screen_key = None;
            (place.x, place.y) = SECOND;
            rig.state.layout.push(place);
            // The window reconnects before DRM reports DP-9.
            w.meta().placed.set(false);
            let surface = w.wl_surface().unwrap();
            rig.state.display_wait_until = Some(std::time::Instant::now() + DISPLAY_WAIT);
            rig.state.claim_placement(&surface);
            rig.state.restore_placement(&surface);
            assert!(rig.state.waiting_for_display.contains(&w));

            rig.state.save_layout();
            let saved = load().pop().expect("the waiting window's place");
            assert!(!saved.closed);
            assert_eq!(saved.screen.unwrap().0, "DP-9");
            assert_eq!((saved.x, saved.y), SECOND);
        });
    }

    #[test]
    fn picture_in_picture_does_not_take_a_saved_tiles_slot() {
        use crate::shell::autotile::SavedNode;
        isolated_with_env("layout::reload_tests::picture_in_picture_does_not_take_a_saved_tiles_slot", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let _pip = Window::framed(&mut rig, 1);
            window(&rig, 1).meta().pip.set(true);
            let _client = Window::framed(&mut rig, 0);
            let tile = window(&rig, 0);
            let panel = rig.panels[0].clone();
            assert!(rig.state.set_auto_tiling(Some(true), Some(0), Some(panel.clone())));
            rig.state.auto_tick();
            assert!(rig.state.auto_tiled(&tile));
            rig.state.space.raise_element(&tile, false);
            rig.state.save_layout();
            let places = load();
            assert_eq!(places.len(), 1);
            assert_eq!(places[0].title, "Amber");
            let tree = load_trees().into_iter().find(|t| t.output == panel.name()).unwrap();
            fn has_slot(tree: &SavedNode, slot: u64) -> bool {
                match tree {
                    SavedNode::Slots(slots) => slots.as_slice() == [slot],
                    SavedNode::Split { a, b, .. } => has_slot(a, slot) || has_slot(b, slot),
                    _ => false,
                }
            }
            assert!(has_slot(&tree.tree, places[0].slot), "{:?}", tree.tree);
        });
    }

    fn check_tile_slot(rig: &mut Rig, app_id: String, title: String) {
        use crate::shell::autotile::{SavedNode, SavedTree};

        // A tile from an earlier reload knows only the app and title.
        let tree = SavedNode::Like { app_id, title, holds: true };
        rig.state.auto.restore(vec![SavedTree { workspace: 0, output: rig.panels[0].name(), tree, pinned: None, locked: Vec::new() }]);
        rig.state.save_layout();
        let slot = load().iter().find(|p| (p.x, p.y) == SECOND).unwrap().slot;
        assert_eq!(load_trees().pop().unwrap().tree, SavedNode::Slots(vec![slot]));
    }

    #[test]
    fn two_reloads_before_reconnect_keep_the_reopened_windows_tile() {
        isolated_with_env("layout::reload_tests::two_reloads_before_reconnect_keep_the_reopened_windows_tile", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (client, w) = reopen(&mut rig);
            let (app_id, title) = (w.app_id(), w.title());
            save_and_load(&mut rig, Some(client));
            check_tile_slot(&mut rig, app_id, title);
        });
    }

    #[test]
    fn a_tile_matched_by_title_uses_the_reopened_windows_slot() {
        isolated_with_env("layout::reload_tests::a_tile_matched_by_title_uses_the_reopened_windows_slot", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (_client, w) = reopen(&mut rig);
            check_tile_slot(&mut rig, w.app_id(), w.title());
        });
    }

    // Two processes had an unkeyed window called Amber. The first
    // exited at reload. Only the second window came back and moved.
    fn move_one_twin(rig: &mut Rig, pid: u32) -> (Window, WindowElement) {
        let place = |slot: u64, pid: u32, x: i32| serde_json::json!({"app_id":"olo.test.touch-0","title":"Amber","slot":slot,"pid":pid,"x":x,"y":FIRST.1,"workspace":0,"minimized":false,"focused":false,"at":now()});
        // Use process ids outside the Linux PID range for exited processes.
        let twins = [place(1, i32::MAX as u32, FIRST.0), place(2, pid, 96)];
        std::fs::write(path().unwrap(), serde_json::to_vec(&twins).unwrap()).unwrap();
        rig.state.layout = load();
        let client = Window::framed_by(rig, 0, pid);
        assert_eq!(rig.state.restored.pop().unwrap().1.slot, 2);
        assert_eq!(rig.state.layout.len(), 1);
        assert_eq!(rig.state.layout[0].slot, 1);
        let w = window(rig, 0);
        rig.state.space.map_element(w.clone(), SECOND, false);
        (client, w)
    }

    #[test]
    fn a_reconnect_prefers_the_last_close_to_an_unclaimed_twin() {
        isolated_with_env("layout::reload_tests::a_reconnect_prefers_the_last_close_to_an_unclaimed_twin", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (mut client, _) = move_one_twin(&mut rig, std::process::id());
            client.accept_close(&mut rig);
            let _back = Window::framed(&mut rig, 0);
            let p = rig.state.restored.pop().unwrap().1;
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    #[test]
    fn a_relaunch_prefers_the_last_close_to_an_unclaimed_twin() {
        isolated_with_env("layout::reload_tests::a_relaunch_prefers_the_last_close_to_an_unclaimed_twin", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (mut client, _) = move_one_twin(&mut rig, i32::MAX as u32 - 1);
            client.accept_close(&mut rig);
            // Both processes have exited and the reconnect period is over.
            for p in &mut rig.state.layout {
                p.at = now() - KEEP.as_secs() - 1;
            }
            let _back = Window::framed(&mut rig, 0);
            let p = rig.state.restored.pop().unwrap().1;
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    #[test]
    fn a_second_reload_prefers_the_open_window_to_an_unclaimed_twin() {
        isolated_with_env("layout::reload_tests::a_second_reload_prefers_the_open_window_to_an_unclaimed_twin", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (client, _) = move_one_twin(&mut rig, std::process::id());
            let p = reload(&mut rig, Some(client));
            assert_eq!((p.x, p.y), SECOND);
        });
    }

    #[test]
    fn a_tile_matched_by_title_prefers_the_open_window_to_an_unclaimed_twin() {
        isolated_with_env("layout::reload_tests::a_tile_matched_by_title_prefers_the_open_window_to_an_unclaimed_twin", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let (_client, w) = move_one_twin(&mut rig, std::process::id());
            check_tile_slot(&mut rig, w.app_id(), w.title());
        });
    }

    #[test]
    fn reload_can_still_restore_a_closed_window() {
        isolated_with_env("layout::reload_tests::reload_can_still_restore_a_closed_window", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            close_from_app(&mut rig);
            let p = reload(&mut rig, None);
            assert_eq!((p.x, p.y), FIRST);
        });
    }

    #[test]
    fn reload_reads_places_saved_before_open_and_closed_windows_were_distinguished() {
        isolated_with_env("layout::reload_tests::reload_reads_places_saved_before_open_and_closed_windows_were_distinguished", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
            let mut rig = Rig::start();
            let old = serde_json::json!([{"app_id":"olo.test.touch-0","title":"Amber","x":38,"y":54,"workspace":0,"minimized":false,"focused":true,"at":now()}]);
            std::fs::write(path().unwrap(), old.to_string()).unwrap();
            rig.state.layout = load();
            let _back = Window::framed(&mut rig, 0);
            let p = &rig.state.restored.last().unwrap().1;
            assert_eq!((p.x, p.y), FIRST);
        });
    }
}

#[cfg(test)]
mod tests {

    /// What was saved on a display moves as far as the display has: a part
    /// zoom's own frame with it, as its place (Astra's review, 2026-11-29:
    /// kept as saved, Restore took it to the display now where its own
    /// was).
    #[test]
    fn what_was_saved_on_a_display_moves_with_it() {
        let then = smithay::utils::Point::from((0, 0));
        let now = smithay::utils::Point::from((1920, 0));
        let shift = super::display_shift(then, now);
        let own = smithay::utils::Point::<i32, smithay::utils::Logical>::from((300, 200));
        assert_eq!(own + shift, smithay::utils::Point::from((2220, 200)));
        assert_eq!(super::display_shift(now, now), smithay::utils::Point::from((0, 0)), "not moved: as saved");
    }

    use super::*;

    /// A child goes across its parent's middle, a quarter down it, and
    /// never on the parent's tab: under a short parent, a tab and 8 points
    /// under the parent's top (Opus's look, 2026-11-28: the alert's tab
    /// at the parent's top cut the parent's short).
    #[test]
    fn a_child_never_covers_its_parents_tab() {
        use smithay::utils::{Rectangle, Size};
        let parent = |h: i32| Rectangle::new(Point::from((100, 200)), Size::from((240, h)));
        let alert = Size::from((400, 150));
        let short = over_parent(parent(100), alert);
        assert_eq!(short, Point::from((100 + (240 - 400) / 2, 200 + olo_theme::deco::TAB_HEIGHT + 8)), "under the short parent's tab");
        let tall = over_parent(Rectangle::new(Point::from((0, 0)), Size::from((1000, 900))), alert);
        assert_eq!(tall, Point::from((300, 900 / 4 - 50)), "a quarter down a tall one");
        assert!(tall.y >= olo_theme::deco::TAB_HEIGHT + 8);
    }

    /// Windows that went just before app_server did keep their places
    /// among those still showing, whatever of them went and in whatever
    /// order.
    #[test]
    fn windows_gone_a_moment_ago_keep_their_places_in_the_stacking() {
        // The stack was X A K L Y (bottom first), ids 1 to 5; A, K and L
        // are one app's, gone together (each by the stack before the
        // first went); X and Y still show.
        let g = |at, id, under: &'static [u64], over: &'static [u64]| Gone { at, id, under, over };
        let three = [g(0, 2, &[1], &[3, 4, 5]), g(1, 3, &[1, 2], &[4, 5]), g(2, 4, &[1, 2, 3], &[5])];
        use Who::{Gone as Went, Showing};
        assert_eq!(stacking_order(&[1, 5], &three), [Showing(0), Went(0), Went(1), Went(2), Showing(1)]);
        // In the other order of going.
        let back = [g(0, 4, &[1, 2, 3], &[5]), g(1, 3, &[1, 2], &[4, 5]), g(2, 2, &[1], &[3, 4, 5])];
        assert_eq!(stacking_order(&[1, 5], &back), [Showing(0), Went(2), Went(1), Went(0), Showing(1)]);
        // Every window gone (three of one app, nothing else open).
        let all = [g(0, 1, &[], &[2, 3]), g(1, 2, &[1], &[3]), g(2, 3, &[1, 2], &[])];
        assert_eq!(stacking_order(&[], &all), [Went(0), Went(1), Went(2)]);
        let all = [g(0, 3, &[1, 2], &[]), g(1, 1, &[], &[2, 3]), g(2, 2, &[1], &[3])];
        assert_eq!(stacking_order(&[], &all), [Went(1), Went(2), Went(0)]);
        // Two apps gone one after the other: the second's stack no
        // longer had the first's window (id 2) in it.
        let two = [g(0, 2, &[1], &[3, 4]), g(1, 4, &[1, 3], &[])];
        assert_eq!(stacking_order(&[1, 3], &two), [Showing(0), Went(0), Showing(1), Went(1)]);
        // The bottom one gone, and one whose neighbours have all gone
        // for good (on top).
        assert_eq!(stacking_order(&[5, 6], &[g(0, 4, &[], &[5, 6])]), [Went(0), Showing(0), Showing(1)]);
        assert_eq!(stacking_order(&[5, 6], &[g(0, 4, &[8], &[9])]), [Showing(0), Showing(1), Went(0)]);
        // None gone: as they show.
        assert_eq!(stacking_order(&[7, 8], &[]), [Showing(0), Showing(1)]);
        // Three apps gone one after another, as an upgrade has them go
        // (the stack was 5 1 2 3 4 6): the bottom one's, then the top
        // one's, which was over four that hadn't gone yet and that say
        // nothing of it; then those four, the first of them back already
        // and so looked at last.
        let apps = [g(0, 5, &[], &[1, 2, 3, 4, 6]), g(1, 6, &[1, 2, 3, 4], &[]), g(2, 2, &[1], &[3, 4]), g(3, 3, &[1, 2], &[4]), g(4, 4, &[1, 2, 3], &[]), g(5, 1, &[], &[2, 3, 4])];
        assert_eq!(stacking_order(&[], &apps), [Went(0), Went(5), Went(2), Went(3), Went(4), Went(1)]);
        // The same with one that never went, in the middle of them (9,
        // over 2 and under 3): each by what it says of it.
        let around = [g(0, 6, &[1, 2, 9, 3], &[]), g(1, 1, &[], &[2, 9, 3]), g(2, 3, &[2, 9], &[]), g(3, 2, &[], &[9])];
        assert_eq!(stacking_order(&[9], &around), [Went(1), Went(3), Showing(0), Went(2), Went(0)]);
    }

    #[test]
    fn the_workspaces_showing_come_back() {
        // As an app_server from before `showing` saved it: none to go back to.
        let old = r#"[{"app_id":"olo.tracker","title":"Home","x":200,"y":600,"workspace":2,"minimized":false,"focused":true,"at":1}]"#;
        let list: Vec<Placement> = serde_json::from_str(old).unwrap();
        assert!(list[0].showing.is_none() && showing(&list, 4).is_empty());
        // From before each display had its own: the one for them all.
        let saved = serde_json::to_string(&[Placement { showing: Some(2), ..list[0].clone() }]).unwrap();
        let list: Vec<Placement> = serde_json::from_str(&saved).unwrap();
        assert_eq!(showing(&list, 4).get(EVERY), Some(&2));
        // Fewer workspaces now: the last.
        assert_eq!(showing(&list, 2).get(EVERY), Some(&1));
        assert!(showing(&[], 4).is_empty());
        // Each display's.
        let displays = vec![("eDP-1".to_owned(), 1), ("Dell Inc. DELL S2425HS 8K08534".to_owned(), 3)];
        let saved = serde_json::to_string(&[Placement { showing: Some(1), displays, ..list[0].clone() }]).unwrap();
        let map = showing(&serde_json::from_slice::<Vec<Placement>>(saved.as_bytes()).unwrap(), 4);
        assert_eq!((map.get("eDP-1"), map.get("Dell Inc. DELL S2425HS 8K08534"), map.get(EVERY)), (Some(&1), Some(&3), None));
    }

    /// A window zoomed to a part of its display is saved so, with its own
    /// frame to go back to, and comes back so; one saved before either was
    /// kept comes back with neither (Astra's review, 2026-11-29).
    #[test]
    fn a_part_zoom_comes_back_with_its_own_frame() {
        let old = r#"[{"app_id":"olo.tracker","title":"Home","x":200,"y":600,"workspace":2,"minimized":false,"focused":true,"at":1}]"#;
        let list: Vec<Placement> = serde_json::from_str(old).unwrap();
        assert_eq!((list[0].to_part, list[0].own_frame), (None, None));
        let zoomed = Placement { to_part: Some(0.5), own_frame: Some((48, 40, 600, 400)), ..list[0].clone() };
        let saved = serde_json::to_string(&[zoomed]).unwrap();
        let back: Vec<Placement> = serde_json::from_str(&saved).unwrap();
        assert_eq!((back[0].to_part, back[0].own_frame), (Some(0.5), Some((48, 40, 600, 400))));
        // (Not zoomed: nothing more written.)
        assert!(!serde_json::to_string(&list[0]).unwrap().contains("to_part"));
    }
}
