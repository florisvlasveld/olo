//! What each window shows, for agents. Every view says what it is (its
//! role, its name, its value, where it is), and that is kept in the
//! window's tree: the tree agents read *is* the window's own, there
//! whether or not the window has drawn lately. The socket agents and
//! the command palette read apps through (`olo_kit_base::commands`)
//! answers from it: each window's looper is asked, and says what it has.
//! Its frame times too, and the menu commands the app takes.

use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_interface::{Bounds, Pixels, SharedString, WindowCx, px};
use olo_kit_base::commands::{self, FieldLabel, FrameMark, FrameTimes, InvocationResult, Menus, Query, UiNode, WindowReview, WindowTree};

pub use olo_interface::agent::Node;

/// What agents read in place of a secret's text, whether a person has it
/// shown or not: the same bullets for every secret, so not its length
/// either.
pub const MASKED: &str = "••••••••••";

/// How long a window's looper has to answer (one that's busy is left
/// out: an agent isn't kept waiting on it).
#[cfg(not(all(test, feature = "lint")))]
const WAIT: Duration = commands::WINDOW_WAIT;
#[cfg(not(all(test, feature = "lint")))]
const REVIEW_WAIT: Duration = commands::REVIEW_WAIT;

// A busy looper can miss the live socket deadline during a headless
// test. Wait for its answer unless the window hangs.
#[cfg(all(test, feature = "lint"))]
const WAIT: Duration = crate::lint::DRAWN_GUARD;
#[cfg(all(test, feature = "lint"))]
const REVIEW_WAIT: Duration = crate::lint::DRAWN_GUARD;

type ExtendTree = std::rc::Rc<dyn Fn(&mut WindowCx, TreeReply)>;

/// What the kit keeps with a window for agents.
#[derive(Default)]
struct Shown {
    /// A layer surface's namespace ("deskbar").
    layer: Option<String>,
    /// The file or folder the window shows.
    path: Option<PathBuf>,
    /// What it says of itself for an assistant, asked for when wanted
    /// ([`about_from`]).
    about: Option<std::rc::Rc<dyn Fn(&mut WindowCx) -> Option<String>>>,
    extend: Option<ExtendTree>,
    reply: Option<mpsc::Sender<CommandReply>>,
    activation: Option<String>,
}

enum CommandReply {
    Done(InvocationResult),
    Deferred(mpsc::Receiver<bool>),
}

/// Keep a window off the commands socket while it shows private data.
/// A popup shares its owner's flag. If opened while protected, it stays
/// protected until it closes, even if its owner changes documents.
#[derive(Default, Clone)]
pub(crate) struct Privacy {
    owner: std::rc::Rc<std::cell::Cell<bool>>,
    epoch: std::rc::Rc<std::cell::Cell<u64>>,
    inherited: bool,
    protected_views: std::rc::Rc<std::cell::Cell<usize>>,
    /// Listed private without being kept from agents ([`mark_private`],
    /// `WindowOptions::private`).
    marked: bool,
}

/// Keeps the window from agents while `protected`: the commands socket
/// answers nothing of what it shows (its tree, its title, its file). The
/// window is listed private meanwhile too (`WindowInfo::private`,
/// [`mark_private`]).
pub fn protect(cx: &mut WindowCx, protected: bool) {
    let privacy = cx.window_state::<Privacy>();
    if privacy.owner.replace(protected) != protected {
        privacy.epoch.set(privacy.epoch.get().wrapping_add(1));
    }
    list_private(cx);
}

/// Lists the window private while `private` (`WindowInfo::private`: a
/// program that keeps a record of what was worked on leaves it out),
/// agents still reading it as before: for a window the layout lint still
/// has to read (Passwords' own). [`protect`] lists a window private as
/// well, and `WindowOptions::private` from its first appearance.
pub fn mark_private(cx: &mut WindowCx, private: bool) {
    cx.window_state::<Privacy>().marked = private;
    list_private(cx);
}

/// The word `private` in the window's xdg-toplevel-tag while it is
/// protected or marked: put there before anything it shows from now on,
/// taken away only once a frame of what it shows next is on screen.
fn list_private(cx: &mut WindowCx) {
    let privacy = cx.window_state::<Privacy>();
    let private = privacy.marked || privacy.inherited || privacy.owner.get();
    let tag = cx.toplevel_tag();
    if tag.split_whitespace().any(|word| word == olo_protocol::PRIVATE_TAG) == private {
        return;
    }
    let words: Vec<&str> = tag.split_whitespace().filter(|word| *word != olo_protocol::PRIVATE_TAG).chain(private.then_some(olo_protocol::PRIVATE_TAG)).collect();
    let tag = words.join(" ");
    if private {
        cx.set_toplevel_tag_now(tag);
    } else {
        cx.set_toplevel_tag_after_frame(tag);
    }
}

/// A private child keeps its window off the commands socket while
/// mounted. Another child or the window can hold protection independently.
#[must_use]
pub struct PrivateView(Privacy);

pub fn private_view(cx: &mut WindowCx) -> PrivateView {
    let privacy = cx.window_state::<Privacy>();
    privacy.protected_views.set(privacy.protected_views.get() + 1);
    privacy.epoch.set(privacy.epoch.get().wrapping_add(1));
    PrivateView(privacy.clone())
}

impl Drop for PrivateView {
    fn drop(&mut self) {
        self.0.protected_views.set(self.0.protected_views.get() - 1);
    }
}

fn protected(cx: &mut WindowCx) -> bool {
    let privacy = cx.window_state::<Privacy>();
    privacy.inherited || privacy.owner.get() || privacy.protected_views.get() != 0
}

pub(crate) fn popup_privacy(cx: &mut WindowCx) -> Privacy {
    let mut privacy = cx.window_state::<Privacy>().clone();
    privacy.inherited |= privacy.owner.get() || privacy.protected_views.get() != 0;
    privacy
}

/// Says a part of a drawing is something (a key of a drawn keypad), for
/// agents: kept with the drawing.
pub fn record(g: &mut olo_interface::Painter, node: Node) {
    g.agent(node);
}

/// The window is a layer surface, `namespace` ("deskbar"): agents and
/// app_server's hints tell it from windows by it.
pub(crate) fn set_layer(cx: &mut WindowCx, namespace: &str) {
    cx.window_state::<Shown>().layer = Some(namespace.to_owned());
}

/// Say which file or folder the window shows now: a document once saved
/// or opened, None when it has none. app_server asks (`{"path":ID}`) for
/// its tab's menu (Open in Tracker).
pub fn set_path(cx: &mut WindowCx, path: Option<PathBuf>) {
    cx.window_state::<Shown>().path = path;
}

