//! Running an app and opening its windows.
//!
//! [`run`] starts the program (its look, its keyboard profile, the
//! agents' socket) and runs its looper on the main thread;
//! [`open_window`] opens a window on a looper of its own, the app's
//! view inside a [`Frame`], which paints the panel behind it and sets
//! Olo's font and the palette's text colour.

use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use olo_interface::{
    AnyChild, AppCx, Bounds, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, Looper, LooperHandle, Messenger, ParentElement as _, Pixels, ScrollHandle, SharedString, Size,
    Styled as _, View, WindowCx, WindowHandle, WindowId, WindowSpec, div, px, size,
};
use olo_kit_base::Proxy;

use crate::{style, theme};

/// How a new window should appear.
#[derive(Clone, Debug)]
pub struct WindowOptions {
    pub title: SharedString,
    /// The content's logical size (decorations are app_server's).
    pub size: (f32, f32),
    pub min_size: Option<(f32, f32)>,
    /// Its largest (0: free along that side); no larger than its smallest
    /// along a side, it's fixed along it, and app_server neither tiles
    /// nor groups it (a Find panel's height).
    pub max_size: Option<(f32, f32)>,
    /// Paint the panel colour behind the content (most windows want it).
    pub panel: bool,
    /// A utility window (a small tool such as DeskCalc) that floats over
    /// auto-tiled windows rather than taking a tile (the xdg-toplevel-tag
    /// `floating`).
    pub floating: bool,
    /// A surface of the desktop's own (Deskbar, notifications, an
    /// overlay) rather than a window: where it sits.
    pub layer: Option<olo_interface::LayerShellOptions>,
    /// A dialog (never a tab), modal or not.
    pub dialog: Option<olo_interface::Dialog>,
    /// Never resized (an alert).
    pub fixed: bool,
    /// The arrival number from `display_arrivals` for this lock window.
    pub lock_output: Option<u64>,
    /// Belongs to the app's window that has the keyboard (a chat's Info
    /// over its chat): opens over it, never a tab beside it.
    pub child: bool,
    /// Belongs to another program's window, by the handle it exported
    /// (xdg-foreign): a portal's dialog over the app that asked.
    pub foreign_parent: Option<String>,
    /// Opens with its tab under the pointer (the xdg-toplevel-tag
    /// `under-pointer`): a tab torn off a strip, to move with it
    /// ([`begin_move`]).
    pub under_pointer: bool,
    /// What app_server knows this window by when the app comes back (a
    /// restart, an upgrade): its place, workspace, tab's place in its
    /// group and tile are this window's, not another's of the same title
    /// (the xdg-toplevel-tag word `restore:KEY`; [`Self::restore_key`]).
    pub restore_key: Option<String>,
    /// Opens full screen, on the display the person is at (asked before
    /// its first frame, so it's never drawn at `size` first): something
    /// that takes the whole of their attention, done with the keyboard
    /// (the palm trainer). `size` is what it's laid out at until then.
    pub fullscreen: bool,
    /// The display it opens full screen on, by name
    /// ([`Self::fullscreen_on`]).
    pub fullscreen_on: Option<String>,
    /// Opens at the size the window of this name was last left at, `size`
    /// the first time (`kept`): an app's main window, a document's.
    pub keep_size: Option<SharedString>,
    /// Reopen a floating panel at the position kept for its size key
    /// on this desktop (see [`Self::keep_frame`]).
    pub keep_position: bool,
    /// What it shows needs this height: in a window less tall (on a short
    /// screen) it's laid out at it all the same and scrolls (the window's
    /// `Frame` does it; a panel needn't).
    pub content_height: Option<f32>,
    /// As tall as what it shows needs (`size`'s height at least), never
    /// taller than the screen has room for, where it scrolls: see
    /// [`Self::fits_content`].
    pub fit_content: bool,
    /// Its place in a group of windows raised as one act
    /// ([`Self::raised_with`]).
    pub raise_group: Option<olo_interface::RaisePlace>,
    /// It names no parent, not even the window with the keyboard
    /// ([`Self::no_parent`]).
    pub no_parent: bool,
    /// It closes when the window it names as its parent closes
    /// ([`Self::closes_with_parent`]).
    pub closes_with_parent: bool,
    /// Listed private from its first appearance (the xdg-toplevel-tag
    /// word `private`; see [`Self::private`]).
    pub private: bool,
}

impl WindowOptions {
    pub fn new(title: impl Into<SharedString>, width: f32, height: f32) -> Self {
        WindowOptions {
            title: crate::words::of(title),
            size: (width, height),
            min_size: None,
            max_size: None,
            panel: true,
            floating: false,
            layer: None,
            dialog: None,
            fixed: false,
            lock_output: None,
            child: false,
            foreign_parent: None,
            under_pointer: false,
            restore_key: None,
            fullscreen: false,
            fullscreen_on: None,
            keep_size: None,
            keep_position: false,
            content_height: None,
            fit_content: false,
            raise_group: None,
            no_parent: false,
            closes_with_parent: false,
            private: false,
        }
    }

    /// The window follows what it shows (HACKING, "Windows fit what they
    /// show"): a `fixed` one as tall as its content needs, `size`'s height
    /// at least, growing and shrinking with it (a tab with more rows, a
    /// display's brightness, a longer message); one the person sizes is
    /// never shorter than its content needs (grown when it needs more).
    /// Never taller than the shortest screen less room for its tab
    /// ([`screen_room`]): past that, its Frame scrolls what it shows, the
    /// window widened by the scroll bar. Every alert and dialog has it;
    /// give it to every other window whose content sets its size (forms,
    /// panels); a document's window is the person's to size. The content
    /// is laid out at its own height: a list in it shrinks (in a
    /// `flex_1().min_h_0()` box) and scrolls, never the whole of it.
    pub fn fits_content(mut self) -> Self {
        self.fit_content = true;
        self
    }

    /// A BAlert window `width` × `height`: fixed, modal over the app's
    /// window that has the keyboard (if any), never tiled or a tab.
    /// Follows what it shows (`fits_content`): `height` is its least.
    pub fn alert(title: impl Into<SharedString>, width: f32, height: f32) -> Self {
        WindowOptions { floating: true, dialog: Some(olo_interface::Dialog::Modal), fixed: true, fit_content: true, ..WindowOptions::new(title, width, height) }
    }

    /// A dialog (a panel, a sheet): floats, never a tab. Never smaller
    /// than what it shows needs, nor taller than the screen
    /// (`fits_content`).
    pub fn dialog(mut self) -> Self {
        self.floating = true;
        self.dialog = Some(olo_interface::Dialog::Plain);
        self.fit_content = true;
        self
    }

    /// A layer surface (see [`Self::layer`]), `namespace` saying what it
    /// is to the compositor, anchored to the edges given (top, bottom,
    /// left, right), on `layer`; refine it with [`Self::layer_options`].
    pub fn layer(mut self, namespace: &str, layer: olo_interface::LayerShellLayer, anchor: (bool, bool, bool, bool)) -> Self {
        self.layer = Some(olo_interface::LayerShellOptions {
            layer,
            anchor,
            exclusive_zone: 0,
            margin: (0, 0, 0, 0),
            keyboard: olo_interface::LayerKeyboard::None,
            namespace: namespace.to_owned(),
            output: None,
            output_arrival: None,
        });
        self
    }

    /// Changes the layer surface's options (exclusive zone, margins,
    /// keyboard, output).
    pub fn layer_options(mut self, f: impl FnOnce(&mut olo_interface::LayerShellOptions)) -> Self {
        if let Some(l) = self.layer.as_mut() {
            f(l);
        }
        self
    }

    /// Without the panel colour behind it (an overlay draws all of it).
    pub fn no_panel(mut self) -> Self {
        self.panel = false;
        self
    }

    /// Known by `key` when the app comes back (see [`Self::restore_key`]
    /// the field): the same window's key each time, unique among the
    /// app's windows (a document's path, a number the app keeps with the
    /// window). Spaces are taken out.
    pub fn restore_key(mut self, key: impl Into<String>) -> Self {
        self.restore_key = Some(key.into());
        self
    }

    /// Listed private from its first appearance (`WindowInfo::private`:
    /// a program that keeps a record of what was worked on leaves it
    /// out), with the xdg-toplevel-tag word `private` in the tag its
    /// first commit carries. Agents still read it: keep them out with
    /// `agent::protect`, which lists a window private too.
    /// `agent::mark_private(cx, false)` takes it away later.
    pub fn private(mut self) -> Self {
        self.private = true;
        self
    }

    /// Floats over auto-tiled windows (see [`Self::floating`]).
    pub fn floating(mut self) -> Self {
        self.floating = true;
        self
    }