/// What the window says of itself for an assistant asked a question
/// from it (the palette's /ask with this window in front:
/// `{"about":ID}`, `olo_kit_base::commands::about`): `about` is asked each
/// time, and answers a few plain lines of what the person is in the
/// middle of here, as things are then (Terminal: the shell, its folder,
/// what's running, what's selected), or None. Said once for a window
/// ([`has_about`]), not at every body. Only what the person would expect
/// a question asked from this window to carry: never what's merely on
/// screen.
pub fn about_from(cx: &mut WindowCx, about: impl Fn(&mut WindowCx) -> Option<String> + 'static) {
    cx.window_state::<Shown>().about = Some(std::rc::Rc::new(about));
}

/// Whether the window says anything of itself ([`about_from`]).
pub fn has_about(cx: &mut WindowCx) -> bool {
    cx.window_state::<Shown>().about.is_some()
}

/// Supply extra nodes from an embedded document on request. The owner
/// can ask a worker for the nodes and finish on a later looper turn.
/// The socket has a deadline. Dropping the reply omits this window.
pub fn tree_from(cx: &mut WindowCx, extend: impl Fn(&mut WindowCx, TreeReply) + 'static) {
    cx.window_state::<Shown>().extend = Some(std::rc::Rc::new(extend));
}

// app_server lists popups newest first. A menu keeps its owner active,
// so put the menu ahead of the owner. Window IDs keep ties stable even
// when an embedded document answers on a later turn.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TreeOrder {
    Menu(std::cmp::Reverse<olo_interface::WindowId>),
    Active(olo_interface::WindowId),
    Other(olo_interface::WindowId),
}

pub struct TreeReply {
    tree: WindowTree,
    order: TreeOrder,
    send: mpsc::Sender<(TreeOrder, WindowTree)>,
    privacy: Privacy,
    epoch: u64,
}

impl TreeReply {
    pub fn nodes(&mut self) -> &mut Vec<UiNode> {
        &mut self.tree.nodes
    }

    /// Discard an answer if the owner showed private data in the meantime.
    pub fn finish(mut self, cx: &mut WindowCx) {
        if !protected(cx) && std::rc::Rc::ptr_eq(&cx.window_state::<Privacy>().owner, &self.privacy.owner) && self.epoch == self.privacy.epoch.get() {
            for node in &mut self.tree.nodes {
                if node.role == "PasswordInput" {
                    node.value = None;
                    node.detail = None;
                    node.options.clear();
                }
            }
            let _ = self.send.send((self.order, self.tree));
        }
    }
}

/// Read the window's native controls after drawing. A protected window
/// returns an empty tree. The owner can attach a document separately.
pub fn tree(cx: &mut WindowCx) -> WindowTree {
    if protected(cx) {
        return WindowTree::default();
    }
    let size = cx.viewport_size();
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    let title = cx.window_title().to_string();
    // A resize can reach the looper while the new frame is still held.
    // Agents can read the controls, but their new positions aren't on screen yet.
    let held = cx.commit_is_held();
    let mut nodes = vec![UiNode { id: 1, role: "Window".into(), name: Some(title.clone()), width: w, height: h, enabled: true, ..Default::default() }];
    // Text cut short to fit is read whole: a node named by what shows of
    // it ("Quarterly rep…") has its whole name, and one no node names is
    // a label of its own.
    let mut cuts: Vec<(Bounds<Pixels>, SharedString, bool)> = cx.agent_cut_texts().into_iter().map(|(b, full)| (b, full, false)).collect();
    for (i, n) in cx.agent_nodes().into_iter().enumerate() {
        let text = |s: &Option<SharedString>| s.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        // What shows of it: its bounds in what clips it (a scroll view's,
        // which stays).
        let at = n.bounds;
        let shown = n.clip.map_or(at, |c| at.intersect(&c));
        let offscreen = held || (!n.bounds.is_empty() && !shown.has_device_pixels(cx.scale_factor()));
        let b = if offscreen { at } else { shown };
        // A clipped password must not come back as a separate full label.
        let password = n.role == "PasswordInput";
        let name = if password {
            for (_, _, named) in cuts.iter_mut().filter(|(b, ..)| b.intersects(&at)) {
                *named = true;
            }
            text(&n.name)
        } else {
            whole_name(text(&n.name), at, &mut cuts)
        };
        nodes.push(UiNode {
            id: i as u64 + 2,
            parent: Some(1),
            role: n.role.into(),
            name,
            // Keep spaces and final line breaks when a client checks its
            // edit. An empty input has a value even after the last deletion.
            value: match n.role {
                "PasswordInput" => None,
                "TextInput" | "MultilineTextInput" => n.value.as_ref().map(ToString::to_string),
                "Cell" => n.value.as_ref().filter(|v| !v.is_empty()).map(ToString::to_string),
                _ => text(&n.value),
            },
            detail: if password { None } else { text(&n.detail) },
            x: f32::from(b.origin.x),
            y: f32::from(b.origin.y),
            // A column already clipped to zero can lie beyond the
            // window's clip. Intersecting it again leaves a negative span.
            width: f32::from(b.size.width).max(0.0),
            height: f32::from(b.size.height).max(0.0),
            offscreen,
            enabled: n.enabled,
            clickable: n.clickable,
            focused: n.focused,
            checked: n.checked,
            selected: n.selected,
            row: n.row,
            rows: n.rows,
            busy: n.busy,
            minimized: n.minimized,
            ..Default::default()
        });
    }
    for (b, full, _) in cuts.into_iter().filter(|(.., named)| !named) {
        let id = nodes.len() as u64 + 1;
        nodes.push(UiNode {
            id,
            parent: Some(1),
            role: "Label".into(),
            name: Some(full.trim().to_string()),
            x: f32::from(b.origin.x),
            y: f32::from(b.origin.y),
            width: f32::from(b.size.width),
            height: f32::from(b.size.height),
            offscreen: held,
            enabled: true,
            ..Default::default()
        });
    }
    let active = cx.is_window_active();
    let surface = cx.surface_id();
    let shown = cx.window_state::<Shown>();
    WindowTree { title, width: w as u32, height: h as u32, active, nodes, layer: shown.layer.clone(), surface, path: shown.path.clone(), ..Default::default() }
}

/// A node's name, whole where it's a text cut short (`cuts`, each marked
/// once some node names it): "Quarterly rep…" over a cut of "Quarterly
/// report.pdf" is "Quarterly report.pdf".
fn whole_name(name: Option<String>, at: Bounds<Pixels>, cuts: &mut [(Bounds<Pixels>, SharedString, bool)]) -> Option<String> {
    let mut name = name;
    for (_, full, named) in cuts.iter_mut().filter(|(b, ..)| b.intersects(&at)) {
        match &name {
            Some(s) if s == full.trim() => *named = true,
            Some(s) if s.strip_suffix('…').is_some_and(|head| full.starts_with(head.trim_end())) => {
                name = Some(full.trim().to_string());
                *named = true;
            }
            _ => {}
        }
    }
    name
}

/// Every window's tree. (Each looper shows what changed first, so the
/// tree is the window as it would be drawn now.)
fn trees() -> Vec<WindowTree> {
    trees_within(WAIT)
}