    /// Opens over the app's window that has the keyboard, as its own
    /// (see [`Self::child`]).
    pub fn child(mut self) -> Self {
        self.child = true;
        self
    }

    /// Opens full screen (see [`Self::fullscreen`]).
    pub fn fullscreen(mut self) -> Self {
        self.fullscreen = true;
        self
    }

    /// Opens full screen on the display named `display`
    /// ([`crate::display_names`]), wherever the person is: a talk's
    /// slides on the projector. (One that has gone is passed over for the
    /// display the person is at.) `WindowCx::fill_display` moves it later.
    pub fn fullscreen_on(mut self, display: Option<String>) -> Self {
        self.fullscreen = true;
        self.fullscreen_on = display;
        self
    }

    pub fn min_size(mut self, width: f32, height: f32) -> Self {
        self.min_size = Some((width, height));
        self
    }

    /// What it shows needs `height`: shorter, the window scrolls it.
    pub fn content_height(mut self, height: f32) -> Self {
        self.content_height = Some(height);
        self
    }

    /// Opens at the size the app's window called `name` was last left at
    /// (`size` until there is one), kept as the person changes it.
    pub fn keep_size(mut self, name: impl Into<SharedString>) -> Self {
        self.keep_size = Some(name.into());
        self
    }

    /// Keep the size as with [`Self::keep_size`]. For a floating panel,
    /// also ask app_server to remember its position on this desktop.
    /// Use a stable name without spaces, up to 128 bytes.
    pub fn keep_frame(mut self, name: impl Into<SharedString>) -> Self {
        self.keep_position = true;
        self.keep_size(name)
    }

    pub fn max_size(mut self, width: f32, height: f32) -> Self {
        self.max_size = Some((width, height));
        self
    }

    /// Opens over another program's window (see [`Self::foreign_parent`]),
    /// given as a portal gives it (`wayland:HANDLE`, or the handle
    /// alone); nothing if empty.
    pub fn foreign_parent(mut self, handle: impl Into<String>) -> Self {
        let handle = handle.into();
        self.foreign_parent = Some(handle.strip_prefix("wayland:").map(str::to_owned).unwrap_or(handle)).filter(|h| !h.is_empty());
        self
    }

    /// Opens at the next place of `group`, a group of windows raised as
    /// one act once each of them is there: the first in front with the
    /// keyboard, each other directly under the one before it (Tracker
    /// showing files in several folders). It opens behind, without the
    /// keyboard, so the keyboard never passes through it: the first is
    /// given it as the act comes up. An open window takes its place with
    /// [`RaiseGroup::add`](crate::RaiseGroup::add). A group has at most
    /// 256 places, and a program at most 64 groups unfinished at once
    /// (not done yet, or done and waiting for their windows to draw): a
    /// window named past them opens as it would without the group. Once
    /// a later group of the program is raised, an earlier one not raised
    /// yet raises nothing, and its windows open behind. Its place is
    /// given up if these options are dropped unopened, or named again
    /// for another group; copies of them are one place, taken by the
    /// first window opened with it. Options made before the program
    /// runs keep their place till they are opened.
    pub fn raised_with(self, group: &mut crate::RaiseGroup) -> Self {
        self.raised_at(group.place())
    }

    /// [`raised_with`](Self::raised_with) at a place taken from the group
    /// beforehand ([`RaiseGroup::place`](crate::RaiseGroup::place)): a
    /// window opened after others of the act that comes up ahead of them.
    pub fn raised_at(mut self, place: olo_interface::RaisePlace) -> Self {
        self.raise_group = Some(place);
        self
    }

    /// A dialog or alert that names no parent: opened from no window, it
    /// isn't given the window with the keyboard as its parent either.
    /// An independent dialog opens over the app's active document or in
    /// the middle of the display. It can go behind the document when the
    /// user returns to it.
    pub fn no_parent(mut self) -> Self {
        self.no_parent = true;
        self
    }

    /// It closes when the window it names as its parent then closes,
    /// whichever that is by then (`RaiseGroup::add_chain_over` can name
    /// another, for one naming none too). Opened over a window
    /// ([`open_window_here`]), it doesn't belong to it. The bottom alert
    /// of an `AlertChain`, and an alert it opens on its own.
    pub fn closes_with_parent(mut self) -> Self {
        self.closes_with_parent = true;
        self
    }
}

impl WindowOptions {
    fn position_tag(&self) -> Option<String> {
        let name = self.keep_size.as_ref()?.as_str();
        if !self.keep_position || !self.floating || self.under_pointer || self.child || self.dialog.is_some() || self.foreign_parent.is_some() {
            return None;
        }
        (!name.is_empty() && name.len() <= 128 && !name.contains(char::is_whitespace) && !name.contains(char::is_control)).then(|| format!("position:{name}"))
    }

    /// What the display thread is asked for.
    fn spec(&self) -> WindowSpec {
        let (mut w, mut h) = self.size;
        // (Held to what it may be now.)
        if let Some((min_w, min_h)) = self.min_size {
            (w, h) = (w.max(min_w), h.max(min_h));
        }
        if let Some((max_w, max_h)) = self.max_size {
            (w, h) = (if max_w > 0.0 { w.min(max_w) } else { w }, if max_h > 0.0 { h.min(max_h) } else { h });
        }
        // (A surface no bigger than nothing has no buffer to show:
        // app_server ends the connection of a program that offers one.)
        let (w, h) = (w.max(1.0), h.max(1.0));
        let restore = self.restore_key.as_ref().map(|k| format!("restore:{}", k.split_whitespace().collect::<String>()));
        let mut tags: Vec<&str> =
            [(self.floating, "floating"), (self.under_pointer, "under-pointer"), (self.private, olo_protocol::PRIVATE_TAG)].into_iter().filter_map(|(on, tag)| on.then_some(tag)).collect();
        if self.dialog == Some(olo_interface::Dialog::Plain) && self.no_parent && self.foreign_parent.is_none() {
            tags.push("independent-dialog");
        }
        tags.extend(restore.as_deref());
        let position = self.position_tag();
        tags.extend(position.as_deref());
        if crate::chord::local() {
            tags.push(olo_protocol::app_keys::LOCAL_CHORDS_TAG);
        }
        WindowSpec {
            title: self.title.clone(),
            size: (w, h),
            min_size: self.min_size,
            max_size: self.max_size,
            kind: if self.lock_output.is_some() {
                olo_interface::WindowKind::SessionLock
            } else if self.layer.is_some() {
                olo_interface::WindowKind::LayerShell
            } else if self.child {
                // (Its parent is the window with the keyboard.)
                olo_interface::WindowKind::Floating
            } else {
                olo_interface::WindowKind::Normal
            },
            layer_shell: self.layer.clone(),
            dialog: self.dialog,
            toplevel_tag: (!tags.is_empty()).then(|| tags.join(" ")),
            foreign_parent: self.foreign_parent.clone(),
            session_lock_output: self.lock_output,
            // A layer that draws no panel (an overlay drawing its own
            // panel, the command palette's) shows what's under it.
            background: if self.layer.is_some() && !self.panel { olo_interface::WindowBackgroundAppearance::Transparent } else { olo_interface::WindowBackgroundAppearance::Opaque },
            fullscreen: self.fullscreen,
            fullscreen_on: self.fullscreen_on.clone(),
            resizable: !self.fixed,
            focus: self.layer.as_ref().is_none_or(|l| l.keyboard != olo_interface::LayerKeyboard::None),
            raise_group: self.raise_group.clone(),
            no_parent: self.no_parent,
            closes_with_parent: self.closes_with_parent,
        }
    }
}

/// A window's first view: the panel behind the app's view, Olo's font
/// and the palette's text colour for what it draws, the window's own
/// keys, and, for a window that follows what it shows
/// (`WindowOptions::fits_content`), its size.
pub struct Frame {
    content: AnyChild,
    panel: bool,
    /// Has the keyboard when nothing in the window does, so the menu
    /// bar's keys reach it.
    focus: FocusHandle,
    /// Its size is noted as it changes (`WindowOptions::keep_size`).
    keep: Option<SharedString>,
    /// The height what it shows needs, and where it's scrolled to in a
    /// window less tall (`WindowOptions::content_height`).
    content_height: Option<f32>,
    scroll: ScrollHandle,
    /// The window follows what it shows (`WindowOptions::fits_content`).
    fit: Option<Fit>,
    /// A control lit to say "here" (`spotlight`): where, and since when.
    lit: Option<(Bounds<Pixels>, Instant)>,
    /// It draws the window's menu bar itself, over what it scrolls
    /// (`menu::BarPinned`).
    bar_pinned: bool,
    /// A layout moved its root or its content, and it follows once both
    /// have been told (`FrameMessage::Laid`).
    follow_due: bool,
}

/// A window that follows what it shows: its size as designed, what its
/// content needed as last laid out, and the size last asked for.
struct Fit {
    design: (f32, f32),
    /// The narrowest it can be laid out (a fixed one's least width,
    /// `WindowOptions::min_size`: its columns stacked), its own width if
    /// it can't be narrower.
    narrowest: f32,
    /// Its size is its content's, not the person's.
    fixed: bool,
    need: Option<f32>,
    /// Height of the root in the same layout as the measured content.
    laid_height: f32,
    /// The size last asked for (so each is asked once).
    asked: Option<(f32, f32)>,
    /// A resize asked for and not made yet: the size it was then, and
    /// when (nothing is shown until it's another, or `RESIZE_WAIT`).
    resizing: Option<(Size<Pixels>, Instant)>,
    /// What it shows needs more than the screen has room for: scrolled,
    /// down and across ([`fitted`]).
    scrolls: (bool, bool),
    /// What it waits for before it's first shown ([`hold_first_show`]).
    first: Arc<FirstShow>,
    /// Whether the compositor held its size as it last followed what it
    /// shows: held another way since (put in a tile, let go of), it
    /// follows again.
    held: bool,
    /// The room it last fitted in ([`frame_room`]): another since (put on
    /// another display, Deskbar folded away there), it fits again.
    room: (f32, f32),
}

/// What a window's frame is told.
#[derive(Clone)]
pub enum FrameMessage {
    /// What it shows was laid out this tall.
    Measured(f32),
    /// The window is another size, or held another way.
    Sized,
    /// A hold on its first showing was let go, or its wait is over.
    HoldLetGo,
    /// What a layout moved has all been told (`Sized`, `Measured`).
    Laid,
    /// A display came or went: the room there is may be another.
    Displays,
    /// The bar it pins over what it scrolls has other titles, or none
    /// (`menu::BarPinned`): drawn again, and followed (no bar, nothing
    /// to pin).
    BarChanged,
    /// A menu of the window's bar opened or went where the bar's own
    /// element isn't known yet (opened by its title for an agent or a
    /// test, before any pointer was on the bar): its bar said again by
    /// what shows it, so its open title is lit (`menu::repaint_bar`).
    BarOpened,
    /// What it shows needs this height (`set_content_height`).
    ContentHeight(Option<f32>),
    /// A new message at the top of the content needs attention.
    ContentTop,
    /// The app measured new widths for a fixed window.
    FittedWidth { width: f32, narrowest: f32 },
    /// A new page replaces the one the user scrolled.
    ResetScroll,
    /// A control here is lit for a moment (`spotlight::show`).
    Light(Bounds<Pixels>),
    /// The lit control's moment is over.
    Unlit,
}

/// The longest a window that fits what it shows holds back what it
/// shows for a resize it asked for: a compositor that keeps it at its
/// size (a tile, Focus's zoom) never makes it, and the window was never
/// seen (DiskBackup in Focus, Ben 2026-11-08: "an entry in the deskbar
/// but no windows").
pub const RESIZE_WAIT: Duration = Duration::from_millis(300);

/// How long a window that fits what it shows waits, at most, for what it
/// asked for as it opened before it's first shown ([`hold_first_show`]):
/// an answer slower than this shows it as it is, and it grows when the
/// answer comes.
pub const FIRST_SHOW_WAIT: Duration = Duration::from_millis(150);

/// A window's first showing, held ([`hold_first_show`]).
pub struct FirstShow {
    opened: Instant,
    /// The holds not let go yet.
    waiting: AtomicUsize,
    /// It was shown (or stopped waiting): no more holds.
    over: AtomicBool,
    /// Its frame, told as each hold is let go (from any thread).
    frame: Messenger<FrameMessage>,
}

impl FirstShow {
    /// Whether what it shows is held back (something asked for is still
    /// to come, and there's time to wait for it).
    fn holding(&self) -> bool {
        if self.over.load(Ordering::SeqCst) {
            return false;
        }
        if self.waiting.load(Ordering::SeqCst) > 0 && self.opened.elapsed() < FIRST_SHOW_WAIT {
            return true;
        }
        self.over.store(true, Ordering::SeqCst);
        false
    }
}

/// A hold on a window's first showing ([`hold_first_show`]): let go by
/// dropping it, on any thread.
pub struct FirstShowHold(Arc<FirstShow>);

impl Drop for FirstShowHold {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
        self.0.frame.send(FrameMessage::HoldLetGo);
    }
}

/// The windows not shown yet that fit what they show: their holds.
#[derive(Default)]
struct FirstShows(std::collections::HashMap<WindowId, Arc<FirstShow>>);

/// Hold a window that fits what it shows (`WindowOptions::fits_content`)
/// from being first shown until what it asked for as it opened has come
/// (a worker's answer that adds to what it shows: drop the hold when it's
/// in), for [`FIRST_SHOW_WAIT`] at most: so it opens at the size of what
/// it shows, not at a size it grows from a moment later. Nothing waits
/// for it: what the window would have shown before is held back. None
/// once it has been shown, and for other windows.
pub fn hold_first_show(cx: &mut WindowCx) -> Option<FirstShowHold> {
    let id = cx.window_id();
    let first = cx.looper().state::<FirstShows>()?.0.get(&id).cloned()?;
    if first.over.load(Ordering::SeqCst) {
        return None;
    }
    first.waiting.fetch_add(1, Ordering::SeqCst);
    Some(FirstShowHold(first))
}

/// The size a window that follows what it shows should be (`viewport` now,
/// its content needing `need`, the screen having `room` across and down:
/// [`screen_room_across`], [`screen_room`]), and whether its content
/// scrolls there: down, and across. A fixed window wider than the room
/// (a panel made for 1280 points on a screen of 720: 1440 × 900 at 2×)
/// is as wide as the room, its content laid out at its own width and
/// scrolled across, the bar along its foot counted in its height; it had
/// run off the screen, its scroll bar and last column out of reach (QA,
/// 2026-11-28).
fn fitted(design: (f32, f32), narrowest: f32, fixed: bool, viewport: Size<Pixels>, need: f32, room: (f32, f32)) -> ((f32, f32), (bool, bool)) {
    let bar = crate::widgets::SCROLL_BAR;
    // A resizable dialog fills its viewport. At 1.25×, 602 points can
    // fill 753 pixels (602.4 points). Rounding that fill up would ask for
    // 603 points, then 604. Round up only when the content needs more.
    let height = f32::from(viewport.height);
    let need = if fixed {
        need.ceil().max(design.1)
    } else if need > height {
        need.ceil()
    } else {
        height
    };
    // A fixed one that can be laid out narrower (`narrowest`, a panel
    // whose columns stack) is as wide as the room has for it, down to
    // that, and scrolled only down: at its own width, scrolled across,
    // its second column was cut mid-word (Opus's look, 2026-11-28).
    let width = |down: bool| if fixed { design.0.min(room.0 - if down { bar } else { 0.0 }).max(narrowest.min(design.0)) } else { f32::from(viewport.width) };
    let mut down = need > room.1 + 0.5;
    // (The person's size is the person's: only a fixed one is held to
    // the room across, the bar down its side with it.)
    let across = fixed && width(down) + if down { bar } else { 0.0 } > room.0 + 0.5;
    if across {
        down |= need + bar > room.1 + 0.5;
    }
    let w = if across { room.0.floor() } else { width(down) + if down && fixed { bar } else { 0.0 } };
    let h = if down { room.1.floor() } else { need + if across { bar } else { 0.0 } };
    ((w, h), (down, across))
}

/// Whether a window that follows what it shows scrolls down and across
/// at `now`, the size it's held at (by the compositor: a tile, a zoom,
/// or less than it asked for, put beside Deskbar), as [`fitted`] has it
/// in the room it asks within: a fixed one narrower than its own width
/// is laid out at that and scrolled across, its bar along its foot
/// taking from the height (held, it had only scrolled down, its right
/// cut off: review, 2026-11-28).
fn scrolls_at(design: (f32, f32), narrowest: f32, fixed: bool, now: Size<Pixels>, need: f32) -> (bool, bool) {
    let bar = crate::widgets::SCROLL_BAR;
    let (w, h) = (f32::from(now.width), f32::from(now.height));
    let mut down = need > h + 0.5;
    let across = fixed && narrowest.min(design.0) + if down { bar } else { 0.0 } > w + 0.5;
    if across {
        down |= need + bar > h + 0.5;
    }
    (down, across)
}

/// Room left above a window's tab and around it on a screen.
const SCREEN_EDGES: f32 = 64.0;