fn trees_within(wait: Duration) -> Vec<WindowTree> {
    let mut replies = olo_interface::ask_windows_with(wait, |cx, reply| {
        cx.flush_then(move |cx| {
            if !protected(cx) {
                let tree = tree(cx);
                let id = cx.window_id();
                let order = if cx.window_state::<crate::review::NotReviewed>().0 {
                    TreeOrder::Menu(std::cmp::Reverse(id))
                } else if tree.active {
                    TreeOrder::Active(id)
                } else {
                    TreeOrder::Other(id)
                };
                if !cx.commit_is_held()
                    && let Some(extend) = cx.window_state::<Shown>().extend.clone()
                {
                    let privacy = cx.window_state::<Privacy>().clone();
                    extend(cx, TreeReply { tree, order, send: reply, epoch: privacy.epoch.get(), privacy });
                } else {
                    let _ = reply.send((order, tree));
                }
            }
        });
    });
    replies.sort_unstable_by_key(|(order, _)| *order);
    replies.into_iter().map(|(_, tree)| tree).collect()
}

fn field_labels(surface: u32) -> Option<Vec<FieldLabel>> {
    olo_interface::ask_windows_with(WAIT, move |cx, reply| {
        if cx.surface_id() == Some(surface) {
            cx.flush_then(move |cx| {
                if protected(cx) || !cx.is_window_active() || cx.surface_id() != Some(surface) {
                    return;
                }
                let viewport = Bounds { origin: olo_interface::point(px(0.), px(0.)), size: cx.viewport_size() };
                let fields = cx
                    .agent_nodes()
                    .into_iter()
                    .filter_map(|n| {
                        let shown = n.clip.map_or(n.bounds, |clip| n.bounds.intersect(&clip)).intersect(&viewport);
                        (n.enabled && matches!(n.role, "TextInput" | "PasswordInput" | "MultilineTextInput") && shown.has_device_pixels(cx.scale_factor())).then(|| FieldLabel {
                            role: n.role.into(),
                            name: n.name.map(|name| name.trim().to_owned()),
                            focused: n.focused,
                        })
                    })
                    .collect();
                let _ = reply.send(fields);
            });
        }
    })
    .into_iter()
    .next()
}

fn frames() -> Vec<FrameTimes> {
    // (Through each window's looper, so how long the answer takes is how
    // long the app would keep a person waiting.)
    let titles = olo_interface::ask_windows(WAIT, |cx| (!protected(cx)).then(|| (cx.window_id(), cx.window_title().to_string())));
    olo_interface::take_frame_stats()
        .into_iter()
        .map(|w| {
            let title = titles.iter().find(|(id, _)| *id == w.id).map(|(_, t)| t.clone()).unwrap_or_default();
            let adapter = w.gpu.map(|g| format!("{} ({})", g.device_name, g.driver_name)).unwrap_or_default();
            let stats = w.stats;
            let marks = stats
                .marks
                .iter()
                .zip(stats.scrolls.iter().map(Some).chain(std::iter::repeat(None)))
                .map(|(&(at_us, ui_us, us), scrolls)| FrameMark { at_us, us, ui_us, submit_us: us.saturating_sub(ui_us), scrolls: scrolls.cloned().unwrap_or_default(), ..Default::default() })
                .collect();
            FrameTimes { title, frames: stats.frames, slowest_us: stats.slowest_us, total_us: stats.total_us, adapter, marks }
        })
        .collect()
}

/// The layout review of each window (each asked on its own looper), and
/// of each menu showing where `menus` says, marked `menu`. A menu isn't
/// a window's layout (`NotReviewed`): the plain review leaves it out, as
/// a menu open while a window's layout was looked at was taken for one
/// of the app's windows (50a5733a3, 2026-11-11); asked for
/// (`{"review_menus":true}`), it is reviewed as any view is, by the same
/// checks but a window's inset from its edges, for the layout lint's look
/// at what a tab whose click opens a menu offers (Telegram's More).
pub(crate) fn reviews(menus: bool) -> Vec<WindowReview> {
    let dark = crate::theme::palette().mode != olo_theme::ThemeMode::Light;
    olo_interface::ask_windows_with(REVIEW_WAIT, move |cx, reply| {
        let menu = cx.window_state::<crate::review::NotReviewed>().0;
        if protected(cx) || (menu && !menus) {
            return;
        }
        crate::review::when_drawn(cx, move |cx, mut parts| {
            if protected(cx) {
                return;
            }
            let mut review = crate::review::review_parts(cx, dark, &mut parts).0;
            // (A menu is a list along its window's edges, which sets its own insets (its pad,
            // `menu.rs`), as the window-edge check leaves a list's be: Telegram's More, its
            // first row 10 points under its top, was "inset it" at every scale, 2026-12-09.)
            if menu {
                review.findings.retain(|f| f.kind != "window-edge");
            }
            let _ = reply.send(WindowReview { menu, ..review });
        });
    })
}

/// Answers a question from the socket (on its thread: each window is
/// asked on its own looper, and none is waited on for long).
fn answer(query: Query) {
    match query {
        Query::Tree(reply) => {
            let _ = reply.send(trees());
        }
        Query::TreeAfterInput(reply) => {
            let guard = commands::INPUT_TREE_HANG_GUARD;
            let deadline = Instant::now() + guard;
            let answer = olo_interface::wait_for_display_input(guard).then(|| trees_within(deadline.saturating_duration_since(Instant::now())));
            let _ = reply.send(answer);
        }
        Query::WindowPicture(surface, reply) => {
            let _ = reply.send(olo_interface::wait_for_surface_picture(surface, WAIT, Duration::from_millis(400)));
        }
        Query::FieldLabels(surface, reply) => {
            let _ = reply.send(field_labels(surface));
        }
        // app_server's keyboard hints: the windows it names by surface,
        // what can be picked in each.
        Query::Hints(ids, reply) => {
            let _ = reply.send(trees().into_iter().filter(|t| t.surface.is_some_and(|s| ids.contains(&s))).map(|t| t.pickable()).collect());
        }
        Query::Frames(reply) => {
            let _ = reply.send(frames());
        }
        Query::Review(reply) => {
            let _ = reply.send(reviews(false));
        }
        Query::ReviewMenus(reply) => {
            let _ = reply.send(reviews(true));
        }
        Query::About(surface, reply) => {
            let found = olo_interface::ask_windows(WAIT, move |cx| {
                (cx.surface_id() == Some(surface) && !protected(cx)).then(|| {
                    let about = cx.window_state::<Shown>().about.clone();
                    about.and_then(|f| f(cx))
                })
            });
            let _ = reply.send(found.into_iter().flatten().next());
        }
        Query::Path(surface, reply) => {
            let found = olo_interface::ask_windows(WAIT, move |cx| (cx.surface_id() == Some(surface) && !protected(cx)).then(|| cx.window_state::<Shown>().path.clone())).into_iter().next().flatten();
            let _ = reply.send(found);
        }
        // The menus of the window with the keyboard (else the first that
        // has any), or of the one app_server names.
        Query::Menus(reply) => {
            let _ = reply.send(menus(None));
        }
        Query::MenusIn(surface, reply) => {
            let _ = reply.send(menus(Some(surface)));
        }
        Query::Invoke(command, reply) => {
            if let Some(result) = invoke(command, None, None) {
                let _ = reply.send(result);
            }
        }
        Query::InvokeIn(ask, reply) => {
            if let Some(result) = invoke(ask.command, Some(ask.surface), ask.activation) {
                let _ = reply.send(result);
            }
        }
        // A test of a driver reset (debug builds only): the device is
        // marked lost.
        Query::LoseGpu(reply) => {
            let lose = cfg!(debug_assertions);
            if lose {
                olo_interface::lose_gpu_device();
            }
            let _ = reply.send(lose);
        }
        // app_server says one of the app's windows, being moved, is over
        // another of its windows, or was let go there: the strip there
        // marks the place, or takes its tabs.
        Query::WindowOver(at) => crate::widgets::strip::window_over(at.onto, olo_interface::point(olo_interface::px(at.x as f32), olo_interface::px(at.y as f32))),
        Query::WindowDropped(at) => {
            let point = olo_interface::point(olo_interface::px(at.x as f32), olo_interface::px(at.y as f32));
            match at.onto {
                Some(onto) => crate::widgets::strip::window_dropped(at.window, onto, point),
                None => crate::widgets::strip::window_over(None, point),
            }
        }
        // app_server's keyboard hints picked a text field, a slider or a
        // scroll bar (a click would change it): it gets the keyboard. A
        // tree's ids are its window's: by surface, else the window with
        // the keyboard.
        Query::Focus(node, reply) => {
            let mut windows = olo_interface::ask_windows(WAIT, |cx| Some((cx.is_window_active(), cx.window_id())));
            windows.sort_by_key(|(active, _)| !*active);
            let taken = windows.first().copied().is_some_and(|(_, id)| olo_interface::ask_windows(WAIT, move |cx| (cx.window_id() == id).then(|| focus_node(cx, node))).into_iter().any(|t| t));
            let _ = reply.send(taken);
        }
        Query::FocusIn(ask, reply) => {
            let taken = olo_interface::ask_windows(WAIT, move |cx| (cx.surface_id() == Some(ask.surface)).then(|| focus_node(cx, ask.node)));
            let _ = reply.send(taken.into_iter().any(|t| t));
        }
        Query::Move(to, reply) => crate::upgrade::move_to(to, reply),
    }
}

/// Gives the keyboard to the widget with tree id `node` ([`tree`]: 1 is
/// the window, its agent nodes follow from 2; labels after those take
/// no keyboard). Whether anything took it.
fn focus_node(cx: &mut WindowCx, node: u64) -> bool {
    // A press can change what this index names. Decline a held request
    // instead of applying it later to a different field.
    node >= 2 && !protected(cx) && cx.flush_now() && !protected(cx) && cx.focus_agent_node((node - 2) as usize)
}

/// A window's menus, flattened for the command palette: the window
/// app_server names by its surface, else the one with the keyboard, else
/// the first that has any.
fn menus(surface: Option<u32>) -> Menus {
    let app_id = olo_interface::app_id().to_owned();
    let mut found = olo_interface::ask_windows(WAIT, move |cx| {
        if surface.is_some_and(|s| cx.surface_id() != Some(s)) {
            return None;
        }
        if protected(cx) {
            return Some((cx.is_window_active(), Vec::new()));
        }
        let menus = crate::menu::window_menus(cx);
        // A dynamic menu can switch the window to a private document.
        if protected(cx) {
            return Some((cx.is_window_active(), Vec::new()));
        }
        (!menus.is_empty()).then(|| (cx.is_window_active(), menus))
    });
    found.sort_by_key(|(active, _)| !*active);
    let entries = found.into_iter().next().map(|(_, menus)| menus.iter().flat_map(|menu| menu.entries(&app_id).entries).collect()).unwrap_or_default();
    Menus { app_id, entries, quit_shortcut: Some(crate::menu::app_quits()) }
}

/// Which window takes a menu command, of the windows that answered
/// (whether each has the keyboard, it, its surface): the one with
/// `surface` alone where one is named (`invoke_in`: never another of
/// the app's windows, the one in front least of all); else the one with
/// the keyboard, else the first.
fn taker<W>(mut windows: Vec<(bool, W, Option<u32>)>, surface: Option<u32>) -> Option<W> {
    if let Some(surface) = surface {
        return windows.into_iter().find(|(.., s)| *s == Some(surface)).map(|(_, w, _)| w);
    }
    windows.sort_by_key(|(active, ..)| !*active);
    windows.into_iter().next().map(|(_, w, _)| w)
}

/// Gives `command` to the window that takes it ([`taker`]).
fn invoke(command: String, surface: Option<u32>, activation: Option<String>) -> Option<InvocationResult> {
    // Skip menu popups (`NotReviewed`): a popup is active while open, so
    // targeting it instead of its owner attaches any opened alert/dialog to
    // the popup, which then closes the alert when the popup dismisses.
    let windows = olo_interface::ask_windows(WAIT, |cx| (!cx.window_state::<crate::review::NotReviewed>().0).then(|| (cx.is_window_active(), cx.window_id(), cx.surface_id())));
    let Some(id) = taker(windows, surface) else { return Some(InvocationResult::Handled(false)) };
    let page = commands::page_key(&command).is_some();
    let wait = if page { commands::PAGE_ACTION_WAIT } else { WAIT };
    let deadline = Instant::now() + wait;
    let replies = olo_interface::ask_windows_with(wait, move |cx, reply| {
        if cx.window_id() != id {
            return;
        }
        let blocked = |cx: &mut WindowCx| protected(cx) || (page && Instant::now() >= deadline);
        let declined = CommandReply::Done(InvocationResult::Handled(false));
        if blocked(cx) {
            let _ = reply.send(declined);
            return;
        }
        let refusal = crate::menu::invocation_refusal(cx, &command);
        if blocked(cx) {
            let _ = reply.send(declined);
            return;
        }
        if let Some(refusal) = refusal {
            let _ = reply.send(CommandReply::Done(refusal));
            return;
        }
        let shown = cx.window_state::<Shown>();
        shown.reply = Some(reply);
        // Only a single Wayland string fits here. Keep the token local
        // to this command, including when the app defers its reply.
        shown.activation = activation.as_ref().filter(|t| !t.is_empty() && t.len() <= 4096 && !t.contains('\0')).cloned();
        INVOKING.with(|i| i.set(true));
        // The kit runs commands such as About and Keyboard Shortcuts.
        let taken = crate::app_menu::run(&command, cx) || cx.command(&command);
        INVOKING.with(|i| i.set(false));
        cx.window_state::<Shown>().activation = None;
        if let Some(reply) = cx.window_state::<Shown>().reply.take() {
            let _ = reply.send(CommandReply::Done(InvocationResult::Handled(taken)));
        }
    });
    match replies.into_iter().next()? {
        CommandReply::Done(result) => Some(result),
        CommandReply::Deferred(reply) => reply.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok().map(InvocationResult::Handled),
    }
}