/// A window's frame, both sides together (app_server's decorator: 5
/// points each side).
const WINDOW_SIDES: f32 = 2.0 * 5.0;

/// Room across a screen that isn't a window's: Deskbar's column, the gap
/// beside it (app_server's `usable_area`, which windows stop at as on
/// BeOS) and a window's frame each side.
const BESIDE_DESKBAR: f32 = crate::metrics::DESKBAR_WIDTH + 4.0 + WINDOW_SIDES;

/// The height of the smallest screen Olo is made for (1280 × 800), in
/// points.
pub const SMALLEST_SCREEN_HEIGHT: f32 = 800.0;

/// Its width.
pub const SMALLEST_SCREEN_WIDTH: f32 = 1280.0;

/// The widest a window may be: the narrowest display's width in points,
/// less Deskbar's column and a window's frame ([`BESIDE_DESKBAR`]: windows
/// stop beside Deskbar, and at the room round the window alone a fixed
/// panel ran under it, its scroll bar out of reach, on a screen of 720
/// points: reviews, 2026-11-28), never under 320. On the smallest screen
/// Olo is made for, the room is 1,094 points wide. The widest fitted
/// window is Display at 1,000 points.
pub fn screen_room_across() -> f32 {
    #[cfg(feature = "lint")]
    if let Some(room) = crate::lint::room_across_for_tests() {
        return room;
    }
    // (Before any display is known, the smallest screen's.)
    let narrowest = olo_interface::displays().iter().map(|d| f32::from(d.size.width)).reduce(f32::min).unwrap_or(SMALLEST_SCREEN_WIDTH);
    room_across(narrowest)
}

/// [`screen_room_across`] on a display `width` points wide.
fn room_across(width: f32) -> f32 {
    let beside = BESIDE_DESKBAR.max(SCREEN_EDGES);
    width.max(320.0 + beside) - beside
}

/// The room a window that fits what it shows has (across, down): once
/// it's on a display whose room for windows app_server has said (its
/// usable area: all of it but Deskbar's column and its gap, so all of its
/// width with Deskbar folded away), that room less the window's frame
/// each side; until then, the narrowest display's less Deskbar's column
/// ([`screen_room_across`]: a window opened before it's placed fits
/// wherever it goes). As tall as [`screen_room`], and no taller than the
/// usable area's height allows (`room_down_in`) where that's known.
/// (Folded away, Deskbar's room was kept from fitted panels: Astra,
/// 2026-11-28.)
fn frame_room(cx: &olo_interface::WindowCx) -> (f32, f32) {
    let estimate = (screen_room_across(), screen_room());
    // (The lint's screen is the one it gives, not this one's.)
    #[cfg(feature = "lint")]
    if crate::lint::room_across_for_tests().is_some() {
        return estimate;
    }
    match cx.display_bounds().and_then(crate::theme::usable_area_in) {
        // (Down, no taller than its display's room either: a panel's zone
        // over it, 120 points of an 800-point display, left 680, and the
        // window's 736 ran past it: Astra's review, 2026-11-28.)
        Some(area) => (room_in(area.width as f32), estimate.1.min(room_down_in(area.height as f32))),
        None => estimate,
    }
}

/// The room down for a window in a usable area `height` points tall: all
/// of it but room for its tab and edges, as [`screen_room`] leaves (never
/// under 240).
fn room_down_in(height: f32) -> f32 {
    height.max(240.0 + SCREEN_EDGES) - SCREEN_EDGES
}

/// The room across for a window in a usable area `width` points wide:
/// all of it but the window's frame (never under 320).
fn room_in(width: f32) -> f32 {
    (width - WINDOW_SIDES).max(320.0)
}

/// The height in points of the display `cx`'s window is on; until it's
/// been told which (a popup just opened: a submenu, opened from another
/// popup), the shortest display the app knows of, else the smallest
/// screen. Never unbounded: what's sized by it stays drawable (Tracker
/// went down on a popup 23,750 points tall, more than the GPU makes a
/// surface for, 2026-11-14; a menu's height went unlimited without its
/// display).
pub fn display_height(cx: &olo_interface::WindowCx) -> f32 {
    cx.display_bounds().map(|d| f32::from(d.size.height)).or_else(|| olo_interface::displays().iter().map(|d| f32::from(d.size.height)).reduce(f32::min)).unwrap_or(SMALLEST_SCREEN_HEIGHT)
}

/// The tallest a window may be: the shortest display's height in points,
/// less room for the window's tab and edges (never under 240).
pub fn screen_room() -> f32 {
    #[cfg(feature = "lint")]
    if let Some(room) = crate::lint::room_for_tests() {
        return room;
    }
    // (Before any display is known, the smallest screen's: never unbounded.)
    let shortest = olo_interface::displays().iter().map(|d| f32::from(d.size.height)).reduce(f32::min).unwrap_or(SMALLEST_SCREEN_HEIGHT);
    shortest.max(240.0 + SCREEN_EDGES) - SCREEN_EDGES
}

/// Next Tab (+1: ⌃Tab, ⌃Page Down) or Previous Tab (−1: ⌃⇧Tab, ⌃Page Up);
/// 0 for any other key.
pub fn tab_step(k: &olo_interface::Keystroke) -> i32 {
    let m = &k.modifiers;
    if !m.control || m.alt || m.platform {
        return 0;
    }
    match k.key.as_str() {
        "tab" if m.shift => -1,
        "tab" => 1,
        "pageup" if !m.shift => -1,
        "pagedown" if !m.shift => 1,
        _ => 0,
    }
}

impl Frame {
    /// An outstanding fit request can outlast the hold on presenting frames.
    pub(crate) fn awaiting_fit(&self) -> bool {
        self.fit.as_ref().is_some_and(|fit| fit.asked.is_some())
    }

    /// Follows once the layout that told it has told all it moved. The
    /// root hears its new size (`Sized`) before its content says how tall
    /// it was laid out (`Measured`), and the content says nothing when
    /// its bounds stayed. Followed at `Sized`, a window its person or app
    /// sizes, whose content's box fills it, had the old height as its
    /// need, and asked for it again: Quick Look grew with a tall picture
    /// and never shrank for a shorter one. And kept as no need when it
    /// only fitted, a window made shorter than its content's least
    /// height, which it had been exactly, heard nothing more, and cut
    /// its content off (`ui_lint_a_fitted_window_its_app_makes_smaller_stays_smaller`).
    fn follow_when_laid(&mut self, cx: &mut Cx<Self>) {
        if self.fit.is_some() && !std::mem::replace(&mut self.follow_due, true) {
            let laid = cx.msg_with(|_: &()| FrameMessage::Laid);
            cx.after_bounds(move |cx| laid(&(), cx));
        }
    }