thread_local! {
    /// The command this looper is running came through the commands
    /// socket ([`invoking`]).
    static INVOKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the menu command being run now (`View::command`, on this
/// looper) was asked for through the commands socket (an agent's
/// `invoke`, the command palette), not chosen by a hand on this display
/// (a click, a key). For the few commands a program must not give itself:
/// Terminal's Auto Approve, which answers its agent's questions for it,
/// asks the person first when it's turned on this way.
pub fn invoking() -> bool {
    INVOKING.with(|i| i.get())
}

/// Take the menu's activation once, while handling the command. The
/// compositor decides whether it may focus a window. It never confers
/// permission to act on a person's behalf.
pub fn take_invocation_activation(cx: &mut WindowCx) -> Option<String> {
    cx.window_state::<Shown>().activation.take()
}

/// Take responsibility for the result of this socket command. Return the
/// worker's answer through this sender before the caller's timeout. A
/// dropped sender leaves a page action unconfirmed. The looper never waits.
pub fn defer_invocation(cx: &mut WindowCx) -> Option<std::sync::mpsc::Sender<bool>> {
    let reply = cx.window_state::<Shown>().reply.take()?;
    let (send, receive) = mpsc::channel();
    let _ = reply.send(CommandReply::Deferred(receive));
    Some(send)
}

/// Starts answering on the app's socket.
pub(crate) fn init() {
    // (Kept for as long as the program runs: dropping it removes the
    // socket.)
    if let Some(listening) = commands::listen(answer) {
        std::mem::forget(listening);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_interface::{point, size};

    #[test]
    fn the_agent_tree_and_tips_follow_each_whole_pixel_of_a_scroll() {
        use crate::{Cx, Element, InteractiveElement as _, ParentElement as _, ScrollHandle, Styled as _, View, WindowOptions, canvas, div, lint};

        struct Cards {
            list: ScrollHandle,
            send: mpsc::Sender<&'static str>,
            disabled: bool,
            origin: f32,
            leading: f32,
            horizontal: bool,
        }
        impl View for Cards {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let first = canvas(|g, bounds| g.note_cut("First card".into(), bounds)).size_full();
                let row = |name: &'static str| {
                    let clicked = self.send.clone();
                    div().id(name).agent("Button", name).w(px(32.)).h(px(32.)).flex_shrink_0().on_click(move |_, _| {
                        let _ = clicked.send(name);
                    })
                };
                let list = div().flex().w(px(32.)).h(px(32.)).track_scroll(&self.list);
                let list = if self.horizontal { list.flex_row().overflow_x_scroll().left(px(self.origin)) } else { list.flex_col().overflow_y_scroll().top(px(self.origin)) };
                let spacer = div().w(px(self.leading)).h(px(self.leading)).flex_shrink_0();
                let list = list.absolute().agent("List", "Deck").child(spacer).child(row("First").child(first)).child(row("Second").disabled(self.disabled));
                div().size_full().relative().child(list)
            }
        }

        let _lint = lint::Lint::new();
        for horizontal in [false, true] {
            let (send, clicked) = mpsc::channel();
            let window = crate::open_window(WindowOptions::new("Cards", 320., 160.), move |_| Cards { list: ScrollHandle::new(), send, disabled: false, origin: 0., leading: 0., horizontal });
            let click = |at| {
                let target = if horizontal { point(px(at), px(8.)) } else { point(px(8.), px(at)) };
                for down in [true, false] {
                    lint::drawn(&window, move |cx| cx.headless_button(target, crate::MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
                }
                lint::drawn(&window, |_| ());
                clicked.try_iter().collect::<Vec<_>>()
            };
            let mut errors = Vec::new();
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                lint::until_drawn(&window, "the new card scale", move |_, cx| cx.scale_factor() == scale);
                // At 1.5×, adding 58 physical pixels and 32 points differs from
                // converting their total back to points. The last card owns the edge.
                for (leading, left, visible, disabled) in [(0., 0.25, 0., false), (0., 0.75, 1., false), (0., 0., 0., false), (0., 0., 0., true), (58., 0., 0., false), (58., 0., 0., true)] {
                    window.update(move |cards, cx| {
                        cards.leading = leading / scale;
                        cards.origin = if left == 0. && leading == 0. { 8. / scale } else { 0. };
                        cards.disabled = disabled;
                        cx.invalidate();
                    });
                    lint::drawn(&window, |_| ());
                    window.update(move |cards, cx| {
                        let offset = px(-32. + (left - leading) / scale);
                        cards.list.set_offset(cx, if horizontal { point(offset, px(0.)) } else { point(px(0.), offset) });
                        cx.invalidate();
                    });
                    let (nodes, cut) = lint::drawn(&window, |cx| (tree(cx).nodes, cx.agent_cut_texts()));
                    let card = |name| nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
                    let first = card("First");
                    let second = card("Second");
                    let list = card("Deck");
                    let origin = if horizontal { list.x } else { list.y };
                    let extent = |node: &UiNode| if horizontal { node.width } else { node.height };
                    // Click between the raw edge and the one shown on screen.
                    let at = origin + (left + visible) / (2. * scale);
                    let expected: &[&str] = if disabled {
                        &[]
                    } else if visible == 0. {
                        &["Second"]
                    } else {
                        &["First"]
                    };
                    let hits = click(at);
                    let tip = cut.iter().any(|(_, label)| label.as_ref() == "First card");
                    if hits != expected || first.offscreen != (visible == 0.) || tip != (visible > 0.) {
                        errors.push(format!(
                            "{left}px after {leading}px at {scale}×, horizontal {horizontal}, disabled {disabled}, clicks {hits:?}, offscreen {}, extent {}, tip {tip}",
                            first.offscreen,
                            extent(first)
                        ));
                    }
                    if !first.offscreen {
                        assert!((extent(first) * scale - visible).abs() < 0.01);
                    }
                    assert!((extent(second) * scale - (32. * scale - visible)).abs() < 0.01, "{second:?}");
                }
            }
            window.close();
            assert!(errors.is_empty(), "{errors:#?}");
        }
    }

    #[test]
    fn decorative_elements_leave_drawing_and_layout_review_intact() {
        use crate::{
            Child, Cx, Element, InteractiveElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, lint,
            widgets::{StringView, TextField, text_field},
        };

        const LABEL: &str = "Recording in the north studio";
        struct Mixer {
            field: Child<TextField>,
            decorative: bool,
        }
        impl View for Mixer {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let mut row = div().flex().w(px(96.)).agent("Group", "Details").child(StringView::new(LABEL).cut(true));
                let mut field = self.field.element();
                if self.decorative {
                    row = row.agent_hidden();
                    field = field.agent_hidden();
                }
                div().size_full().flex().flex_col().child(row).child(div().h(px(32.)).child(field))
            }
        }

        let _lint = lint::Lint::new();
        let window = crate::open_window(WindowOptions::new("Mixer", 320., 160.), |cx| Mixer { field: text_field(cx, |field| field.name("Track")), decorative: false });
        for decorative in [false, true, false] {
            window.update(move |mixer, cx| {
                mixer.decorative = decorative;
                mixer.field.update(cx, |field, cx| field.set_text(if decorative { "Piano" } else { "Cello" }, cx));
                cx.invalidate();
            });
            lint::drawn(&window, move |cx| {
                let (controls, ancestry) = cx.review_controls();
                assert_eq!(controls.len(), ancestry.len());
                assert!(cx.cut_texts().iter().any(|(_, text)| text.as_ref() == LABEL));
                let exposed = tree(cx).nodes;
                for name in ["Details", LABEL, "Track"] {
                    assert!(controls.iter().any(|n| n.name.as_ref().is_some_and(|text| text.as_ref() == name)), "{name}");
                    assert_eq!(exposed.iter().any(|n| n.name.as_deref() == Some(name)), !decorative, "{name}");
                }
            });
        }
        window.close();
    }

    #[test]
    fn a_keyed_row_keeps_its_visibility_when_the_child_view_refreshes() {
        use crate::{
            Child, Cx, Element, InteractiveElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, lint,
            widgets::{TextField, text_field},
        };
        use std::rc::Rc;

        struct Mixer {
            field: Rc<Child<TextField>>,
            decorative: bool,
            nested: bool,
        }
        impl View for Mixer {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let field = self.field.clone();
                let decorative = self.decorative;
                let nested = self.nested;
                olo_interface::uniform_rows(2, px(32.), move |range| {
                    range
                        .map(|i| {
                            let row = || if decorative { field.element().agent_hidden() } else { field.element() };
                            match (nested, i) {
                                (true, 0) => div().id(i).child(row()),
                                (false, 1) => row().id(i),
                                _ => div().id(i),
                            }
                        })
                        .collect()
                })
                .row_key_by::<Mixer>(|m, _| m.decorative as u64 + 2 * m.nested as u64)
                .w_full()
            }
        }

        let _lint = lint::Lint::new();
        let window = crate::open_window(WindowOptions::new("Mixer", 320., 160.), |cx| Mixer { field: Rc::new(text_field(cx, |field| field.name("Track"))), decorative: false, nested: false });
        for (decorative, nested) in [(false, false), (true, false), (false, false), (true, true), (false, false)] {
            window.update(move |mixer, cx| {
                mixer.decorative = decorative;
                mixer.nested = nested;
                cx.invalidate();
            });
            lint::drawn(&window, |_| ());
            window.update(move |mixer, cx| {
                mixer.field.update(cx, |field, cx| field.set_text(if decorative { "Piano" } else { "Cello" }, cx));
            });
            lint::drawn(&window, move |cx| {
                assert!(cx.review_controls().0.iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "Track")));
                assert_eq!(tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Track")), !decorative);
            });
        }
        window.close();
    }

    #[test]
    fn an_active_row_can_differ_from_the_selection_or_still_be_loading() {
        use crate::{Cx, Element, InteractiveElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, lint};

        struct Results;
        impl View for Results {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(80.))
                            .agent("List", "Jobs")
                            .agent_position(Some(7), 200)
                            .child(div().h(px(24.)).agent("ListItem", "Pump").agent_position(Some(6), 200).agent_selected(Some(true)))
                            .child(div().h(px(24.)).agent("ListItem", "Filter").agent_position(Some(7), 200).agent_selected(Some(false))),
                    )
                    .child(div().h(px(40.)).agent("List", "Parts").agent_position(Some(20), 20).agent_busy(true))
                    .child(div().h(px(24.)).agent("Label", "Ready"))
            }
        }
        let _lint = lint::Lint::new();
        let window = crate::open_window(WindowOptions::new("Work", 320., 200.), |_| Results);
        lint::settle(&window);
        let nodes = lint::nodes(&window);
        let named = |name| nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        let jobs = named("Jobs");
        assert_eq!((jobs.row, jobs.rows, jobs.busy), (Some(7), Some(200), false));
        let pump = named("Pump");
        assert_eq!((pump.row, pump.rows, pump.selected), (Some(6), Some(200), Some(true)));
        let filter = named("Filter");
        assert_eq!((filter.row, filter.rows, filter.selected), (Some(7), Some(200), Some(false)));
        let parts = named("Parts");
        assert_eq!((parts.row, parts.rows, parts.busy), (None, Some(20), true));
        let ready = named("Ready");
        assert_eq!((ready.row, ready.rows, ready.busy), (None, None, false));
        window.close();
    }

    #[test]
    fn invocation_uses_the_current_window_menu() {
        use crate::{
            Cx, Element, Menu, View, WindowOptions, div,
            lint::{Lint, on},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        #[derive(Default)]
        struct MenuState {
            busy: bool,
            asked: usize,
        }

        struct Document(Arc<AtomicUsize>);

        impl View for Document {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div()
            }

            fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
                self.0.fetch_add(1, Relaxed);
                assert!(invoking());
                if command == "review" {
                    assert_eq!(take_invocation_activation(cx).as_deref(), Some("menu-selection"));
                }
                assert_eq!(take_invocation_activation(cx), None);
                if command.starts_with("web ") {
                    let reply: std::sync::mpsc::Sender<bool> = defer_invocation(cx).unwrap();
                    if command == "web finish" {
                        std::thread::spawn(move || reply.send(true).unwrap());
                    }
                }
                true
            }
        }

        fn offered() -> Vec<Menu> {
            vec![Menu::new("File").item("Save", "save").enabled(false).item("Print", "print").item("Copy", "copy").enabled(false), Menu::new("Edit").item("Copy", "copy")]
        }

        // (Alone in its program: another test's window, left open or still closing, could be the
        // current one here.)
        if crate::lint::own_program("agent::tests::invocation_uses_the_current_window_menu").is_some() {
            return;
        }
        let _lint = Lint::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let window = crate::open_window(WindowOptions::new("Document", 360.0, 230.0), move |_| Document(counted));
        on(&window, |cx| {
            cx.headless_active(true);
            crate::menu::offer_asked(cx, offered(), |cx| {
                let state = cx.window_state::<MenuState>();
                state.asked += 1;
                (!state.busy).then(offered)
            });
        })
        .unwrap();
        let ask = |command: &str| invoke(command.into(), None, None);
        assert_eq!(ask("save"), Some(InvocationResult::Disabled));
        assert_eq!(calls.load(Relaxed), 0);
        assert_eq!(ask("copy"), Some(InvocationResult::Handled(true)));
        on(&window, |cx| cx.window_state::<MenuState>().busy = true).unwrap();
        assert_eq!(ask("print"), Some(InvocationResult::MenusUnavailable));
        assert_eq!(ask("unlisted"), Some(InvocationResult::Handled(true)));
        assert_eq!(ask("web finish"), Some(InvocationResult::Handled(true)));
        assert_eq!(ask("web drop"), None);

        let before = on(&window, |cx| {
            let first = private_view(cx);
            let second = private_view(cx);
            let popup = popup_privacy(cx);
            drop(first);
            assert!(tree(cx).nodes.is_empty());
            protect(cx, true);
            drop(second);
            assert!(popup.inherited);
            cx.window_state::<MenuState>().asked
        })
        .unwrap();
        assert_eq!(ask("save"), Some(InvocationResult::Handled(false)));
        assert_eq!(on(&window, |cx| cx.window_state::<MenuState>().asked), Some(before));
        assert_eq!(calls.load(Relaxed), 4);
        on(&window, |cx| {
            protect(cx, false);
            cx.window_state::<MenuState>().busy = false;
        })
        .unwrap();
        assert_eq!(invoke("review".into(), None, Some("menu-selection".into())), Some(InvocationResult::Handled(true)));
        assert_eq!(invoke("copy".into(), None, Some("bad\0token".into())), Some(InvocationResult::Handled(true)));
        on(&window, |cx| {
            protect(cx, false);
            crate::menu::offer_asked(cx, offered(), |cx| {
                protect(cx, true);
                Some(offered())
            });
        })
        .unwrap();
        assert!(menus(None).entries.is_empty(), "a menu refresh made the document private");
        assert!(on(&window, protected).unwrap());
        window.close();
    }

    #[test]
    fn a_refused_move_names_the_app_and_keeps_the_system_error() {
        use crate::moving::{MoveTo, Moved, ask};

        // The app id, language, listener and restart check belong to the process.
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_REFUSED_MOVE", test, args: &["--exact", test, "--nocapture"] };
        if !invocation.is_child() {
            let dir = crate::test_dir::with_limit("move-", 80);
            let result = invocation.prepare(&mut std::process::Command::new(std::env::current_exe().unwrap())).env("XDG_RUNTIME_DIR", dir.path()).output().unwrap();
            assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"), "{result:?}");
            return;
        }
        olo_kit_base::keys::set_app_id("olo.pool");
        crate::words::set("de");
        let _listener = commands::listen(answer).unwrap();
        let pid = std::process::id();
        assert_eq!(ask(pid, &MoveTo { surface: Some(42), ..Default::default() }), Moved::failed("Token Manager konnte dieses Fenster nicht finden."));
        // Even if the busy check regresses, this process must never exec.
        crate::on_upgrade_check(|_| Err(std::io::Error::other("unexpected restart")), || {});
        crate::upgrade_waits_while(|| true);
        assert_eq!(ask(pid, &MoveTo::default()), Moved::failed("Token Manager ist beschäftigt. Versuchen Sie später erneut, die Fenster zu verschieben."));
        crate::upgrade_waits_while(|| false);
        for (error, suffix) in [("  Permission denied.\n", " Permission denied."), ("  ", "")] {
            crate::on_upgrade_check(move |_| Err(std::io::Error::other(error)), || {});
            assert_eq!(ask(pid, &MoveTo::default()), Moved::failed(format!("Token Manager konnte auf dem anderen Bildschirm nicht neu gestartet werden.{suffix}")));
        }
    }

    #[cfg(feature = "lint")]
    #[test]
    fn delayed_tree_replies_keep_the_menu_and_active_window_in_front() {
        use crate::{Cx, Element, Menu, Styled as _, View, WindowOptions, div, lint};

        let home = crate::test_dir::new("agent-order-");
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("TMPDIR", home.path());
        })
        .is_some()
        {
            return;
        }
        struct Page;
        impl View for Page {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div().size_full()
            }
        }

        let _program = lint::Lint::new();
        let (ready, requests) = mpsc::channel();
        let pages = ["Work", "Home", "Inbox"].map(|title| {
            let page = crate::open_window(WindowOptions::new(title, 320., 200.), |_| Page);
            let ready = ready.clone();
            lint::drawn(&page, move |cx| {
                cx.headless_active(title == "Inbox");
                tree_from(cx, move |cx, reply| {
                    *cx.window_state::<Option<TreeReply>>() = Some(reply);
                    ready.send(()).unwrap();
                });
            });
            page
        });
        lint::until_drawn(&pages[2], "Inbox to become active", |_, cx| cx.is_window_active());
        // Finish real requests for embedded document nodes in opposite
        // orders, then ask again with the front window's menu open.
        let read = |order: [usize; 3]| {
            let reply = std::thread::spawn(trees);
            for _ in &pages {
                requests.recv_timeout(lint::DRAWN_GUARD).unwrap();
            }
            for i in order {
                lint::drawn(&pages[i], |cx| {
                    let answer = cx.window_state::<Option<TreeReply>>().take().unwrap();
                    answer.finish(cx);
                });
            }
            reply.join().unwrap().into_iter().map(|t| t.title).collect::<Vec<_>>()
        };
        let first = read([0, 1, 2]);
        let second = read([2, 1, 0]);
        lint::drawn(&pages[2], |cx| {
            let menu = Menu::new("Actions").item("Reply", "reply");
            crate::menu::context_menu(cx, menu, point(px(12.), px(12.)), |_, _| {}).unwrap();
        });
        let with_menu = read([1, 0, 2]);
        assert_eq!(first, ["Inbox", "Work", "Home"]);
        assert_eq!(second, first);
        assert_eq!(with_menu, ["Actions", "Inbox", "Work", "Home"]);
    }

    #[cfg(feature = "lint")]
    #[test]
    fn an_open_menu_follows_its_window_off_the_commands_socket() {
        use crate::{
            Child, Cx, Element, InteractiveElement as _, Menu, MenuBar, ParentElement as _, Styled as _, View, WindowOptions, div,
            lint::{Lint, on},
            widgets::{TextControl, TextField, text_field},
        };

        struct Form(Child<TextField>);

        impl View for Form {
            type Message = ();

            fn command(&mut self, command: &str, _: &mut Cx<Self>) -> bool {
                command == "show-ticket"
            }

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let bar = MenuBar::of(self, cx, |_, _| vec![Menu::new("Tickets").item("Show Ticket", "show-ticket")]);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(bar)
                    .child(TextControl::new(cx, &self.0))
                    .child(div().h(px(25.)).agent("TextInput", "Via").agent_value(""))
                    .child(div().h(px(25.)).agent("TextInput", "Booking reference"))
                    .child(div().h(px(25.)).agent("MultilineTextInput", "Requests").agent_value(""))
                    .child(div().h(px(25.)).agent("MultilineTextInput", "Notes").agent_value("\t \n\n"))
                    .child(div().h(px(25.)).agent("Cell", "Seat").agent_value(""))
                    .child(div().h(px(25.)).agent("Cell", "Route").agent_value("  "))
                    .child(div().h(px(25.)).agent("PasswordInput", "Passcode").agent_value("private test value"))
            }
        }

        let home = crate::test_dir::with_limit("agent-focus-", 80);
        let test = "agent::tests::an_open_menu_follows_its_window_off_the_commands_socket";
        if crate::lint::own_program_with(test, |child| {
            child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("TMPDIR", home.path());
        })
        .is_some()
        {
            return;
        }
        let _program = Lint::new();
        let _listener = commands::listen(answer).unwrap();
        let pid = std::process::id();
        let window = crate::open_window(WindowOptions::new("Travel plans", 400., 280.), |cx| Form(text_field(cx, |f| f.name("Destination").with_text("  Canberra  "))));
        let visible = |title: &str| trees().iter().any(|t| t.title == title);
        on(&window, |cx| {
            cx.headless_active(true);
            tree_from(cx, |cx, mut reply| {
                reply.nodes().push(UiNode { id: 100, role: "Label".into(), name: Some("Gate 3".to_owned()), ..Default::default() });
                reply.nodes().push(UiNode { id: 101, role: "PasswordInput".into(), value: Some("secret field".to_owned()), detail: Some("secret hint".to_owned()), ..Default::default() });
                reply.finish(cx);
            });
        })
        .unwrap();
        let shown = trees().into_iter().find(|t| t.title == "Travel plans").unwrap();
        assert!(shown.nodes.iter().any(|n| n.name.as_deref() == Some("Gate 3")));
        let passwords: Vec<_> = shown.nodes.iter().filter(|n| n.role == "PasswordInput").collect();
        assert_eq!(passwords.len(), 2);
        assert!(passwords.iter().all(|n| n.value.is_none() && n.detail.is_none()));
        assert!(on(&window, |cx| tree(cx).nodes.iter().all(|n| n.role != "PasswordInput" || n.value.is_none())).unwrap());
        let field = shown.nodes.iter().find(|n| n.name.as_deref() == Some("Destination")).unwrap();
        assert_eq!(field.value.as_deref(), Some("  Canberra  "));
        for (role, name, value) in [
            ("TextInput", "Via", Some("")),
            ("TextInput", "Booking reference", None),
            ("MultilineTextInput", "Requests", Some("")),
            ("MultilineTextInput", "Notes", Some("\t \n\n")),
            ("Cell", "Seat", None),
            ("Cell", "Route", Some("  ")),
        ] {
            let node = shown.nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap();
            assert_eq!(node.value.as_deref(), value, "{name}");
        }
        let field = field.id;
        assert!(commands::focus(pid, field));
        assert_eq!(invoke("show-ticket".into(), None, None), Some(InvocationResult::Handled(true)));
        assert!(!menus(None).entries.is_empty());

        let popup = on(&window, |cx| {
            let menu = Menu::new("Trip options").item("Show Ticket", "show-ticket");
            crate::menu::context_menu(cx, menu, point(px(30.), px(40.)), |_, _| {}).map(|popup| popup.id())
        })
        .flatten()
        .unwrap();
        assert!(visible("Trip options"));
        assert!(reviews(true).iter().any(|r| r.title == "Trip options"));

        on(&window, |cx| protect(cx, true)).unwrap();
        assert!(!visible("Travel plans") && !visible("Trip options"));
        let text = serde_json::to_string(&trees()).unwrap();
        assert!(!text.contains("Canberra") && !text.contains("Destination") && !text.contains("Gate 3"));
        assert!(menus(None).entries.is_empty());
        assert!(!reviews(true).iter().any(|r| matches!(r.title.as_str(), "Trip options" | "Travel plans")));
        assert!(!frames().iter().any(|f| matches!(f.title.as_str(), "Trip options" | "Travel plans")));
        assert!(!commands::focus(pid, field));
        assert_eq!(invoke("show-ticket".into(), None, None), Some(InvocationResult::Handled(false)));

        olo_interface::ask_windows(WAIT, move |cx| (cx.window_id() == popup).then(|| cx.close_window()));
        on(&window, |cx| protect(cx, false)).unwrap();
        assert!(visible("Travel plans"));
        assert_eq!(invoke("show-ticket".into(), None, None), Some(InvocationResult::Handled(true)));
        window.close();
    }

    /// A node named by what shows of a cut text reads whole; one named
    /// whole already marks the cut named; a cut no node names is left
    /// for a label of its own.
    #[test]
    fn cut_text_read_whole() {
        let b = |x: f32, w: f32| Bounds { origin: point(px(x), px(0.0)), size: size(px(w), px(20.0)) };
        let mut cuts = vec![(b(0.0, 100.0), SharedString::from("Quarterly report 2026.pdf"), false), (b(200.0, 100.0), SharedString::from("Unclaimed and long"), false)];
        assert_eq!(whole_name(Some("Quarterly rep…".into()), b(0.0, 100.0), &mut cuts).as_deref(), Some("Quarterly report 2026.pdf"));
        assert!(cuts[0].2 && !cuts[1].2);
        // Elsewhere, or another text: as it was.
        assert_eq!(whole_name(Some("Quarterly rep…".into()), b(400.0, 50.0), &mut cuts).as_deref(), Some("Quarterly rep…"));
        assert_eq!(whole_name(Some("Other…".into()), b(200.0, 100.0), &mut cuts).as_deref(), Some("Other…"));
        assert!(!cuts[1].2);
        assert_eq!(whole_name(Some("Unclaimed and long".into()), b(210.0, 10.0), &mut cuts).as_deref(), Some("Unclaimed and long"));
        assert!(cuts[1].2);
    }

    /// A command for one window (`invoke_in`, by its surface) is that
    /// window's alone, another of the app's in front or not; one for the
    /// app goes to the window with the keyboard, else the first.
    #[test]
    fn a_command_for_one_window_is_its_alone() {
        // (Two documents of one app: sample.txt behind, empty.txt in
        // front. Asked to close sample.txt, empty.txt closed: QA,
        // 2026-11-28.)
        let windows = || vec![(false, "sample.txt", Some(5)), (true, "empty.txt", Some(7))];
        assert_eq!(taker(windows(), Some(5)), Some("sample.txt"));
        assert_eq!(taker(windows(), Some(7)), Some("empty.txt"));
        assert_eq!(taker(windows(), Some(9)), None, "a surface it hasn't: no window");
        assert_eq!(taker(windows(), None), Some("empty.txt"), "the app's: the one in front");
        assert_eq!(taker(vec![(false, "a", None), (false, "b", None)], None), Some("a"), "none in front: the first");
    }
}