    /// A window that follows what it shows is brought in line with what
    /// its content needs now: asked to be that size (held back until it
    /// is, so it's never seen at the wrong one), or, past the screen's
    /// room, or where the compositor holds its size, scrolled.
    fn follow(&mut self, cx: &mut Cx<Self>) {
        let Some(fit) = self.fit.as_mut() else { return };
        let Some(need) = fit.need else { return };
        // (The room it fits in from now, noted before anything else: a
        // window held back from showing still knows what it fitted for,
        // so its body doesn't ask again, `FrameMessage::Displays`.)
        let room = frame_room(cx);
        fit.room = room;
        // (And how it's held, so too: noted after the hold below, a window
        // opened in a tile asked to follow again at every body while it
        // was held back: Neon's review, 2026-11-28.)
        fit.held = cx.held_state().held();
        // (Not shown at all while what it asked for as it opened is
        // still to come: `hold_first_show`.)
        if !fit.first.over.load(Ordering::SeqCst) {
            if fit.first.holding() {
                let left = FIRST_SHOW_WAIT.saturating_sub(fit.first.opened.elapsed());
                cx.hold_commit(left);
                cx.after(left + Duration::from_millis(2), FrameMessage::HoldLetGo);
                return;
            }
            // (Shown from now: no more holds.)
            let id = cx.window_id();
            if let Some(shows) = cx.looper().state_mut::<FirstShows>() {
                shows.0.remove(&id);
            }
        }
        let now = cx.viewport_size();
        // Its size the compositor's (a tile, a zoom): as given, asking
        // for nothing (and asking again once it isn't), scrolled if what
        // it shows needs more.
        let scrolls = if fit.held {
            fit.resizing = None;
            fit.asked = None;
            scrolls_at(fit.design, fit.narrowest, fit.fixed, now, need)
        } else {
            // A display change can reach us before layout. A body that
            // filled the previous root sets no minimum for the new one.
            // After layout we compare both heights again, even if only
            // the root changed and the content stayed at its minimum.
            let height = f32::from(now.height);
            let need = if !fit.fixed && need <= fit.laid_height { height } else { need };
            let ((w, h), mut scrolls) = fitted(fit.design, fit.narrowest, fit.fixed, now, need, room);
            // A half point can be a full missing pixel at 2×. When the
            // content needs it and the screen has room, restore it.
            let scale = cx.scale_factor();
            let grow = !fit.fixed && !scrolls.0 && (h * scale).round() > (height * scale).round();
            let off = grow || (f32::from(now.width) - w).abs() > 0.5 || (height - h).abs() > 0.5;
            // A height adjustment should keep the window's width. Use
            // whole points only if they produce the same buffer width,
            // so a deliberate half point at 2× survives too.
            let w = if off && !fit.fixed {
                let whole = f32::from(cx.whole_point_window_size().width);
                if (whole * scale).round() / scale == w { whole } else { w }
            } else {
                w
            };
            // (A size asked for and got is forgotten: sized another way
            // after (by its app: Quick Look to its next picture), it's
            // asked again. Kept, the window stayed past the room.)
            if !off {
                fit.asked = None;
            }
            // (The resize asked for is made when its size is another:
            // laid out at it, or at what the compositor gave instead; or
            // it never comes, and the window is shown as it is after
            // `RESIZE_WAIT`.)
            let timed_out = fit.resizing.is_some_and(|(then, at)| then == now && at.elapsed() > RESIZE_WAIT);
            if timed_out || fit.resizing.is_some_and(|(then, _)| then != now) {
                fit.resizing = None;
            }
            if off && fit.asked != Some((w, h)) {
                // The view may already have asked for a size that fits
                // the new display. A height cap based on the old viewport
                // would undo its new width. Give that request the same
                // bounded wait as one made here.
                let waiting_for_view = !fit.fixed && fit.asked.is_none() && cx.resize_pending() && !timed_out;
                if waiting_for_view && fit.resizing.is_some() {
                    return;
                }
                if !waiting_for_view {
                    fit.asked = Some((w, h));
                    cx.resize_window(size(px(w), px(h)));
                }
                fit.resizing = Some((now, Instant::now()));
                cx.hold_commit(RESIZE_WAIT);
                // (Followed again once the wait is up: a resize refused, the
                // size never changing, sent nothing else to follow, and its
                // bars stayed as for the size asked for, what it shows out
                // of reach: review, 2026-11-28.)
                cx.after(RESIZE_WAIT + Duration::from_millis(2), FrameMessage::HoldLetGo);
                if waiting_for_view {
                    return;
                }
            } else if off && fit.resizing.is_none() {
                // Given another size than asked, and that's that (fitted
                // beside Deskbar, onto a smaller display): scrolled as it
                // is, not as it would be at the size asked for.
                scrolls = scrolls_at(fit.design, fit.narrowest, fit.fixed, now, need);
            }
            scrolls
        };
        if std::mem::replace(&mut fit.scrolls, scrolls) != scrolls {
            cx.invalidate();
        }
        if fit.resizing.is_none() {
            cx.release_commit();
        }
        // Scrolled, down or across, its menu bar stays at its top, the
        // rest scrolled under it (`menu::BarPinned`): scrolled across
        // with it, File and Edit went off the window's left (Neon's
        // review, 2026-11-28).
        let pin = (scrolls.0 || scrolls.1) && crate::menu::has_bar(cx);
        if pin != self.bar_pinned {
            self.bar_pinned = pin;
            cx.window_state::<crate::menu::BarPinned>().0 = pin;
            // (Its view's bar is nothing while pinned, its own again
            // after: said again.)
            self.content.invalidate(cx);
            cx.invalidate();
        }
    }
}

impl View for Frame {
    type Message = FrameMessage;

    fn message(&mut self, message: FrameMessage, cx: &mut Cx<Self>) {
        match message {
            FrameMessage::Measured(need) => {
                // (With its bar pinned, what it lays out is the rest: the
                // bar's height is still needed.)
                let bar = if self.bar_pinned { crate::menu::BAR_HEIGHT } else { 0.0 };
                if let Some(fit) = self.fit.as_mut() {
                    fit.need = Some(need + bar);
                }
                self.follow_when_laid(cx);
            }
            FrameMessage::Sized => {
                if let Some(fit) = &mut self.fit {
                    fit.laid_height = f32::from(cx.listener_bounds().size.height);
                }
                // Its size noted as the person changes it (not one the
                // compositor chose: a tile, maximized, full screen).
                if let Some(name) = &self.keep
                    && !cx.held_state().held()
                {
                    let s = cx.viewport_size();
                    crate::kept::note_size(name, (f32::from(s.width).round(), f32::from(s.height).round()));
                }
                if self.content_height.is_some() {
                    cx.invalidate();
                }
                self.follow_when_laid(cx);
            }
            FrameMessage::Laid => {
                self.follow_due = false;
                self.follow(cx);
            }
            FrameMessage::HoldLetGo => self.follow(cx),
            FrameMessage::Displays => {
                if let Some(fit) = self.fit.as_mut() {
                    fit.asked = None;
                }
                self.follow(cx);
            }
            FrameMessage::BarChanged => {
                cx.invalidate();
                self.follow(cx);
            }
            FrameMessage::BarOpened => {
                self.content.invalidate(cx);
                cx.invalidate();
            }
            FrameMessage::ContentHeight(height) => {
                if self.content_height != height {
                    self.content_height = height;
                    if height.is_none() {
                        // A future scroller must start with its own content.
                        self.scroll.set_offset(cx, Default::default());
                    }
                    cx.invalidate();
                }
            }
            FrameMessage::ContentTop => {
                let mut offset = self.scroll.offset();
                offset.y = px(0.);
                self.scroll.set_offset(cx, offset);
            }
            FrameMessage::FittedWidth { width, narrowest } => {
                if let Some(fit) = self.fit.as_mut()
                    && fit.fixed
                    && (fit.design.0 != width || fit.narrowest != narrowest)
                {
                    fit.design.0 = width;
                    fit.narrowest = narrowest;
                    fit.asked = None;
                    cx.invalidate();
                    self.follow(cx);
                }
            }
            FrameMessage::ResetScroll => self.scroll.set_offset(cx, olo_interface::point(px(0.), px(0.))),
            FrameMessage::Light(bounds) => {
                self.lit = Some((bounds, Instant::now()));
                cx.after(crate::spotlight::LIT, FrameMessage::Unlit);
                cx.invalidate();
            }
            // (Lit again since: that one's own end comes.)
            FrameMessage::Unlit => {
                if self.lit.is_some_and(|(_, since)| since.elapsed() >= crate::spotlight::LIT) {
                    self.lit = None;
                    cx.invalidate();
                }
            }
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        crate::kept::write();
    }

    // (A display come or gone changes the room there is.)
    fn displays_changed(&mut self, cx: &mut Cx<Self>) {
        self.message(FrameMessage::Displays, cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // Held another way than it followed by (put in a tile at the size
        // it had, let go of): it follows again, asking for nothing while
        // it's held (a size it asked for before, left asked, said it was
        // resizing for good: QA's tile check, 2026-11-28).
        if self.fit.as_ref().is_some_and(|fit| fit.held != cx.held_state().held()) {
            cx.after(Duration::ZERO, FrameMessage::HoldLetGo);
        }
        // On another display than it fitted on (its room another): it fits
        // that one's (`frame_room`).
        if self.fit.as_ref().is_some_and(|fit| !fit.held && fit.need.is_some() && fit.room != frame_room(cx)) {
            cx.after(Duration::ZERO, FrameMessage::Displays);
        }
        let mut shown = self.shown(cx);
        if crate::chord::local()
            && let Some(panel) = crate::chord::inline(cx)
        {
            shown = shown.relative().child(panel);
        }
        // Over all of it: a control lit to say "here" (`spotlight`).
        match self.lit {
            Some((bounds, since)) => shown.relative().child(crate::spotlight::ring(bounds, since)),
            None => shown,
        }
    }
}

impl Frame {
    /// The window's ground, its keys, and what it shows.
    fn shown(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let mut root = div()
            .size_full()
            .track_focus(&self.focus)
            .on_bounds_changed(cx.msg(FrameMessage::Sized))
            // A press anywhere in the window puts away a menu open over it
            // (and a cut text's tip).
            .on_window_mouse_down(|e, cx| {
                crate::cut::left(cx, true);
                if crate::chord::local() {
                    crate::chord::cancel(cx);
                }
                crate::menu::press_in(e.position, cx)
            })
            // Text cut short: its whole in a tip (`cut`), at once with ⌘.
            // (Not while a button is held: a divider or a selection
            // dragged over cut text has no tip.) The window is sent the
            // moves across a cut text's edges (they're noted as it's
            // drawn) and every move while a button is held: no more.
            .on_drag_move(|e, cx| {
                if e.pressed_button.is_some() {
                    crate::cut::left(cx, false);
                } else {
                    crate::cut::moved(cx, e.position, crate::cut::command_held(&e.modifiers))
                }
            })
            .on_hover(|over, cx| {
                if !*over {
                    crate::cut::left(cx, false);
                }
            })
            .on_modifiers_changed(|e, cx| {
                let at = cx.mouse_position();
                crate::cut::modifiers(cx, at, crate::cut::command_held(&e.modifiers))
            })
            // A chord's menus said as it comes, before anything in the
            // window has it (`menu::chord_coming`).
            .capture_key_down(|e, cx| {
                if !e.is_held {
                    crate::tip::key_down(cx);
                }
                crate::menu::chord_coming(e, cx);
            })
            // The menu bar's keys, when nothing in the window took them
            // (a text field's ⌘C is its own).
            .on_key_down(|e, cx| {
                if let Some((choice, on_command)) = crate::menu::bar_shortcut(cx, &e.keystroke) {
                    if let crate::menu::TerminalShortcut::Command(command) = choice {
                        on_command(&command, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                // Undo and Redo (the profile's keys) where no menu has
                // them: the window's own view's `undo` and `redo`.
                let raw = olo_kit_base::keys::terminal_app();
                let extra_control = !raw && crate::keys::extra_control(cx, &e.keystroke) && crate::keys::combined_fallback(&e.keystroke);
                if let Some(redo) = crate::undo::pressed(&e.keystroke, extra_control) {
                    crate::menu::on_command(if redo { "redo" } else { "undo" }, cx);
                    cx.stop_propagation();
                    return;
                }
                // ⌘W and ⌘Q (the profile's Close and Quit) in a window
                // whose menus have neither (a dialog, an alert, a form):
                // closed as its tab's close button does, or the app quit,
                // the app's confirmations first, as BeOS's Alt+Q quits from
                // any of an app's windows. As its menus would match them,
                // by the profile (`known`): in a terminal app every window
                // gets the command key's chords with a Shift app_server
                // adds, and matched as a plain ⌘W neither did anything in
                // Rex's Edit Repository (Ben, 2026-11-23: "in a floating
                // window like the edit repository one i don't seem to be
                // able to press cmd+q or cmd+w but i can right click and
                // choose close").
                match crate::keys::window_leave(&e.keystroke, raw, extra_control) {
                    Some(crate::keys::Leave::Close) => {
                        cx.request_close();
                        cx.stop_propagation();
                    }
                    // (Only where the app can be quit from its menus:
                    // `menu::app_quits`.)
                    Some(crate::keys::Leave::Quit) if crate::menu::app_quits() => {
                        crate::menu::quit_from_shortcut();
                        cx.stop_propagation();
                    }
                    _ => {}
                }
                // ⌘, (the profile's `app.settings`) not taken by the bar:
                // the window's own bar's first enabled settings, none if it
                // has none enabled, and the app's only for a window with no
                // bar (`app_menu::settings_now`; an enabled item took it as
                // its own).
                if crate::keys::binding(&e.keystroke, crate::app_menu::SETTINGS, raw, extra_control)
                    && let Some(target) = crate::app_menu::settings_now(cx)
                {
                    crate::app_menu::open_settings(&target);
                    cx.stop_propagation();
                }
            })
            .font_family(style::UI_FONT)
            .text_size(px(style::PLAIN_SIZE))
            .line_height(olo_interface::relative(style::LINE_HEIGHT))
            .text_color(style::c(p.panel_text));
        if self.panel {
            root = root.bg(style::c(p.panel_background));
        }
        // Following what it shows: laid out at what it needs (its size
        // as designed at least), measured as it's laid out, and scrolled
        // past the screen's room.
        if let Some(fit) = &self.fit {
            let (down, across) = fit.scrolls;
            let viewport = (down || across).then(|| cx.viewport_size());
            let across_width = px(fit.narrowest.min(fit.design.0));
            let content_width = viewport.map(|v| if across { across_width } else { (v.width - px(crate::widgets::SCROLL_BAR)).max(px(0.0)) });
            cx.set_content_width(content_width);
            // (A flex item based at the designed height, its minimum what
            // its content needs: so as tall as the larger. One the person
            // or the app sizes: as the window, or what its content needs
            // if more.)
            // (Under a pinned bar, its room is the rest of the design's:
            // the bar is the Frame's then, and its height is added back to
            // what's measured, `Measured`, so counted in the basis too it
            // was counted twice: Neon's review, 2026-11-28.)
            let pinned = if self.bar_pinned { crate::menu::BAR_HEIGHT } else { 0.0 };
            let basis = if fit.fixed { (fit.design.1 - pinned).max(0.0) } else { 0.0 };
            let mut laid = div()
                .relative()
                .w_full()
                .flex_basis(px(basis))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .on_bounds_changed(cx.msg_with(|b: &Bounds<Pixels>| FrameMessage::Measured(f32::from(b.size.height))))
                .child(self.content.element());
            if !fit.fixed {
                laid = laid.flex_grow();
            }
            // (Scrolled, laid out as tall as the window at least: what
            // fills the window, a picture's or a list's box, keeps the
            // room it had rather than none. Quick Look sized past the
            // screen's room showed an empty body over a scroll bar.
            // Across, at its own width.)
            let content = if let Some(viewport) = viewport {
                // Leave room below the pinned menu bar and above the
                // horizontal bar if there is one.
                let tall = (viewport.height - px(pinned + if across { crate::widgets::SCROLL_BAR } else { 0.0 })).max(px(0.0));
                let inside = div().min_h(tall).flex().flex_col().child(laid);
                // A horizontal scroll keeps the content at its least width.
                let inside = if across { inside.w(across_width).flex_shrink_0() } else { inside.w_full() };
                #[cfg(feature = "lint")]
                crate::lint::note_frame_scroll(cx.window_id(), &self.scroll);
                crate::widgets::ScrollView::new(&self.scroll).border(false).vertical(down).horizontal(across).child(inside).into_element()
            } else {
                laid
            };
            // (The window's bar over what scrolls, pinned: `BarPinned`.)
            let bar = if self.bar_pinned { crate::menu::pinned_bar(cx) } else { None };
            return match bar {
                Some(bar) => root.flex().flex_col().child(bar).child(div().flex_1().min_h_0().flex().flex_col().child(content)),
                None => root.flex().flex_col().child(content),
            };
        }
        // Taller than the window (a short screen): laid out at its own
        // height all the same, and scrolled.
        let height = cx.viewport_size().height;
        match self.content_height {
            Some(h) if f32::from(height) + 0.5 < h => {
                let sized = div().w_full().h(px(h)).flex().flex_col().child(self.content.element());
                root.child(crate::widgets::ScrollView::new(&self.scroll).border(false).child(sized))
            }
            _ => root.child(self.content.element()),
        }
    }
}

/// A window's content needs `height` (None: just the window's): taller
/// than the window, the Frame lays it out at that height and scrolls it
/// (`WindowOptions::content_height`, changed as what it shows changes).
pub fn set_content_height(cx: &mut WindowCx, height: Option<f32>) {
    cx.send_root::<Frame>(FrameMessage::ContentHeight(height));
}

/// Reveal a message above the form without moving focus or scrolling
/// the individual editors and lists inside the window.
pub fn reveal_content_top(cx: &mut WindowCx) {
    cx.send_root::<Frame>(FrameMessage::ContentTop);
}

/// Update the design width of a fixed window that fits its content,
/// for example after a change of language. Give the same minimum width
/// as at opening, or None for a layout that needs its full width.
/// The frame still respects a tile or zoom. Other windows keep their size.
pub fn set_fitted_width(cx: &mut WindowCx, width: f32, minimum: Option<f32>) {
    let width = width.max(1.0);
    let narrowest = minimum.unwrap_or(width).clamp(1.0, width);
    cx.send_root::<Frame>(FrameMessage::FittedWidth { width, narrowest });
}

/// Show the top left of a new page in a fitted window. Scroll views
/// inside the page keep their own positions.
pub fn reset_frame_scroll(cx: &mut WindowCx) {
    cx.send_root::<Frame>(FrameMessage::ResetScroll);
}

/// Moves the window with the pointer, as if dragged by its tab, while the
/// button pressed in another of the app's windows is still held: a tab
/// torn off a strip, now a window (opened [`WindowOptions::under_pointer`]),
/// follows the pointer, and let go over another window's strip goes in
/// there. Once it has drawn (a window that isn't on screen yet can't be
/// moved).
pub fn begin_move(cx: &mut WindowCx) {
    cx.on_next_frame(|cx| cx.on_next_frame(|cx| cx.start_window_move()));
}

/// The app's id ("olo.deskcalc"), as [`run`] was given it.
pub fn app_id() -> &'static str {
    olo_interface::app_id()
}

/// Brings `window` forward if it's still open: whether it was (a window
/// an app keeps one of, asked for again or launched again).
pub fn raise<V: View>(window: Option<&WindowHandle<V>>) -> bool {
    match window {
        Some(window) if window.is_open() => {
            window.with(|cx| cx.activate_window());
            true
        }
        _ => false,
    }
}

/// Bring this copy of the app forward on a launch with no document.
/// Deskbar does the same, keeping bundled tabs together. On other
/// desktops, raise the app's chosen window. Use [`raise`] instead
/// when the caller picked a particular document.
pub fn raise_app<V: View>(fallback: &WindowHandle<V>) {
    let fallback = fallback.clone();
    let app = app_id();
    std::thread::spawn(move || {
        use olo_protocol::{Client, Reply, Request};

        if !app.is_empty()
            && let Ok(client) = Client::connect()
        {
            let mut client = client.answers_within(Duration::from_secs(2));
            if let Ok(Reply::Windows { windows }) = client.request(&Request::ListWindows) {
                let pid = std::process::id() as i32;
                let ids: Vec<_> = windows.into_iter().filter(|w| w.pid == Some(pid) && w.app_id == app).map(|w| w.id).collect();
                if !ids.is_empty() && matches!(client.request(&Request::ActivateAll { ids }), Ok(Reply::Ok)) {
                    return;
                }
            }
        }
        raise(Some(&fallback));
    });
}

/// A window the app keeps one of (its main window, History, a review):
/// `kept` brought forward, or, if it isn't open, one opened with
/// `options` showing what `build` makes and kept there.
pub fn open_or_raise<V: View>(kept: &mut Option<WindowHandle<V>>, options: WindowOptions, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) {
    if !raise(kept.as_ref()) {
        *kept = Some(open_window(options, build));
    }
}

/// Opens a window on a looper of its own, showing the view `build`
/// makes there (the view the window's handle reaches).
pub fn open_window<V: View>(options: WindowOptions, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    let (spec, frame) = framed(options, build);
    olo_interface::open_window(spec, frame).retyped()
}

/// Open a window on its own looper over a parent identified by
/// [`WindowCx::window_id`] or [`WindowHandle::id`]. Wait for the parent
/// to open first. If it has gone, the new window opens on its own.
/// With [`WindowOptions::closes_with_parent`] it closes when the parent
/// closes and stays closed if the parent has already gone.
pub fn open_window_over<V: View>(parent: WindowId, options: WindowOptions, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    let (spec, frame) = framed(options, build);
    olo_interface::open_window_over(parent, spec, frame).retyped()
}

/// Opens a window on this window's own looper, showing the view `build`
/// makes: one that belongs to this window and is told things by it at
/// once, and tells it (an alert, a panel of its own), where a window of
/// its own work gets a looper of its own ([`open_window`]). It closes
/// with this window.
pub fn open_window_here<V: View>(cx: &mut WindowCx, options: WindowOptions, build: impl FnOnce(&mut Cx<V>) -> V + 'static) -> Option<olo_interface::LocalWindow<V>> {
    let (spec, frame) = framed(options, build);
    cx.open_window_here(spec, frame).map(|window| window.retyped())
}

/// What a window is opened with: what the display thread is asked for,
/// and its frame round the view `build` makes.
fn framed<V: View, B: FnOnce(&mut Cx<V>) -> V>(mut options: WindowOptions, build: B) -> (WindowSpec, impl FnOnce(&mut Cx<Frame>) -> Frame + use<V, B>) {
    // The size it was last left at, held to what it may be now.
    if let Some(size) = options.keep_size.as_ref().and_then(|name| crate::kept::size(name)) {
        options.size = size;
    }
    let designed_height = options.size.1;
    let designed_width = options.spec().size.0;
    // (A fixed one's least width, before it's held to the room below.)
    let narrowest = options.min_size.map_or(designed_width, |m| m.0).min(designed_width);
    // (Not a layer's, a lock screen's or a full screen one's: the screen
    // or the app sizes those.)
    let fit_content = options.fit_content && options.layer.is_none() && options.lock_output.is_none() && !options.fullscreen;
    // (One that follows what it shows opens no taller than the screen;
    // a fixed one no wider than its room either, laid out at its own
    // width and scrolled across (`fitted`): it opened at its own, under
    // Deskbar, and was sized down only after.)
    if fit_content {
        options.size.1 = options.size.1.min(screen_room());
        if options.fixed {
            let room = screen_room_across().floor();
            options.size.0 = options.size.0.min(room);
            if let Some(min) = options.min_size.as_mut() {
                min.0 = min.0.min(room);
            }
        }
    }
    let spec = options.spec();
    let design = (designed_width, designed_height);
    let (panel, fixed, keep, content_height) = (options.panel, options.fixed, options.keep_size.clone(), options.content_height);
    let namespace = options.layer.as_ref().map(|l| l.namespace.clone());
    let private = options.private;
    let frame = move |cx: &mut Cx<Frame>| {
        if let Some(namespace) = &namespace {
            crate::agent::set_layer(cx, namespace);
        }
        // (Already in its first tag: kept so by what protects it later.)
        if private {
            crate::agent::mark_private(cx, true);
        }
        // (Its first showing can be held from now: its content may ask
        // as it's made.)
        let first = Arc::new(FirstShow { opened: Instant::now(), waiting: AtomicUsize::new(0), over: AtomicBool::new(!fit_content), frame: cx.messenger() });
        if fit_content {
            let id = cx.window_id();
            let looper = cx.looper();
            if looper.state::<FirstShows>().is_none() {
                looper.set_state(FirstShows::default());
            }
            if let Some(shows) = looper.state_mut::<FirstShows>() {
                shows.0.insert(id, first.clone());
            }
        }
        let content = cx.new_view(build);
        cx.set_main_view(&content);
        let focus = FocusHandle::new();
        // (The keyboard is the frame's until something in it takes it,
        // and again whenever nothing has it.)
        focus.focus_if_none(cx);
        Frame {
            content: content.into(),
            panel,
            focus,
            keep,
            content_height,
            scroll: ScrollHandle::new(),
            fit: fit_content.then(|| Fit { design, narrowest, fixed, need: None, laid_height: 0.0, asked: None, resizing: None, scrolls: (false, false), first, held: false, room: (0.0, 0.0) }),
            lit: None,
            bar_pinned: false,
            follow_due: false,
        }
    };
    (spec, frame)
}

/// What the app does with messages from other threads ([`proxy`]).
#[derive(Default)]
struct Messages {
    handler: Option<Box<dyn FnMut(Box<dyn Any + Send>, &mut AppCx)>>,
}

static PROXY: std::sync::OnceLock<Proxy> = std::sync::OnceLock::new();

/// Something any thread can send messages to the app with (a launch
/// forwarded by another copy, a worker's result); [`message_handler`]
/// takes them on the app's looper.
pub fn proxy() -> Proxy {
    PROXY.get().cloned().unwrap_or_else(|| Proxy::new(|_| {}))
}

/// Sets up what other threads send the app ([`proxy`]): each message is
/// taken on the app's looper and given to its [`message_handler`].
/// [`run`] calls it before the app's startup. The lint's program calls it
/// for a test that needs an app's message path
/// (`lint::program_that_ends`).
pub(crate) fn carry_messages(app: &mut AppCx) {
    let messenger = Messenger::new(app.looper().handle(), take_message);
    let _ = PROXY.set(Proxy::new(move |message| {
        messenger.send(message);
    }));
}

/// Gives the app `message`, on its looper.
fn take_message(looper: &mut Looper, message: Box<dyn Any + Send>) {
    // Deskbar's Quit, for the app's own quit path.
    if message.is::<crate::roster::QuitAsked>() {
        crate::roster::quit_asked(&mut AppCx::on(looper));
        return;
    }
    // A launch forwarded from another process is told the app
    // took it, or dropped unanswered (so that process opens a
    // copy of its own) if the app is ending or has nothing to
    // take it with, or the process gave up.
    let has_handler = looper.state::<Messages>().is_some_and(|m| m.handler.is_some());
    if let Some(launch) = message.downcast_ref::<olo_kit_base::instance::Launch>()
        && (olo_interface::is_quitting() || !has_handler || !takes_launches() || !launch.take())
    {
        return;
    }
    let Some(mut handler) = looper.state_mut::<Messages>().and_then(|m| m.handler.take()) else { return };
    handler(message, &mut AppCx::on(looper));
    if let Some(messages) = looper.state_mut::<Messages>()
        && messages.handler.is_none()
    {
        messages.handler = Some(handler);
    }
}

/// A messenger to the app's [`message_handler`]: what it is sent goes
/// there as the message `make` makes of it, on the app's `looper`. It
/// takes one place in the looper's queue, so the app hears it before
/// anything sent later. (A messenger that sends its message on through
/// [`proxy`] takes two, and what is sent between them comes first.)
pub fn app_messenger<M: Send + 'static, T: Any + Send>(looper: LooperHandle, make: impl Fn(M) -> T + Send + Sync + 'static) -> Messenger<M> {
    Messenger::new(looper, move |looper, message| take_message(looper, Box::new(make(message))))
}

/// Takes the messages sent through [`proxy`], on the app's looper.
pub fn message_handler(app: &mut AppCx, handler: impl FnMut(Box<dyn Any + Send>, &mut AppCx) + 'static) {
    let looper = app.looper();
    if looper.state::<Messages>().is_none() {
        looper.set_state(Messages::default());
    }
    if let Some(messages) = looper.state_mut::<Messages>() {
        messages.handler = Some(Box::new(handler));
    }
}

/// Keeps the app running after its last window closes. Deskbar’s optional
/// Background Applications widget lists it while it has no windows.
/// Choosing the app opens a window. Quit on its row asks the app to quit
/// ([`on_quit_requested`](crate::roster::on_quit_requested)).
/// A window waiting for a save or a reply calls [`WindowCx::defer_close`]
/// before returning false from `close_requested`. Otherwise false
/// cancels Quit. For a decision across windows, register the handler
/// above. A service that opens windows only when asked calls
/// [`background_app`] instead.
pub fn stay_resident() {
    olo_interface::stay_resident();
    crate::roster::listed();
}

/// Keeps a service running without listing it in Background Applications.
/// Windows the service opens still appear in Deskbar.
pub fn background_app() {
    crate::roster::set_background();
    olo_interface::stay_resident();
}

/// Called (on the app's looper) when a display came or went, as the
/// compositor told this app (`olo_interface::displays()` lists it
/// then). A window for a display the app is told of some other way
/// (app_server's `OutputsChanged`) may be asked for before that, and
/// refused: ask again from here.
pub fn on_displays_changed(f: impl Fn() + Send + Sync + 'static) {
    olo_interface::on_displays_changed(f)
}

/// How many arenas glibc's malloc keeps for a kit app's threads.
const ARENAS: libc::c_int = 4;

/// glibc's malloc gives each thread that allocates an arena of its own
/// (eight for each core, at most), and what a thread frees stays in its
/// arena: a kit app has a looper for each window, the display's thread
/// and its workers (18 to 29 threads), and rested 7 to 17 MB bigger for
/// it than with [`ARENAS`] between them (2026-11-11, release, resident:
/// Terminal with three tabs 153 → 136 MB, StyledEdit 103 → 96, Tracker
/// 99 → 91), its frames costing the same (Terminal's 329 → 342 µs,
/// StyledEdit's 925 → 907, within what two takes differ by). Two saved
/// no more on Terminal and its frames ran slower (415 µs): threads
/// waiting on each other's arena.
/// Not if the environment says how many (`MALLOC_ARENA_MAX`): to
/// measure another number without a build.
fn few_arenas() {
    #[cfg(target_env = "gnu")]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        // SAFETY: sets a number malloc reads as it makes an arena.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, ARENAS) };
    }
}

/// The program's log, as every Olo program writes it: to stderr, which
/// is the journal's (the session's stream, or the program's own where
/// it was started with stderr on /dev/null: `olo_crash::install`), where
/// Log Viewer reads it. Olo's own crates keep their info (what is rare
/// and worth knowing after), dependencies only their warnings; `RUST_LOG`
/// says otherwise. [`run`] does this; a program that logs before it runs
/// calls it first (Olo Rex Client set its own up, to stdout, which is
/// nowhere for a program Deskbar starts: nothing it logged was kept, and
/// what Keep It Going had done could not be read back, 2026-12-02). The
/// first call is the one that counts.
pub fn log_to_stderr() {
    // (Two libraries warn of what's ordinary: usvg of what it doesn't
    // draw, and the MP4 reader behind a video's sound of each table it
    // has no use for, "ignoring stss atom", at every video opened.)
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,usvg=error,symphonia_format_isomp4=error,olo=info"));
    // Colours only for a terminal: not in the journal's lines.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(ansi).with_writer(std::io::stderr).try_init();
}

/// A predicate an app can give: forwarded launches are taken only while
/// it says yes. No means the launch is not acknowledged (`Launch::take`
/// stays uncalled, so the launcher opens a copy of its own). Set once,
/// before the app listens for launches. (Mail no longer uses this: it
/// accepts launches while a Quit is pending and defers them on its app
/// looper.)
static LAUNCH_WHILE: std::sync::OnceLock<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> = std::sync::OnceLock::new();

/// Sets the predicate that says whether forwarded launches are taken now
/// (see [`LAUNCH_WHILE`]); a second call is ignored.
pub fn take_launches_while(f: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = LAUNCH_WHILE.set(std::sync::Arc::new(f));
}

fn takes_launches() -> bool {
    LAUNCH_WHILE.get().is_none_or(|f| f())
}

static BEFORE_CONNECTING: olo_sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = olo_sync::Mutex::new(None);

/// Has `f` run once [`run`] has made its changes to the environment, which
/// need the program to have one thread, and before it waits for app_server.
/// A service starts the thread here that has to answer meanwhile.
pub fn before_connecting(f: impl FnOnce() + Send + 'static) {
    *BEFORE_CONNECTING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

/// Runs the program as `app_id` ("olo.deskcalc"): its theme, its socket
/// for agents, and `build`, which opens its windows. It returns when the
/// program quits: when its last window closes, unless it's
/// [`stay_resident`].
pub fn run(app_id: &str, build: impl FnOnce(&mut AppCx)) {
    run_with_settings(app_id, move |app, _| build(app));
}

/// Like [`run`], with the settings the Kit received before opening
/// any windows. The snapshot can be missing if app_server was unavailable.
/// Use [`crate::settings::watch`] to follow later changes.
pub fn run_with_settings(app_id: &str, build: impl FnOnce(&mut AppCx, Option<olo_protocol::Settings>)) {
    // (A question, `--help`, never opens a window. Read as bytes: a first
    // argument that isn't UTF-8, a file's name, panicked in `args()`.)
    olo_kit_base::instance::no_window_for_a_question(app_id, std::env::args_os().nth(1).as_ref().and_then(|a| a.to_str()));
    few_arenas();
    // Olo's apps render with the GPU the compositor's primary is (the one
    // the computer started on, which the renderer takes first): a device
    // chosen for it (`ZED_DEVICE_ID`), as briefly Olo did and its
    // programs' children inherit, would have each frame copied between
    // GPUs.
    // SAFETY: the app's first act, before any thread is started.
    unsafe { std::env::remove_var("ZED_DEVICE_ID") };
    olo_kit_base::moving::claim();
    crate::upgrade::claim();
    // Claim the saved state last. This can start the reaper thread, so
    // the other claims must finish changing the environment first.
    olo_kit_base::restore::claim();
    // Olo's own crates keep their info (what is rare and worth knowing
    // after), dependencies only their warnings.
    // (Ready for a crash first: its report, and stderr to the journal
    // when it went nowhere; `main` has done it already, as every
    // program's should.)
    olo_crash::install();
    log_to_stderr();
    olo_kit_base::keys::set_app_id(app_id);
    let before = BEFORE_CONNECTING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(before) = before {
        before();
    }
    // (This waits for app_server too, for 3 s at most.)
    let settings = theme::init();
    // Other copies can take launches while this one serves the clipboard
    // or waits for the GPU. Save pending settings before either wait.
    olo_interface::on_looper_exit(|| {
        crate::roster::withdraw();
        olo_kit_base::instance::close();
        crate::kept::write();
        olo_kit_base::store::flush();
    });
    olo_interface::run(app_id, move |app| {
        crate::kept::start(olo_interface::has_compositor());
        crate::agent::init();
        crate::upgrade::init();
        carry_messages(app);
        build(app, settings)
    });
    // (Launches from now on start a copy of their own at once.) What the
    // app saved (`store::save`), and how its windows were left, is on
    // disk before it goes.
    olo_kit_base::instance::close();
    crate::kept::write();
    olo_kit_base::store::flush();
}

#[cfg(test)]
mod tests;
