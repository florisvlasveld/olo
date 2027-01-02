//! [`ScreenPane`]: the chosen screen under a header saying what it is and how
//! it's doing, in four tabs: Live (the screen as it is, with the agent's
//! pointer, and Take Control to step in: the person's pointer and keys over
//! the picture then go to that screen, never to their own, until they choose
//! Stop Controlling), History (`replay`: its actions as they come, to search,
//! filter and play back), Stats (`stats`) and Passwords (`shares`: what of
//! the person's Passwords the screen has, besides or without what every
//! screen has, Screen ▸ Passwords for Every Screen…; or a plain explanation
//! for remote host screens until Step 8).
//!
//! Shared between `apps/screen` (Agent Screens) and `apps/rex` (Rex's
//! Activity sidebar). All background work delivers messages through
//! `cx.messenger()`, so host windows need no message-proxy forwarding and
//! only subscribe to [`ScreenPaneEvent`].

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use olo_capture::live::XRGB8888;
use olo_kit::tr;
use olo_kit::{
    Bounds, Child, Cx, Element, ExternalBuffer, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, KeyDownEvent, KeyUpEvent, Keystroke, Menu, Messenger, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _, PathBuilder, Pixels, Point, ScrollDelta, ScrollHandle, ScrollWheelEvent,
    SharedString, Styled as _, TextRun, View, WindowCx, agent, canvas, div, file_panel, icons, keys, metrics as m, point, px, size,
    style::{self, c},
    theme,
    widgets::{Button, DISABLED_OPACITY, EmptyState, ScrollView, TabView, TextControl, TextField, TextFieldEvent, open_alert},
};
use olo_protocol::SyntheticEvent;
use olo_sync::Mutex;
use serde::{Deserialize, Serialize};

use crate::{
    export, history, moving,
    picture::{PictureWell, Shot},
    replay::{self, Replay, ReplayUpdated},
    screens,
    shares::Shares,
    source::{CaptureEvent, CaptureGeneration, ExportCancel, LiveEvent, LiveHandle, LiveStatus, PasswordsMode, ScreenId, ScreenInfo, ScreenLocation, ScreenSource, ScreenState},
    stats,
};

pub const HEADER_H: f32 = 40.0;
const COMPACT_HEADER_H: f32 = 28.0;
const NARROW_HEADER_WRAP_W: f32 = 460.0;
const INLINE_TABS_W: f32 = 640.0;
const HEADER_BTN_GAP: f32 = 8.0;
const ACTION_MIN: f32 = 96.0;
const INLINE_ICON: f32 = 16.0;
const COMPACT_WELL_PAD: f32 = 6.0;

/// Adaptive chrome layout derived from `(pane_w, pane_h)` so short horizontal
/// tiles keep a generous Live well with uniform 6 pt margins and merged tab/title
/// chrome, and narrow vertical tiles give the title/subtitle the full pane width
/// without renaming or dropping actions (Opus #1, #2, #3, #7).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PaneChromeLayout {
    outer_py: f32,
    outer_gap: f32,
    hide_subtitle: bool,
    hide_footer_caption: bool,
    /// Merge title, inline status, and `[Take Control] [Screen ▾]` onto the
    /// TabView's top strip (`tile-h-third`, `pane_h < 226 && pane_w >= 640`).
    compact_inline_tabs: bool,
    wrap_buttons: bool,
    /// The Live well alone, the whole pane: no header, no tabs ([`LIVE_ONLY_H`]).
    live_only: bool,
}

/// Below this high, or [`LIVE_ONLY_W`] wide, a pane showing a running screen live is that
/// screen and nothing else, where its host asks ([`ScreenPane::set_live_only_when_cramped`]):
/// its header and tabs left it a strip (in Agent Armada, 6 points under Fill Password…'s
/// sheet in a short window), or, beside it, read "…" four times over a screen a third of the
/// pane's width. What they would have said is that host's to say: the sheet beside or over
/// it names the screen. (For every host, it took Take Control from a short wide pane, which
/// has room for it on its tabs' strip, and the tabs from a narrow one with nothing beside.)
const LIVE_ONLY_H: f32 = 160.0;
/// See [`LIVE_ONLY_H`]: narrower than its four tabs' labels and its header's buttons.
const LIVE_ONLY_W: f32 = 300.0;

fn plan_pane_chrome(pane_w: f32, pane_h: f32, is_live_running: bool, live_only_when_cramped: bool) -> PaneChromeLayout {
    if is_live_running && live_only_when_cramped && (pane_h < LIVE_ONLY_H || pane_w < LIVE_ONLY_W) {
        return PaneChromeLayout { outer_py: 0.0, outer_gap: 0.0, hide_subtitle: true, hide_footer_caption: true, compact_inline_tabs: false, wrap_buttons: false, live_only: true };
    }
    // 1. Very short horizontal tile (e.g. `tile-h-third`, ~175–210 pt pane height):
    //    when wide enough (`>= 640 pt`), merge title, compact status, and controls
    //    right onto the TabView's top strip and use uniform 6 pt margins around the
    //    Live well so the preview gets nearly double the area (Opus #7 / Neon-look #12).
    if is_live_running && pane_h < 226.0 {
        return PaneChromeLayout { outer_py: 6.0, outer_gap: 6.0, hide_subtitle: true, hide_footer_caption: true, compact_inline_tabs: pane_w >= INLINE_TABS_W, wrap_buttons: false, live_only: false };
    }
    // 2. Tight height (~226..262 pt): hide subtitle to keep Live well generous.
    if is_live_running && pane_h < 262.0 {
        return PaneChromeLayout { outer_py: 8.0, outer_gap: 8.0, hide_subtitle: true, hide_footer_caption: false, compact_inline_tabs: false, wrap_buttons: false, live_only: false };
    }
    // 3. Moderate height (e.g. `tile-h-half`, ~275 pt): full header + footer,
    //    slightly tighter vertical rhythm so the well stays generous.
    // In a short History, Stats or Passwords pane, keep room under the tabs for a
    // line of content by using the compact header.
    let hide_subtitle = pane_h < 200.0;
    let outer_py = if hide_subtitle { 6.0 } else if pane_h < 320.0 { 10.0 } else { m::WINDOW_INSET };
    let outer_gap = if hide_subtitle { 6.0 } else if pane_h < 320.0 { 8.0 } else { m::SPACING };
    let wrap_buttons = pane_w < NARROW_HEADER_WRAP_W;
    PaneChromeLayout { outer_py, outer_gap, hide_subtitle, hide_footer_caption: false, compact_inline_tabs: false, wrap_buttons, live_only: false }
}

impl PaneChromeLayout {
    // Both the drawn pane and the host's preview estimate use these margins.
    fn outer_insets(mut self, supplied_by_host: bool) -> (Self, f32) {
        if supplied_by_host {
            self.outer_py = 0.0;
            (self, 0.0)
        } else {
            (self, m::WINDOW_INSET)
        }
    }

    fn tab_content_height(self, height: f32, hide_header_actions: bool) -> f32 {
        let header = if hide_header_actions {
            HEADER_H
        } else if self.wrap_buttons {
            HEADER_H + HEADER_BTN_GAP + m::CONTROL_HEIGHT
        } else if self.hide_subtitle {
            COMPACT_HEADER_H
        } else {
            HEADER_H
        };
        height - 2.0 * self.outer_py - header - self.outer_gap - olo_kit::widgets::TAB_HEIGHT - 2.0 * m::WINDOW_INSET
    }
}

/// Can History, Stats and Passwords show a title and the first line below it?
/// A narrow pane puts the header buttons on a row of their own.
pub fn fits_tab_rows(width: f32, height: f32) -> bool {
    let layout = plan_pane_chrome(width, height, false, false);
    let rows = (style::PLAIN_SIZE + style::DETAIL_SIZE) * style::LINE_HEIGHT + 3.0 * m::TIGHT;
    layout.tab_content_height(height, false) >= rows
}

/// A compact status as room allows (`fits`). For running screens the green dot
/// can stand for the state, leaving room for the owner. For stopped or
/// disconnected screens keep the state word first. If no whole part fits, the
/// dot alone gives the status.
fn status_said_whole(label: &str, tone: CompactStatusTone, fits: impl Fn(&str) -> bool) -> Option<String> {
    if fits(label) {
        return Some(label.to_owned());
    }
    if !matches!(tone, CompactStatusTone::Running | CompactStatusTone::Muted) {
        return None;
    }
    match label.split_once(" · ") {
        Some((_, whose)) if tone == CompactStatusTone::Running && fits(whose) => Some(whose.to_owned()),
        Some((state, _)) if fits(state) => Some(state.to_owned()),
        _ => None,
    }
}

fn status_dot_label(g: &mut Painter, label: SharedString, left: Pixels, row: Bounds<Pixels>) {
    let at = Bounds::new(point(left, row.top()), size(px(13.0), row.size.height));
    g.note_cut(label.clone(), at);
    agent::record(g, agent::Node::label(label, at));
}

const CONTROL_LABELS: [&str; 3] = ["Take Control", "Taking Control…", "Stop Controlling"];
const CONTROL_POPUP_PREFIX: &str = "screen-pane-control:";
pub const STOP_HISTORY_UNREADABLE: &str = "Couldn’t verify this screen’s latest activity before stopping it. Try again once its history can be read.";

fn control_label(controlling: bool, pending: bool) -> &'static str {
    CONTROL_LABELS[if controlling { 2 } else { usize::from(pending) }]
}

/// Reserve the widest translated label so the button stays put as control changes.
fn control_width(small: bool) -> f32 {
    CONTROL_LABELS.iter().map(|label| olo_kit::widgets::button_width(label, small)).fold(0.0, f32::max)
}

fn screen_host_label(info: &ScreenInfo) -> Option<&str> {
    match &info.id.location {
        ScreenLocation::Host { host_label, .. } if !info.capabilities.on_this_computer => Some(host_label),
        _ => None,
    }
}

fn screen_location(info: &ScreenInfo) -> Option<String> {
    match screen_host_label(info) {
        Some(host) => Some(tr!("on host {}", host)),
        None if info.capabilities.show_location => Some(tr!("on this computer").to_owned()),
        None => None,
    }
}

/// Name the screen and, when needed, which host it runs on.
pub fn screen_target(title: &str, host: Option<&str>, show_local: bool) -> String {
    let name = tr!("“{}”", title);
    match host {
        Some(host) => tr!("{} on {}", name, host),
        None if show_local => tr!("{} on this computer", name),
        None => name,
    }
}

/// Keep the question in the alert's heading in Rex and Agent Screens.
pub fn stop_confirmation(target: &str) -> String {
    let question = tr!("Stop the screen {}?", target);
    let consequence = tr!("The agent’s programs close and unsaved work is lost. Start Screen opens the screen again with its history.");
    format!("{question}\n\n{consequence}")
}

fn show_restart_limit(info: &ScreenInfo) -> bool {
    info.capabilities.show_restart_limit && info.state == ScreenState::Stopped && !info.capabilities.host_disconnected
}

fn screen_state_word(info: &ScreenInfo) -> &'static str {
    if show_restart_limit(info) {
        return tr!("Stopped after ending too often");
    }
    match (info.capabilities.host_disconnected, info.state) {
        (true, ScreenState::Running) => tr!("Last seen running"),
        (true, ScreenState::Stopped) => tr!("Last seen stopped"),
        (true, ScreenState::Archived) => tr!("Last seen archived"),
        (false, ScreenState::Running) => tr!("Running"),
        (false, ScreenState::Stopped) => tr!("Stopped"),
        (false, ScreenState::Archived) => tr!("Archived"),
    }
}

fn screen_state_at_location(info: &ScreenInfo) -> String {
    let state = screen_state_word(info);
    match screen_host_label(info) {
        Some(host) => tr!("{0} on host {1}", state, host),
        None if info.capabilities.show_location => tr!("{0} on this computer", state),
        None => state.to_owned(),
    }
}

/// Shared header bar layout used by both [`ScreenPane::header`] and host
/// headers so icon, title, subtitle, and right-aligned action buttons always
/// sit on the exact same vertical coordinates with a uniform 8 pt gap between
/// buttons (Opus #3).
pub fn header_bar(face: Element, buttons: impl IntoIterator<Item = Element>) -> Element {
    let btn_row = div().flex_shrink_0().flex().flex_row().items_center().gap(px(HEADER_BTN_GAP)).children(buttons);
    div().flex().flex_row().items_center().gap(px(m::SPACING)).h(px(HEADER_H)).flex_shrink_0().child(face).child(btn_row).into_any_element()
}

/// Center a tab’s placeholder when it fits. In a short pane, scroll from
/// the title when the wrapped text needs more room.
pub(crate) fn tab_placeholder(
    title: impl Into<SharedString>, detail: Option<SharedString>, icon: &'static str, compact: bool, scroll: &ScrollHandle,
) -> Element {
    let title = title.into();
    if !compact {
        let mut empty = EmptyState::new(title).icon(icon);
        if let Some(detail) = detail {
            empty = empty.detail(detail);
        }
        return div().size_full().child(empty).into_any_element();
    }
    let p = theme::palette();
    // A short, wide tile has room for a longer detail line, leaving more
    // of the height for the title and any lines that still wrap.
    let text_width = if detail.is_some() { 440.0 } else { 320.0 };
    let mut words = div()
        .w_full()
        .max_w(px(text_width))
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(m::TIGHT))
        .child(
            div()
                .w_full()
                .text_center()
                .text_color(c(p.panel_text))
                .font_weight(FontWeight::SEMIBOLD)
                .line_height(olo_kit::relative(style::LINE_HEIGHT))
                .child(olo_kit::words::of(title)),
        );
    if let Some(detail) = detail {
        words = words.child(
            div()
                .w_full()
                .text_center()
                .text_color(style::secondary_text(&p))
                .text_size(px(style::DETAIL_SIZE))
                .line_height(olo_kit::relative(style::LINE_HEIGHT))
                .child(olo_kit::words::of(detail)),
        );
    }
    let content = div()
        .min_h_full()
        .w_full()
        .flex()
        .flex_col()
        .justify_center()
        .items_center()
        .px(px(m::SPACING))
        .py(px(m::TIGHT))
        .child(words);
    ScrollView::new(scroll).border(false).auto_hide(true).child(content).into_any_element()
}

/// Capture `(expected_started, expected_last_used)` by value when opening a
/// Stop confirmation dialog, shared by [`ScreenPane::ask_stop`] and
/// `apps/screen`'s Stop path (Final pass B.3 / Astra #4, #6).
///
/// Sends `Some(0)` for a screen known to have done nothing (`last_used == None`
/// and not known to have `actions > 0`), and fails closed when a remote running
/// screen's `started` is unknown or when `actions > 0` without a readable
/// timestamp (never silently disabling `check_expected_last_used`).
pub fn capture_stop_expectations(
    is_local: bool,
    started: Option<u64>,
    replay_last_used: Option<u64>,
    info_last_used: Option<u64>,
    actions: Option<usize>,
) -> Result<(Option<u64>, Option<u64>), String> {
    // Astra #10: on local screens, `actions == None` means unreadable/unknown
    // history, NOT verified empty; only `Some(0)` is verified empty.
    let verified_empty = if is_local { actions == Some(0) } else { actions.is_none_or(|n| n == 0) };
    capture_stop_expectations_strict(is_local, started, replay_last_used, info_last_used, actions, verified_empty)
}

/// Strict Stop expectation capture shared by [`ScreenPane::ask_stop`] and Rex's
/// Activity sidebar Stop confirmation (Astra #6 / Neon #2).
///
/// Reserves `expected_last_used = Some(0)` strictly for a **verified empty**
/// history (`verified_empty == true`) and fails closed whenever local history
/// cannot be verified (corrupt/unreadable `actions.jsonl` or unknown count with
/// no timestamp), rather than returning `expected_last_used = None`.
pub fn capture_stop_expectations_strict(
    is_local: bool,
    started: Option<u64>,
    replay_last_used: Option<u64>,
    info_last_used: Option<u64>,
    actions: Option<usize>,
    verified_empty: bool,
) -> Result<(Option<u64>, Option<u64>), String> {
    if !is_local && started.is_none() {
        return Err(tr!("{} will keep running because its session start time is unknown.", tr!("This screen")));
    }
    let observed = match (replay_last_used, info_last_used) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let expected_last_used = match observed {
        Some(ts) => Some(ts.max(1)),
        None if verified_empty && actions.is_none_or(|n| n == 0) => Some(0),
        None => {
            return Err(olo_kit::words::tr(STOP_HISTORY_UNREADABLE).into());
        }
    };
    Ok((started, expected_last_used))
}

fn capture_clear_last_used(checked: Option<u64>) -> Option<u64> {
    Some(checked.map_or(0, |at| at.max(1)))
}

/// The field a screen's name is changed in.
const RENAME_W: f32 = 320.0;
/// The modifiers the screen is kept in step with: Ctrl, Shift, Alt.
const MODIFIERS: [u32; 3] = [29, 42, 56];

/// The size an export was last made at (each pixel this many times over).
static LAST_ZOOM: AtomicUsize = AtomicUsize::new(1);
/// And a screenshot.
static LAST_SHOT_ZOOM: AtomicUsize = AtomicUsize::new(1);
/// Tells a live watch's frames from an earlier watch's.
static WATCHES: AtomicU64 = AtomicU64::new(1);

/// The evdev code of the key the kit names `key` ("a", "f3", "!"): its place
/// on a US keyboard (the agent's), Shift aside.
fn evdev(key: &str) -> Option<u32> {
    match key {
        "insert" => return Some(110),
        "space" => return Some(57),
        _ => {}
    }
    match keys::evdev(key) {
        0 => screens::key_for(only_char(key)?).map(|(code, _)| code),
        code => Some(code),
    }
}

/// The one character `text` is.
fn only_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    chars.next().filter(|_| chars.next().is_none())
}

/// The character `k` types, where no key of the agent's US keyboard does.
fn only_as_text(k: &Keystroke) -> Option<char> {
    let ch = only_char(k.key_char.as_deref()?)?;
    let held = &k.modifiers;
    (!held.control && !held.alt && !held.platform && !ch.is_control() && screens::key_for(ch).is_none()).then_some(ch)
}

/// A wheel's notches one way or the other: 1, −1, or none (`signum`
/// makes 0 one).
fn notch(v: f32) -> i32 {
    if v > 0.0 {
        1
    } else if v < 0.0 {
        -1
    } else {
        0
    }
}

/// Resolved `screen.control` shortcut carrying whether terminal `raw` mode
/// translated a platform Command/Alt chord into `Ctrl+Shift+…` (so physical
/// Left `Ctrl+Shift+K` on Mac/BeOS profiles passes through to the controlled
/// screen instead of being swallowed — Astra #25 / Neon #2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedControlShortcut {
    pub shortcut: keys::Shortcut,
    pub requires_physical_command: bool,
}

/// Map a physical [`olo_protocol::Chord`] to the app-side [`ResolvedControlShortcut`]
/// matching `olo_kit_base::keys::app_side` locally (without touching kit-base).
fn chord_app_side_detailed(c: &olo_protocol::Chord, command: olo_protocol::CommandKey, raw: bool) -> Option<ResolvedControlShortcut> {
    let (cmd, alt) = match command {
        olo_protocol::CommandKey::Command => (c.cmd || c.ctrl, c.alt),
        olo_protocol::CommandKey::Alt => (c.alt || c.ctrl, c.cmd),
        olo_protocol::CommandKey::Control if c.cmd => return None,
        olo_protocol::CommandKey::Control => (c.ctrl, c.alt),
    };
    let by_command_key = match command {
        olo_protocol::CommandKey::Command => c.cmd,
        olo_protocol::CommandKey::Alt => c.alt,
        olo_protocol::CommandKey::Control => false,
    };
    let shifted_for_raw = raw && by_command_key && !c.ctrl;
    let shift = c.shift || shifted_for_raw;
    Some(ResolvedControlShortcut { shortcut: keys::Shortcut { key: c.key, shift, command: cmd, alt }, requires_physical_command: shifted_for_raw })
}

/// Resolve `screen.control` shortcuts with physical-command-key provenance
/// (Astra #25 / Neon #2). None where its keys can't be pressed on the
/// person's keyboard, or do something else there: the menu has the command.
pub fn control_shortcuts_detailed(raw: bool) -> Vec<ResolvedControlShortcut> {
    let p = keys::profile();
    olo_protocol::shortcuts::working_keys("screen.control", &p).into_iter().filter_map(|k| chord_app_side_detailed(&k.single()?, p.command_key, raw)).collect()
}

/// Resolve the `screen.control` shortcut (⌘K by default, respecting keyboard
/// profile & user overrides) in either normal (`raw = false`) or terminal
/// (`raw = true`, where Mac/BeOS command chords arrive with Shift added so
/// plain left `Ctrl+K` passes through to the controlled screen) form (Neon #1).
pub fn control_shortcuts(raw: bool) -> Vec<keys::Shortcut> {
    control_shortcuts_detailed(raw).into_iter().map(|r| r.shortcut).collect()
}

/// Match `k` against a pre-resolved list of [`ResolvedControlShortcut`]s using
/// `physical_command_held` only for raw-mode translated platform-command chords
/// (so physical Left `Ctrl+Shift+K` passes through on Mac/BeOS while custom
/// non-command bindings like `Alt+K` or `F9` still toggle control — Astra #25 / Neon #2).
fn match_resolved_control_shortcuts(list: &[ResolvedControlShortcut], k: &Keystroke, physical_command_held: bool) -> bool {
    list.iter().any(|r| (!r.requires_physical_command || physical_command_held) && keys::pressed(&r.shortcut, k))
}

/// Whether `k` matches `screen.control`, distinguishing physical platform
/// command chords (`physical_command_held`) from Left `Ctrl+Shift+K` in raw
/// terminal mode while honoring custom non-command keybindings (Astra #25 / Neon #2).
pub fn is_control_shortcut_with_command(k: &Keystroke, raw: bool, physical_command_held: bool) -> bool {
    match_resolved_control_shortcuts(&control_shortcuts_detailed(raw), k, physical_command_held)
}

/// Whether `k` matches the resolved Take Control / Stop Controlling shortcut
/// (`screen.control`, ⌘K by default), preserving keyboard-profile overrides and
/// terminal `raw` Shift semantics without calling `olo_kit::menu::shortcut_command`
/// (which would re-enter the host window's `MenuBar::of` callback — Neon #1).
pub fn is_control_shortcut(k: &Keystroke, raw: bool) -> bool {
    is_control_shortcut_with_command(k, raw, true)
}

/// The chosen screen's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Tab {
    #[default]
    Live,
    History,
    Stats,
    Passwords,
}

impl Tab {
    const RUNNING: [Self; 4] = [Self::Live, Self::History, Self::Stats, Self::Passwords];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Live => "Live",
            Tab::History => "History",
            Tab::Stats => "Stats",
            Tab::Passwords => "Vault Passwords",
        }
    }
}

/// Snapshot of menu-item enablement and checked state for a host's menu bar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScreenMenuState {
    pub has_screen: bool,
    pub running: bool,
    pub shown_tab: Tab,
    pub has_history: bool,
    pub playing: bool,
    pub can_export: bool,
    pub can_screenshot: bool,
    pub can_clear: bool,
    pub can_control: bool,
    pub controlling: bool,
    pub can_move_windows: bool,
    pub giving: bool,
    pub busy: bool,
    pub can_airplay: bool,
}

/// Events emitted by [`ScreenPane`] via `cx.emit` for its host window.
#[derive(Debug, Clone)]
pub enum ScreenPaneEvent {
    /// Host with multi-selection / shared start guard should start the screen
    /// (emitted when [`ScreenPane::set_host_lifecycle`] is enabled).
    StartRequested(ScreenId),
    /// Host with multi-selection should confirm & stop the screen (emitted
    /// when [`ScreenPane::set_host_lifecycle`] is enabled).
    StopRequested(ScreenId),
    /// A stopped screen was started from the pane.
    Started(ScreenInfo),
    /// A running screen was stopped from the pane.
    Stopped(ScreenId),
    /// A stopped screen's history was cleared from the pane.
    Cleared(ScreenId),
    /// The screen's display title changed optimistically via inline rename.
    Renamed(ScreenId, Option<String>),
    /// Persisting a rename failed; host should refresh its list.
    RenameFailed(ScreenId),
    /// The latest real action end, or no real action in the loaded history.
    Used(ScreenId, Option<u64>),
    /// Take Control was entered (`true`) or released (`false`).
    Controlling(ScreenId, bool),
    /// Active tab changed.
    TabChanged(Tab),
    /// User asked to open/focus a remote host in Rex (`Show in Rex`).
    OpenHost(String),
}

fn replay_last_used(actions: &[history::Action]) -> Option<u64> {
    actions.iter().rev().find(|a| !a.is_oversized()).map(|a| olo_screen_codec::history_files::action_last_used(a.at, a.ms))
}

fn replay_activity_event(id: &ScreenId, loaded: bool, actions: &[history::Action]) -> Option<ScreenPaneEvent> {
    if !loaded {
        return None;
    }
    Some(ScreenPaneEvent::Used(id.clone(), replay_last_used(actions)))
}

/// Draw a snapped filled semantic status dot (used identically in the pane
/// header and multi-host sidebar).
pub fn paint_status_dot(g: &mut Painter, center: Point<Pixels>, diameter_pt: f32, color: Hsla) {
    let d = style::snap_centred(g, center, diameter_pt, diameter_pt);
    g.paint_quad(olo_kit::fill(d, color).corner_radii(d.size.width / 2.0));
}

/// Draw a snapped hollow 1 pt semantic status ring for a disconnected host's
/// screen (kept as a ring when selected and in the pane header). Uses the exact
/// same `snap_centred` outer box and rounded-quad SDF shader as
/// [`paint_status_dot`] with an inset 1 pt stroke so outer diameter and center
/// match the solid dot to the device pixel at every scale.
pub fn paint_status_ring(g: &mut Painter, center: Point<Pixels>, diameter_pt: f32, color: Hsla) {
    let d = style::snap_centred(g, center, diameter_pt, diameter_pt);
    let scale = g.scale_factor();
    let stroke = px((1.0 * scale).round().max(1.0) / scale);
    g.paint_quad(olo_kit::outline(d, color, olo_kit::BorderStyle::Solid).border_widths(stroke).corner_radii(d.size.width / 2.0));
}

/// Tertiary ink guaranteed >= 3.2:1 contrast against `bg` in both light and
/// dark modes (used for disconnected host rings and labels).
pub fn tertiary_ink(p: &olo_theme::Palette, bg: olo_theme::Rgba) -> Hsla {
    let raw = olo_theme::mix(p.panel_text, bg, 0.50);
    c(olo_theme::readable(raw, bg, 3.2))
}

/// Left-anchored BeOS diagonal barber-pole indeterminate progress bar inside a
/// closed 11 pt recessed trough, filled with neutral slate (`style::neutral_bar`)
/// and bounded by a four-sided border legible in both light and dark modes.
fn barber_bar(width_pt: f32, height_pt: f32, label: SharedString) -> Element {
    canvas(move |g, b| {
        let p = theme::palette();
        let snapped = style::snap(g, b);
        let scale = g.scale_factor();
        let border = px((1.0 * scale).round().max(1.0) / scale);
        let inner = Bounds::from_corners(point(snapped.left() + border, snapped.top() + border), point(snapped.right() - border, snapped.bottom() - border));
        let dark = p.mode == olo_theme::ThemeMode::Dark;
        let well_bg = p.shade(p.panel_background, 1.18);
        let track_bg = if dark { c(olo_theme::mix(p.panel_background, well_bg, 0.45)) } else { c(p.document_background) };
        let fill_c = style::neutral_bar(&p);
        style::fill_rect(g, inner, track_bg);
        g.with_content_mask(Some(olo_kit::ContentMask { bounds: inner }), |g| {
            let h = f32::from(inner.size.height);
            let w = f32::from(inner.size.width);
            let pitch = 10.0f32;
            let stripe_w = 5.0f32;
            let mut x = -h;
            while x < w + h {
                let mut poly = PathBuilder::fill();
                let p0 = point(inner.left() + px(x), inner.bottom());
                let p1 = point(inner.left() + px(x + stripe_w), inner.bottom());
                let p2 = point(inner.left() + px(x + stripe_w + h), inner.top());
                let p3 = point(inner.left() + px(x + h), inner.top());
                poly.add_polygon(&[p0, p1, p2, p3], true);
                if let Ok(built) = poly.build() {
                    g.paint_path(built, fill_c);
                }
                x += pitch;
            }
        });
        // Closed four-sided border legible against both the dark well and light well.
        let frame_rgba = if dark { olo_theme::readable(p.shade(well_bg, 1.55), well_bg, 2.2) } else { olo_theme::readable(p.shade(well_bg, 1.45), well_bg, 2.2) };
        g.paint_quad(olo_kit::outline(snapped, c(frame_rgba), olo_kit::BorderStyle::Solid).border_widths(border));
        g.agent(agent::Node { role: "ProgressBar", name: Some(label.clone()), value: Some("busy".into()), bounds: snapped, enabled: true, ..Default::default() });
    })
    .w(px(width_pt))
    .h(px(height_pt))
    .flex_shrink_0()
    .into_any_element()
}

/// Monotonic per-screenshot ID so each active screenshot request owns its own
/// [`ExportCancel`] handle independent of scrubbing or other saves.
static SHOTS: AtomicU64 = AtomicU64::new(1);

struct ActiveExport {
    done: f32,
    cancel: ExportCancel,
    _path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlAcquire {
    Noop,
    Acquired,
    Pending,
}

type DetachedControl = (bool, Option<(Arc<dyn ScreenSource>, Vec<SyntheticEvent>)>);

struct OutputScale {
    watch: u64,
    conn_gen: u64,
    capture: Option<CaptureGeneration>,
    value: f64,
}

impl OutputScale {
    fn applies_to(&self, watch: u64, conn_gen: u64) -> bool {
        // A local picture can fail while its independent display
        // subscription stays up. The next picture still uses that scale.
        self.watch == watch && self.capture.as_ref().map_or(self.conn_gen == conn_gen, CaptureGeneration::is_current)
    }
}

/// Pure, Wayland-free state machine driving [`ScreenPane`] — owns screen
/// selection, tab fallback, Take Control locking, keyboard/modifier/pointer
/// translation, pane-scoped exports, and header/status text formatting so all
/// pane logic can be unit-tested directly against a mock [`ScreenSource`].
struct PaneState {
    source: Option<Arc<dyn ScreenSource>>,
    info: Option<ScreenInfo>,
    /// Monotonic counter bumped on every `set_source` change and `update_info`
    /// so delayed Rename RPC replies never overwrite newer Follow metadata (B.8).
    info_rev: u64,
    tab: Tab,
    controlling: bool,
    /// An acquisition is pending. The tab and input routing change on success.
    control_pending: bool,
    local_control_attempt: Option<u64>,
    /// The screen it said the person controls (or requested control of).
    controlled_source: Option<Arc<dyn ScreenSource>>,
    /// Its clipboard and the person's as one, while they control it.
    joined_clipboard: Option<Box<dyn Send>>,
    /// Modifiers held down on the screen while controlling, and keys.
    held: [bool; 3],
    /// Physical key here and the key its press sent to the screen.
    down: Vec<(Option<u32>, u32)>,
    /// A button held on the screen (a drag goes on outside the picture).
    pressed: HashSet<u32>,
    /// Current pixel size of the live picture (updated on every live frame so
    /// pointer mapping follows remote screen resizes without stale metadata).
    live_pixel_size: Option<(usize, usize)>,
    /// The compositor reports this independently of the pixel buffer.
    /// A refresh of the screen list still carries the launch scale.
    live_scale: Option<OutputScale>,
    /// Whether the pane's host window/container is currently visible (when
    /// false, the live stream is paused so nothing is captured off-screen).
    visible: bool,
    live_status: LiveStatus,
    /// Host-reported reason why control was refused or released (shown beside
    /// Take Control where `control_disabled_reason` also lives).
    control_note: Option<String>,
    failure: Option<String>,
    busy: bool,
    /// Active video exports keyed by screen ID so exports survive switching
    /// away from a screen, block duplicate exports, and reconnect progress/Cancel
    /// when returning to that screen.
    exports: HashMap<ScreenId, ActiveExport>,
    /// Per-request cancellation handles for in-flight screenshot workers so
    /// closing the pane cancels every pending save immediately.
    shot_cancels: HashMap<u64, ExportCancel>,
    /// The person's display-workspaces (`PaneMsg::Spaces`), and a screen's
    /// windows being given to one.
    spaces: Vec<(String, u32, String)>,
    giving: bool,
}

impl PaneState {
    fn new(tab: Tab) -> PaneState {
        PaneState {
            source: None,
            info: None,
            info_rev: 0,
            tab,
            controlling: false,
            control_pending: false,
            local_control_attempt: None,
            controlled_source: None,
            joined_clipboard: None,
            held: [false; 3],
            down: Vec::new(),
            pressed: HashSet::new(),
            live_pixel_size: None,
            live_scale: None,
            visible: true,
            live_status: LiveStatus::Connecting,
            control_note: None,
            failure: None,
            busy: false,
            exports: HashMap::new(),
            shot_cancels: HashMap::new(),
            spaces: Vec::new(),
            giving: false,
        }
    }

    fn source(&self) -> Option<&Arc<dyn ScreenSource>> {
        self.source.as_ref()
    }

    fn info(&self) -> Option<&ScreenInfo> {
        self.info.as_ref()
    }

    fn screen_id(&self) -> Option<&ScreenId> {
        self.info.as_ref().map(|i| &i.id)
    }

    fn is_running(&self) -> bool {
        self.info.as_ref().is_some_and(ScreenInfo::is_running)
    }

    fn tab(&self) -> Tab {
        self.tab
    }

    /// The tab showing: Live only for a running screen.
    fn shown_tab(&self) -> Tab {
        if self.tab == Tab::Live && !self.is_running() { Tab::History } else { self.tab }
    }

    fn tabs(&self) -> Vec<Tab> {
        if self.is_running() { Tab::RUNNING.to_vec() } else { vec![Tab::History, Tab::Stats, Tab::Passwords] }
    }

    fn controlling(&self) -> bool {
        self.controlling
    }

    fn busy(&self) -> bool {
        self.busy
    }

    fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    fn set_source(&mut self, source: Option<Arc<dyn ScreenSource>>) -> bool {
        // Tear down old bindings whenever the `ScreenSource` instance itself
        // changes (even for the same `ScreenId`) so control/input/watch never
        // straddle two source instances; metadata-only refreshes use `update_info`.
        let same_instance = match (&self.source, &source) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        let changed = !same_instance;
        if changed {
            self.info_rev = self.info_rev.wrapping_add(1);
            self.stop_controlling();
            self.live_pixel_size = None;
            self.live_scale = None;
            self.failure = None;
            self.control_note = None;
            self.live_status = LiveStatus::Connecting;
            self.busy = false;
        }
        self.info = source.as_ref().map(|s| s.info());
        self.source = source;
        if !self.is_running() || !self.info.as_ref().is_some_and(|i| i.capabilities.can_control) {
            self.stop_controlling();
        }
        changed
    }

    fn update_info(&mut self, info: ScreenInfo) -> bool {
        if self.info.as_ref().is_none_or(|cur| cur.id != info.id) {
            return false;
        }
        let was_disconnected = self.info.as_ref().is_some_and(|cur| cur.capabilities.host_disconnected);
        let stopped = !info.is_running();
        let disconnected = info.capabilities.host_disconnected;
        let lost_control_cap = !info.capabilities.can_control;
        self.info_rev = self.info_rev.wrapping_add(1);
        self.info = Some(info);
        if !stopped
            && !disconnected
            && self.live_scale.is_some()
            && let Some((w, h)) = self.live_pixel_size
        {
            self.on_live_frame_size(w, h);
        }
        if stopped || disconnected || lost_control_cap {
            self.stop_controlling();
        }
        if was_disconnected && !disconnected {
            // Host came back: clear stale error/disconnected state so the live
            // stream opens cleanly with the loading barber-pole view.
            self.failure = None;
            self.control_note = None;
            self.live_status = LiveStatus::Connecting;
        }
        true
    }

    fn set_tab(&mut self, tab: Tab) -> bool {
        let released = if tab != Tab::Live { self.stop_controlling() } else { false };
        self.tab = tab;
        released
    }

    fn set_visible(&mut self, visible: bool) -> bool {
        let released = if !visible { self.stop_controlling() } else { false };
        self.visible = visible;
        released
    }

    fn running_screen_id(&self) -> Option<ScreenId> {
        self.is_running().then(|| self.info.as_ref().map(|i| i.id.clone())).flatten()
    }

    fn should_watch_live(&self) -> Option<ScreenId> {
        (self.visible && self.shown_tab() == Tab::Live && self.is_running() && !self.info.as_ref().is_some_and(|i| i.capabilities.host_disconnected))
            .then(|| self.info.as_ref().map(|i| i.id.clone()))
            .flatten()
    }

    /// Whether the current screen's history follower should be open/active.
    /// Local screens follow eagerly (zero-cost `inotify`, feeding the Live
    /// header and status bar); lazy remote screens open `screen history` only
    /// while History or Stats is shown or an export runs for that screen.
    fn should_follow_history(&self) -> bool {
        let Some(src) = &self.source else { return false };
        if self.info.as_ref().is_some_and(|i| i.capabilities.host_disconnected) {
            return false;
        }
        if !src.lazy_history() {
            return true;
        }
        (self.visible && matches!(self.shown_tab(), Tab::History | Tab::Stats)) || self.is_exporting_current()
    }

    fn on_live_picture(&mut self, watch: u64, conn_gen: u64, width: usize, height: usize) {
        // The newest picture can replace a queued frame before Reconnecting
        // reaches the pane. An older host may never send its own scale.
        self.live_scale = self.live_scale.take().filter(|s| s.applies_to(watch, conn_gen));
        self.on_live_frame_size(width, height);
    }

    /// Record the latest live picture's pixel dimensions and refresh `info.size`
    /// so pointer coordinate mapping tracks remote screen resizes dynamically.
    fn on_live_frame_size(&mut self, px_w: usize, px_h: usize) {
        if px_w == 0 || px_h == 0 {
            return;
        }
        self.live_pixel_size = Some((px_w, px_h));
        if let Some(info) = self.info.as_mut() {
            let scale = self.live_scale.as_ref().map_or(info.scale, |s| s.value).max(0.5);
            info.size = Some(((px_w as f64 / scale).round() as i32, (px_h as f64 / scale).round() as i32));
        }
    }

    /// Logical screen size used to map live pointer coordinates into the
    /// remote/local screen's input space.
    fn live_logical_size(&self) -> (f64, f64) {
        if let Some((pw, ph)) = self.live_pixel_size {
            let scale = self.live_scale.as_ref().map(|s| s.value).or_else(|| self.info.as_ref().map(|i| i.scale)).unwrap_or(1.0).max(0.5);
            return (pw as f64 / scale, ph as f64 / scale);
        }
        self.info.as_ref().and_then(|i| i.size).map_or((1440.0, 900.0), |(w, h)| (w as f64, h as f64))
    }

    fn screen_point(&self, pic: Bounds<Pixels>, pos: Point<Pixels>) -> (f64, f64) {
        let (sw, sh) = self.live_logical_size();
        let x = (f32::from(pos.x - pic.left()) / f32::from(pic.size.width)).clamp(0.0, 1.0) as f64 * sw;
        let y = (f32::from(pos.y - pic.top()) / f32::from(pic.size.height)).clamp(0.0, 1.0) as f64 * sh;
        (x, y)
    }

    fn is_exporting_current(&self) -> bool {
        self.screen_id().is_some_and(|id| self.exports.contains_key(id))
    }

    fn export_for_current(&self) -> Option<(f32, ExportCancel)> {
        let id = self.screen_id()?;
        self.exports.get(id).map(|e| (e.done, e.cancel.clone()))
    }

    fn begin_export(&mut self, id: ScreenId, path: PathBuf) -> Option<ExportCancel> {
        if self.exports.contains_key(&id) {
            return None;
        }
        let cancel = ExportCancel::new();
        self.exports.insert(id, ActiveExport { done: 0.0, cancel: cancel.clone(), _path: path });
        Some(cancel)
    }

    fn register_shot(&mut self) -> (u64, ExportCancel) {
        let id = SHOTS.fetch_add(1, Ordering::Relaxed);
        let cancel = ExportCancel::new();
        self.shot_cancels.insert(id, cancel.clone());
        (id, cancel)
    }

    fn finish_shot(&mut self, id: u64) {
        self.shot_cancels.remove(&id);
    }

    fn cancel_all_shots(&mut self) {
        for (_, cancel) in self.shot_cancels.drain() {
            cancel.cancel();
        }
    }

    fn update_export_progress(&mut self, id: &ScreenId, done: f32) -> bool {
        if let Some(ex) = self.exports.get_mut(id) {
            ex.done = done;
        }
        self.screen_id() == Some(id)
    }

    fn finish_export(&mut self, id: &ScreenId) -> bool {
        self.exports.remove(id);
        self.screen_id() == Some(id)
    }

    /// Apply a completed `start()` reply guarded by originating screen ID so a
    /// late reply for screen A never alters screen B's busy state or active tab.
    fn on_started_reply(&mut self, orig_id: &ScreenId, info: Option<ScreenInfo>) -> bool {
        if self.screen_id() != Some(orig_id) {
            return false;
        }
        self.busy = false;
        if let Some(info) = info {
            self.update_info(info);
            self.tab = Tab::Live;
        }
        true
    }

    /// Apply a completed `stop()` reply for `(id, source, expected_started)`,
    /// ignoring delayed replies from an older source/generation so a replacement
    /// session is never marked Stopped or stripped of its control lease (Astra #14).
    /// Returns `true` if active control was released.
    fn on_stopped_reply(&mut self, id: &ScreenId, source: &Arc<dyn ScreenSource>, expected_started: Option<u64>) -> bool {
        if !self.matches_captured_session(id, source, expected_started) {
            return false;
        }
        let Some(mut info) = self.info.clone() else { return false };
        let was_controlling = self.controlling;
        info.state = ScreenState::Stopped;
        info.controlled = false;
        self.update_info(info);
        was_controlling && !self.controlling
    }

    fn control_candidate(&self) -> Option<&Arc<dyn ScreenSource>> {
        if !self.visible || self.controlling || self.control_pending {
            return None;
        }
        let info = self.info.as_ref()?;
        if !info.is_running() || !info.capabilities.can_control || info.capabilities.host_disconnected {
            return None;
        }
        self.source.as_ref()
    }

    fn take_control(&mut self) -> Result<ControlAcquire, String> {
        let Some(source) = self.control_candidate().cloned() else { return Ok(ControlAcquire::Noop) };
        self.control_note = None;
        // Acquire control BEFORE committing the switch to Tab::Live so a
        // refused/failed lock leaves the previous tab untouched.
        // (Agents' actions on it wait meanwhile: olo-screen reads it.)
        source.set_controlled(true)?;
        if source.async_control() {
            // Remote host grants control asynchronously via `LiveEvent::Control { held: true }`:
            // keep the current tab and do not intercept keys until granted.
            self.control_pending = true;
            self.controlled_source = Some(source);
            return Ok(ControlAcquire::Pending);
        }
        self.grant_control(source);
        Ok(ControlAcquire::Acquired)
    }

    fn grant_control(&mut self, source: Arc<dyn ScreenSource>) {
        self.control_pending = false;
        self.tab = Tab::Live;
        self.controlling = true;
        self.joined_clipboard = source.join_clipboard();
        self.controlled_source = Some(source);
    }

    /// Update live stream status; losing or reconnecting the stream explicitly
    /// releases control on the source so neither a local fallback error nor a
    /// remote compositor restart can leave the backend holding `.control`.
    fn on_live_status(&mut self, status: LiveStatus) -> bool {
        let lost = matches!(status, LiveStatus::Disconnected(_) | LiveStatus::Reconnecting);
        self.live_status = status;
        if lost { self.stop_controlling() } else { false }
    }

    /// Record a live stream failure and explicitly release control on the source.
    fn on_live_failed(&mut self, message: String) -> bool {
        self.failure = Some(message);
        self.stop_controlling()
    }

    /// Host granted, refused, or dropped control asynchronously.
    /// Returns `Some(true)` if control was just granted, `Some(false)` if active
    /// control was just lost, or `None` if active control state did not change.
    fn on_remote_control(&mut self, held: bool, reason: Option<String>) -> Option<bool> {
        if held {
            self.control_note = None;
            if self.controlling {
                return None;
            }
            let same_source = match (&self.source, &self.controlled_source) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if self.control_pending && same_source && self.is_running() && self.visible {
                self.control_pending = false;
                self.controlling = true;
                self.tab = Tab::Live;
                if let Some(source) = &self.controlled_source {
                    self.joined_clipboard = source.join_clipboard();
                }
                return Some(true);
            }
            // Grant arrived after the user cancelled/switched/hid: release it
            // back on the host immediately so agents aren't locked out.
            self.control_pending = false;
            if let Some(source) = self.controlled_source.take().or_else(|| self.source.clone()) {
                let _ = source.release_control(Vec::new());
            }
            return None;
        }
        if reason.is_some() {
            self.control_note = reason;
        }
        let was_controlling = self.controlling;
        self.control_pending = false;
        self.controlling = false;
        self.controlled_source = None;
        self.joined_clipboard = None;
        self.down.clear();
        self.pressed.clear();
        self.held = [false; 3];
        was_controlling.then_some(false)
    }

    /// Whether the pane is currently bound to the EXACT screen source and
    /// session generation captured when a Stop dialog opened (Final pass B.2 /
    /// Astra #5, #24: a stale Stop dialog must never release control on a
    /// replacement session under the same screen name).
    fn matches_captured_session(&self, id: &ScreenId, source: &Arc<dyn ScreenSource>, expected_started: Option<u64>) -> bool {
        self.screen_id() == Some(id) && self.source.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, source) && (expected_started.is_none() || cur.session_started() == expected_started))
    }

    fn matches_captured_stop(&self, id: &ScreenId, source: &Arc<dyn ScreenSource>, started: Option<u64>, launch: Option<screens::LaunchIdentity>) -> bool {
        match launch {
            Some(launch) => self.matches_captured_session(id, source, None) && source.launch_identity() == Some(launch),
            None => source.local_control_source().is_none() && self.matches_captured_session(id, source, started),
        }
    }

    /// Drain held keys/buttons and detach the controlled source so a worker
    /// thread (such as `ask_stop`) can run `release_control_and_wait` before
    /// executing a command that requires `.control` to be gone.
    fn detach_control_for_worker(&mut self) -> DetachedControl {
        if !self.controlling && !self.control_pending {
            return (false, None);
        }
        let was_controlling = self.controlling;
        let mut up = self.keys_let_go();
        up.extend(self.pressed.drain().map(|button| SyntheticEvent::Button { button, pressed: false }));
        let mut source = self.controlled_source.take();
        if let Some(attempt) = self.local_control_attempt.take()
            && let Some(source) = source.take()
            && let Some(local) = source.local_control_source()
        {
            local.cancel_control_attempt(attempt);
        }
        self.controlling = false;
        self.control_pending = false;
        self.joined_clipboard = None;
        (was_controlling, source.map(|s| (s, up)))
    }

    fn stop_controlling(&mut self) -> bool {
        let (was_controlling, pending) = self.detach_control_for_worker();
        if let Some((source, up)) = pending {
            let _ = source.release_control(up);
        }
        was_controlling
    }

    /// The releases of the keys and modifiers the pane holds pressed on
    /// the screen, forgotten here.
    fn keys_let_go(&mut self) -> Vec<SyntheticEvent> {
        let mut up: Vec<SyntheticEvent> = self.down.drain(..).map(|(_, key)| SyntheticEvent::Key { key, pressed: false }).collect();
        up.extend(MODIFIERS.iter().zip(self.held).filter(|(_, held)| *held).map(|(&key, _)| SyntheticEvent::Key { key, pressed: false }));
        self.held = [false; 3];
        up
    }

    /// The keyboard left the picture, for another part of its window or
    /// with the window (a click in another, ⌘Tab, a menu). The person's
    /// releases go where the keyboard went, so the keys and modifiers the
    /// pane pressed on the screen are let go of here. It goes on
    /// controlling; the next key presses the modifiers held then
    /// (`sync_modifiers`).
    fn keyboard_left(&mut self) {
        let up = self.keys_let_go();
        self.send_input(up);
    }

    /// Send `events` to the screen being controlled.
    fn send_input(&self, events: Vec<SyntheticEvent>) {
        if !self.controlling || events.is_empty() {
            return;
        }
        if let Some(source) = &self.source {
            source.send_input(events);
        }
    }

    /// Press or let go of Ctrl, Shift and Alt on the screen to match
    /// `modifiers`.
    fn sync_modifiers(&mut self, modifiers: &Modifiers, out: &mut Vec<SyntheticEvent>) {
        let now = [modifiers.control, modifiers.shift, modifiers.alt];
        for (i, key) in MODIFIERS.into_iter().enumerate() {
            if now[i] != self.held[i] {
                out.push(SyntheticEvent::Key { key, pressed: now[i] });
                self.held[i] = now[i];
            }
        }
    }

    fn handle_key(&mut self, k: &Keystroke, pressed: bool, held: bool, physical: Option<u32>) -> bool {
        if !self.controlling {
            return false;
        }
        if !pressed {
            if let Some(i) = self.sent_at(k, physical) {
                let (_, key) = self.down.remove(i);
                self.send_input(vec![SyntheticEvent::Key { key, pressed: false }]);
            }
            return true;
        }
        // The first key of a character that two make (^ and e) types nothing.
        if k.composing {
            return true;
        }
        // (Where a screen takes no text, the key is pressed by its place.)
        let text = only_as_text(k).zip(self.source.clone().filter(|s| s.takes_text()));
        // The person's own desktop knows when a held key is let go, so it
        // says when the key repeats. Each repeat goes on as the key its
        // press sent, to a screen that waits for them (`forwards_repeats`).
        // Any other screen repeats the key itself from when the press
        // reached it, and a release that came late typed the key again.
        if held && text.is_none() {
            if let Some(i) = self.sent_at(k, physical)
                && self.source.as_ref().is_some_and(|s| s.forwards_repeats())
            {
                let key = self.down[i].1;
                self.send_input(vec![SyntheticEvent::Repeat { key }]);
            }
            return true;
        }
        let mut out = Vec::new();
        let mut modifiers = k.modifiers;
        if physical.is_some() && self.held[1] && only_char(&k.key).is_some_and(|ch| ch.to_lowercase().eq(ch.to_uppercase())) {
            modifiers.shift = true;
        }
        // (A repeat has the modifiers of its press. They may be others now.)
        if !held {
            self.sync_modifiers(&modifiers, &mut out);
        }
        if let Some((ch, source)) = text {
            self.send_input(out);
            source.send_text(ch.into());
            return true;
        }
        // Typed there at once: a character that needs Shift on the agent's
        // keyboard come without it (typed by an input method, a virtual
        // keyboard), and one that two keys make here (^ and Space).
        let at_once = match only_char(&k.key) {
            Some(ch) => screens::key_for(ch).filter(|(_, shift)| *shift && !modifiers.shift),
            None => k.key_char.as_deref().and_then(only_char).filter(|_| evdev(&k.key).is_none()).and_then(screens::key_for),
        };
        if let Some((code, shift)) = at_once {
            let other = shift != modifiers.shift;
            let keys = [(42, shift, other), (code, true, true), (code, false, true), (42, !shift, other)];
            out.extend(keys.into_iter().filter(|(.., needed)| *needed).map(|(key, pressed, _)| SyntheticEvent::Key { key, pressed }));
        } else if let Some(code) = evdev(&k.key) {
            self.down.push((physical, code));
            out.push(SyntheticEvent::Key { key: code, pressed: true });
        }
        self.send_input(out);
        true
    }

    /// The place in `down` of the key that `k` lets go of or repeats (at
    /// `physical`), the key its press sent.
    fn sent_at(&self, k: &Keystroke, physical: Option<u32>) -> Option<usize> {
        // The same key can come up with a different name. Punctuation
        // also omits Shift, which has its own release event.
        let sent = evdev(&k.key);
        self.down.iter().position(|&(place, code)| place == physical && (place.is_some() || sent == Some(code)))
    }

    fn handle_modifiers(&mut self, modifiers: &Modifiers) -> bool {
        if !self.controlling {
            return false;
        }
        let mut out = Vec::new();
        self.sync_modifiers(modifiers, &mut out);
        self.send_input(out);
        true
    }

    fn handle_pointer_move(&mut self, x: f64, y: f64) {
        if self.controlling {
            self.send_input(vec![SyntheticEvent::Move { x, y }]);
        }
    }

    fn handle_pointer_button(&mut self, x: f64, y: f64, button: u32, pressed: bool) -> bool {
        if !self.controlling {
            return false;
        }
        if pressed {
            self.pressed.insert(button);
            self.send_input(vec![SyntheticEvent::Move { x, y }, SyntheticEvent::Button { button, pressed: true }]);
            true
        } else if self.pressed.remove(&button) {
            self.send_input(vec![SyntheticEvent::Move { x, y }, SyntheticEvent::Button { button, pressed: false }]);
            true
        } else {
            false
        }
    }

    fn handle_scroll(&mut self, x: f64, y: f64, delta: ScrollDelta) -> bool {
        if !self.controlling {
            return false;
        }
        let scroll = match delta {
            ScrollDelta::Pixels(d) => SyntheticEvent::Scroll { dx: -f64::from(f32::from(d.x)), dy: -f64::from(f32::from(d.y)), at_us: None },
            ScrollDelta::Lines(d) => SyntheticEvent::Wheel { dx: -notch(d.x), dy: -notch(d.y) },
        };
        self.send_input(vec![SyntheticEvent::Move { x, y }, scroll]);
        true
    }

    fn normalize_rename(&self, typed: &str) -> Option<String> {
        let name = self.info.as_ref()?.id.name.as_str();
        let trimmed = typed.trim();
        (!trimmed.is_empty() && trimmed != name).then(|| trimmed.to_owned())
    }

    fn header_subtitle_parts(&self, actions: usize, last_action_ms: Option<u64>, replay_started_ms: Option<u64>, now_ms: u64, show_size: bool) -> Vec<String> {
        let Some(info) = &self.info else { return Vec::new() };
        let mut parts = Vec::new();
        let state_at_location = screen_state_at_location(info);
        if info.capabilities.host_disconnected {
            let when = info.disconnected_at_ms.or(last_action_ms).or(info.last_used_ms).map(|t| stats::ago(t, now_ms));
            // Single unbroken sentence ("Last seen running on build-farm 26 min ago") — no dot inside it.
            parts.push(match when {
                Some(ago) => format!("{state_at_location} {ago}"),
                None => state_at_location,
            });
            if show_size && let Some((w, h)) = info.size {
                parts.push(format!("{w} × {h}"));
            }
            return parts;
        }
        // Unified order (Opus 2 / Gemini 2 / Opus 12):
        // "Running [on X] · up T · N actions [· W × H]" so trailing segments
        // drop whole when room runs out; embedded hosts with a status bar omit
        // `W × H` here to avoid repeating size (Opus Minor).
        let action_count = actions.max(info.actions.unwrap_or(0));
        parts.push(state_at_location);
        parts.extend(info.owner.as_ref().map(|owner| tr!("{}’s screen", owner)));
        if info.is_running() {
            // (The later of the two: a screen stopped and started again has a start its
            // history, read before then, doesn't hold yet. A host's screen said "up 6
            // min" a minute after it was started again: Agent Armada, 2026-12-04.)
            let started = match (replay_started_ms, info.started_ms) {
                (Some(read), Some(said)) => Some(read.max(said)),
                (read, said) => read.or(said),
            };
            if let Some(t) = started
                && now_ms >= t
            {
                parts.push(olo_kit::ago::age(Duration::from_millis(now_ms - t), |a| tr!("up {}", stats::span(a.as_millis() as u64))));
            }
        }
        if action_count > 0 {
            parts.push(olo_kit::words::count(action_count as u64, "1 action", "{n} actions"));
        }
        if show_size
            && info.is_running()
            && let Some((w, h)) = info.size
        {
            parts.push(format!("{w} × {h}"));
        }
        parts
    }

    #[cfg(test)]
    fn header_subtitle(&self, actions: usize, last_action_ms: Option<u64>, replay_started_ms: Option<u64>, now_ms: u64) -> String {
        self.header_subtitle_parts(actions, last_action_ms, replay_started_ms, now_ms, true).join(" · ")
    }

    /// Whether the Live well should show the neutral barber-pole loading view
    /// (`Opening <display_name>…`) instead of an explicit status/error line.
    fn is_live_loading(&self, has_shot: bool) -> bool {
        let Some(info) = &self.info else { return false };
        info.is_running()
            && !info.capabilities.host_disconnected
            && !has_shot
            && self.failure.is_none()
            && matches!(self.live_status, LiveStatus::Connecting | LiveStatus::Streaming | LiveStatus::Reconnecting)
    }

    fn loading_label(&self) -> String {
        let Some(info) = &self.info else { return tr!("Opening…").to_owned() };
        match &self.live_status {
            LiveStatus::Reconnecting => match screen_host_label(info) {
                Some(host) => tr!("Reconnecting to {}…", host),
                None => tr!("Opening {}…", info.display_name()),
            },
            _ => tr!("Opening {}…", info.display_name()),
        }
    }

    /// Whether a cached replay action `a` (from a replay holding `replay_len`
    /// actions) is still the newest known action for this screen's observed
    /// metadata (B.9 / Astra #30: never label a suspended replay's older action
    /// as "Latest" after newer remote activity has arrived).
    fn latest_action_is_current(&self, a: &history::Action, replay_len: usize) -> bool {
        let Some(info) = &self.info else { return true };
        let a_ts = a.at.saturating_add(a.ms);
        if let Some(lu) = info.last_used_ms
            && lu > a_ts
        {
            return false;
        }
        if let Some(n) = info.actions
            && n > replay_len
        {
            return false;
        }
        true
    }

    /// When the Live footer bar should show `Latest: <mono-command><suffix>`,
    /// returns `(command, suffix)` so the command alone renders in the
    /// monospace face while `"Latest: "` and `" · <ago>"` (with both spaces)
    /// render in the proportional UI face.
    ///
    /// Shown on Live, while Loading (as soon as known), and when Disconnected
    /// (last known action in secondary ink — Opus 4).
    fn live_latest_runs(&self, latest_action: Option<&history::Action>, now_ms: u64) -> Option<(String, String)> {
        let disconnected = self.info.as_ref().is_some_and(|i| i.capabilities.host_disconnected);
        if !disconnected {
            if self.controlling || self.control_pending || self.control_note.is_some() || self.failure.is_some() {
                return None;
            }
            if let Some(info) = &self.info
                && !info.capabilities.can_control
                && info.capabilities.control_disabled_reason.is_some()
            {
                return None;
            }
            if matches!(&self.live_status, LiveStatus::Reconnecting | LiveStatus::Warning(_) | LiveStatus::Message(_) | LiveStatus::Disconnected(_))
                && !matches!(&self.live_status, LiveStatus::Warning(s) | LiveStatus::Message(s) | LiveStatus::Disconnected(s) if s.is_empty())
            {
                return None;
            }
        }
        let a = latest_action?;
        let what = replay::command(a);
        let mark = if a.error.is_some() { "  ✗" } else { "" };
        // Agy-look #6: symmetric spacing around `·` so monospace closing quotes never hug the dot.
        Some((what, format!("{mark}  ·  {}", stats::ago(a.at.saturating_add(a.ms), now_ms))))
    }

    fn live_placeholder(&self) -> String {
        if let Some(err) = &self.failure {
            return err.clone();
        }
        match &self.live_status {
            LiveStatus::Connecting | LiveStatus::Streaming => tr!("Connecting…").to_owned(),
            LiveStatus::Reconnecting => tr!("Reconnecting…").to_owned(),
            LiveStatus::Warning(msg) => msg.clone(),
            LiveStatus::Message(msg) => msg.clone(),
            LiveStatus::Disconnected(msg) => msg.clone(),
        }
    }

    fn live_status_line(&self, replay: Option<&Replay>) -> (String, bool) {
        if self.controlling {
            if let LiveStatus::Warning(msg) = &self.live_status
                && !msg.is_empty()
            {
                return (tr!("You have control — {}", msg), true);
            }
            // (Short enough for the pane at its usual width: "…go to this scre…".)
            return (tr!("You have control of this screen’s pointer and keys.").to_owned(), true);
        }
        if self.control_pending {
            return (tr!("Taking Control…").to_owned(), false);
        }
        if let Some(info) = &self.info
            && !info.capabilities.can_control
            && let Some(reason) = &info.capabilities.control_disabled_reason
        {
            return (reason.clone(), false);
        }
        if let Some(note) = &self.control_note {
            return (note.clone(), false);
        }
        if let Some(err) = &self.failure {
            return (err.clone(), false);
        }
        match &self.live_status {
            LiveStatus::Reconnecting => return (tr!("Reconnecting…").to_owned(), false),
            LiveStatus::Warning(msg) if !msg.is_empty() => return (msg.clone(), false),
            LiveStatus::Message(msg) if !msg.is_empty() => return (msg.clone(), false),
            LiveStatus::Disconnected(msg) if !msg.is_empty() => return (msg.clone(), false),
            _ => {}
        }
        // Local screens follow the log even on Live. Never show the reader's
        // error here. It may include the path to a private recording.
        if self.info.as_ref().is_some_and(|info| info.id.is_local()) {
            let Some(replay) = replay.filter(|r| r.loaded()) else {
                return (tr!("Reading the history…").to_owned(), false);
            };
            if replay.unavailable().is_some() {
                return (tr!("{}: {}", tr!("History"), tr!("Unavailable")), false);
            }
        }
        // A newer action may be known before its command arrives. Remote
        // screens first fetch their log when History or Stats opens.
        if self.info.as_ref().is_some_and(|i| i.actions.unwrap_or(0) > 0 || i.last_used_ms.is_some()) || replay.is_some_and(|r| !r.actions().is_empty()) {
            (String::new(), false)
        } else {
            (tr!("No actions yet").to_owned(), false)
        }
    }

    fn can_export_selection(&self, selection_has_gaps: bool) -> bool {
        !selection_has_gaps || self.info.as_ref().is_some_and(|i| i.capabilities.can_export_discontiguous)
    }

    fn menu_state(&self, replay_loaded: bool, has_actions: bool, playing: bool, exporting: bool, has_frames: bool, live_has_shot: bool) -> ScreenMenuState {
        let Some(info) = &self.info else { return ScreenMenuState::default() };
        let disconnected = info.capabilities.host_disconnected;
        let running = info.is_running();
        let shown_tab = self.shown_tab();
        let has_history = shown_tab == Tab::History && replay_loaded && has_actions;
        let can_screenshot = !disconnected && if shown_tab == Tab::Live { live_has_shot || (replay_loaded && has_frames) } else { replay_loaded && has_frames };
        // Finding 24: gate Take Control on first live frame ONLY for remote
        // sources so local screens retain their menu/shortcut from History.
        let remote_ready = info.id.is_local() || live_has_shot || self.controlling;
        ScreenMenuState {
            has_screen: true,
            running,
            shown_tab,
            has_history,
            playing,
            can_export: !disconnected && replay_loaded && !exporting && has_actions,
            can_screenshot,
            can_clear: !disconnected && !running,
            can_control: self.visible && !disconnected && running && info.capabilities.can_control && remote_ready,
            controlling: self.controlling,
            can_move_windows: !disconnected && running && info.capabilities.can_move_windows,
            giving: self.giving,
            busy: self.busy,
            can_airplay: !disconnected && running && info.capabilities.can_airplay,
        }
    }
}

impl Drop for PaneState {
    fn drop(&mut self) {
        self.stop_controlling();
        for ex in self.exports.values() {
            ex.cancel.cancel();
        }
        self.cancel_all_shots();
    }
}

/// Internal messages delivered from background workers via `cx.messenger()`
/// (`pub` because `View::Message` on `pub struct ScreenPane` requires it).
pub enum PaneMsg {
    /// Wake the UI to pull the single latest RGBA frame from `pending_live`
    /// (coalesced so a busy UI never accumulates a backlog of pictures).
    LiveFrameReady,
    /// The Live picture well painted at a new drawn width (updates host zoom %).
    LiveSized,
    LiveScale {
        watch: u64,
        conn_gen: u64,
        capture: Option<CaptureGeneration>,
        scale: f64,
    },
    /// A frame shown live: watch `watch`'s, connection generation `conn_gen`.
    LiveDmabuf {
        watch: u64,
        conn_gen: u64,
        capture: CaptureGeneration,
        buffer: ExternalBuffer,
    },
    /// The window's compositor didn't take the layout of this
    /// `LiveDmabuf`'s frame.
    LiveRefused {
        watch: u64,
        conn_gen: u64,
        capture: CaptureGeneration,
    },
    LiveStatus {
        watch: u64,
        conn_gen: u64,
        status: LiveStatus,
    },
    LiveControl {
        watch: u64,
        held: bool,
        reason: Option<String>,
    },
    LocalControl {
        attempt: u64,
        binding: u64,
        revision: u64,
        source: Arc<dyn ScreenSource>,
        result: Result<screens::LaunchIdentity, String>,
    },
    LiveFailed {
        watch: u64,
        conn_gen: u64,
        capture: Option<CaptureGeneration>,
        message: String,
    },
    Started {
        id: ScreenId,
        binding: u64,
        result: Box<Result<ScreenInfo, String>>,
    },
    Stopped {
        id: ScreenId,
        source: Arc<dyn ScreenSource>,
        started: Option<u64>,
        launch: Option<screens::LaunchIdentity>,
        binding: u64,
        result: Result<(), String>,
    },
    ClearChecked {
        id: ScreenId,
        source: Arc<dyn ScreenSource>,
        binding: u64,
        result: Result<Option<u64>, String>,
    },
    Cleared(ScreenId, Arc<dyn ScreenSource>, Result<(), String>),
    Renamed(ScreenId, Arc<dyn ScreenSource>, u64, Option<String>, Result<(), String>),
    /// The person's display-workspaces (display, index, name), where a
    /// screen's windows can be given.
    Spaces(u64, Result<Vec<(String, u32, String)>, String>),
    /// A screen's windows given to the person and the chosen workspace's label.
    Given {
        id: ScreenId,
        binding: u64,
        launch: Option<screens::LaunchIdentity>,
        label: Option<String>,
        result: Result<moving::Outcome, String>,
    },
    /// Where the history's video goes (the file panel's answer), carrying the
    /// screen, source, and selected action indices captured when opening the
    /// panel so later selection or filter changes cannot redirect the export.
    ExportTo {
        id: ScreenId,
        source: Arc<dyn ScreenSource>,
        part: Option<Vec<usize>>,
        path: PathBuf,
        zoom: usize,
    },
    ExportProgress {
        id: ScreenId,
        done: f32,
    },
    Exported {
        id: ScreenId,
        result: Result<PathBuf, String>,
    },
    /// A picture of the screen at the time shown saved (or why not).
    Shot(u64, Result<PathBuf, String>),
    /// Grace timer elapsed while hidden (`!self.state.visible`): release the live
    /// stream handle so hidden panes do not hold remote SSH channels open.
    HideGraceElapsed(u64),
}

struct QueuedPicture {
    watch: u64,
    conn_gen: u64,
    capture: Option<CaptureGeneration>,
    shot: Arc<Shot>,
}

/// Single-slot mailbox holding the newest RGBA frame from `watch_live`.
type PendingLiveFrame = Arc<Mutex<Option<QueuedPicture>>>;

/// Tracks displayed vs retired `(watch, conn_gen)` so an asynchronous
/// `Reconnecting` status for a retired generation never wipes a newer
/// connection's first keyframe (Final pass B.1 / Astra #5, #10).
#[derive(Debug, Default)]
struct LiveGenTracker {
    shown: Option<(u64, u64)>,
    retired: Option<(u64, u64)>,
}

impl LiveGenTracker {
    fn reset(&mut self) {
        self.shown = None;
        self.retired = None;
    }

    /// Clear `pending_live` only if it holds a frame from `watch` with
    /// `gen <= retired_gen`. Returns `(clear_displayed, newer_already_shown)`.
    fn retire(&mut self, pending_live: &PendingLiveFrame, watch: u64, retired_gen: u64) -> (bool, bool) {
        {
            let mut slot = pending_live.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|picture| picture.watch == watch && picture.conn_gen <= retired_gen) {
                *slot = None;
            }
        }
        let prev = self.retired.filter(|(w, _)| *w == watch).map_or(0, |(_, g)| g);
        self.retired = Some((watch, prev.max(retired_gen)));
        match self.shown {
            Some((w, g)) if w == watch && g > retired_gen => (false, true),
            _ => {
                self.shown = None;
                (true, false)
            }
        }
    }

    fn is_retired(&self, watch: u64, conn_gen: u64) -> bool {
        self.retired.is_some_and(|(w, rg)| w == watch && conn_gen <= rg)
    }

    /// Accept an incoming frame for `(watch, conn_gen)` iff its generation has
    /// not already been retired.
    fn accept_frame(&mut self, watch: u64, conn_gen: u64) -> bool {
        if self.is_retired(watch, conn_gen) {
            return false;
        }
        self.shown = Some((watch, conn_gen));
        true
    }
}

/// Reusable single-screen view embedded by `apps/screen` (and designed for
/// `apps/rex`).
///
/// Hosts that mount and unmount [`ScreenPane`] inside a long-lived window
/// should call [`ScreenPane::stop_all`] before dropping the child so any
/// compositor-side GPU external buffer key is cleared immediately.
pub struct ScreenPane {
    state: PaneState,
    me: Messenger<PaneMsg>,
    /// Width of the pane's outer box, set by the host via [`ScreenPane::set_width`]
    /// or [`ScreenPane::set_size`] (falls back to viewport width if unset).
    width: Option<f32>,
    /// Height of the pane's outer box, set by the host via [`ScreenPane::set_size`]
    /// (falls back to viewport height if unset).
    height: Option<f32>,
    /// Optional host-provided overflow menu items (`(label, command)`) surfaced
    /// in the header's `Screen ▾` menu when the host hides its own top strip on
    /// short tiles (Opus #1).
    host_overflow: Vec<(SharedString, SharedString)>,
    #[allow(clippy::type_complexity)]
    host_overflow_cb: Option<std::rc::Rc<dyn Fn(&str, &mut WindowCx)>>,
    pending_take_control: bool,
    /// Whether Start/Stop header buttons delegate to the host via
    /// [`ScreenPaneEvent::StartRequested`] / [`ScreenPaneEvent::StopRequested`]
    /// (used by Agent Screens to honour sidebar multi-selection and its shared
    /// busy guard).
    host_lifecycle: bool,
    /// Whether this pane is hosted inside a terminal-style window whose command
    /// shortcuts arrive with an added Shift (`MenuBar::raw`).
    raw_shortcuts: bool,
    /// Host-provided physical command-key predicate (e.g. `keymap::command_held`
    /// in Rex) so `ScreenPane::key` matches `RexWindow` and never swallows Left
    /// `Ctrl+Shift+K` on Mac/BeOS profiles (Astra #25 / Neon #2).
    #[allow(clippy::type_complexity)]
    raw_command_check: Option<std::rc::Rc<dyn Fn(&Keystroke) -> bool>>,
    /// Optional host callback invoked once whenever `PictureWell` paints at a
    /// different width so status-bar zoom `%` matches the drawn rectangle exactly (Opus #13).
    #[allow(clippy::type_complexity)]
    live_scale_cb: Option<std::rc::Rc<dyn Fn(&mut WindowCx)>>,
    /// Monotonic counter incremented on every `set_source` replacement so open
    /// Stop / Clear confirmation dialogs expire if the source/connection is replaced (Astra #1).
    source_binding_gen: u64,
    clear_check_binding: Option<u64>,
    workspace_request: Option<u64>,
    /// When true, the host renders the `Screen ▾` menu button in its own narrow
    /// breadcrumb strip (`tile-v-third`), so the pane header omits its action
    /// button row to save ~32 pt height and give the title/subtitle full width (Opus #3).
    hide_header_actions: bool,
    /// Whether a running screen on the Live tab is shown alone in a cramped pane: the
    /// host's to ask, where something of its own names the screen ([`LIVE_ONLY_H`]).
    live_only_when_cramped: bool,
    beside_sheet: bool,
    host_insets: bool,
    /// Whether the header subtitle includes `· W × H` (`true` for standalone
    /// Agent Screens; `false` when embedded in Rex which displays size + zoom
    /// in its status bar — Opus Minor).
    show_header_size: bool,
    /// The screen the Live tab shows, being watched `(id, watch_seq, paused, handle)`.
    watching: Option<(ScreenId, u64, bool, Box<dyn LiveHandle>)>,
    /// Grace window before tearing down a paused live stream while `!visible`
    /// (default 5 s; configurable for deterministic tests).
    hide_close_delay: Duration,
    /// Active one-shot timer scheduled while `!visible` with `watching.is_some()`.
    hide_close_timer: Option<olo_kit::TimerId>,
    /// Generation counter cancelling stale `HideGraceElapsed` messages.
    hide_close_gen: u64,
    /// Single-slot mailbox holding only the newest RGBA frame from `watch_live`
    /// so a behind UI never queues older frames.
    pending_live: PendingLiveFrame,
    live_frame_queued: Arc<AtomicBool>,
    live_gen: LiveGenTracker,
    /// The modifiers the window's compositor takes BGRx dmabufs with
    /// (empty: frames can't be shown live; `OLO_SCREEN_PICTURES` set:
    /// pictures taken anyway, to compare).
    modifiers: Vec<u64>,
    live: Child<PictureWell>,
    /// The Live picture's place, as its well last drew it.
    live_at: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    live_focus: FocusHandle,
    /// The pointer is over the picture's place.
    live_hovered: bool,
    /// The chosen screen's history, followed as it grows.
    replay: Option<Child<Replay>>,
    stats_scroll: ScrollHandle,
    /// The chosen screen's Passwords tab (made when first shown).
    shares: Option<(String, Child<Shares>)>,
    passwords_scroll: ScrollHandle,
    /// The chosen screen's name being changed: its field in the header.
    renaming: Option<Child<TextField>>,
    /// Where the header's title was drawn (a click there renames).
    title_at: std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>,
}

impl ScreenPane {
    pub fn new(initial_tab: Tab, cx: &mut Cx<Self>) -> ScreenPane {
        let me = cx.messenger();
        let me_sized = me.clone();
        let live = cx.new_view(|cx| {
            let mut well = PictureWell::new("Screen", cx);
            well.set_on_sized(move || {
                let _ = me_sized.send(PaneMsg::LiveSized);
            });
            well
        });
        let live_at = live.read(cx).shown_at();
        let modifiers = if std::env::var_os("OLO_SCREEN_PICTURES").is_some() { Vec::new() } else { olo_kit::external_modifiers(XRGB8888) };
        ScreenPane {
            state: PaneState::new(initial_tab),
            me,
            width: None,
            height: None,
            host_overflow: Vec::new(),
            host_overflow_cb: None,
            pending_take_control: false,
            host_lifecycle: false,
            raw_shortcuts: false,
            raw_command_check: None,
            live_scale_cb: None,
            source_binding_gen: 0,
            clear_check_binding: None,
            workspace_request: None,
            hide_header_actions: false,
            live_only_when_cramped: false,
            beside_sheet: false,
            host_insets: false,
            show_header_size: true,
            watching: None,
            hide_close_delay: Duration::from_secs(5),
            hide_close_timer: None,
            hide_close_gen: 0,
            pending_live: Arc::new(Mutex::new(None)),
            live_frame_queued: Arc::new(AtomicBool::new(false)),
            live_gen: LiveGenTracker::default(),
            modifiers,
            live,
            live_at,
            live_focus: FocusHandle::new(),
            live_hovered: false,
            replay: None,
            stats_scroll: ScrollHandle::new(),
            shares: None,
            passwords_scroll: ScrollHandle::new(),
            renaming: None,
            title_at: Default::default(),
        }
    }

    /// Delegate header Start Screen / Stop Screen… clicks to the host via
    /// [`ScreenPaneEvent::StartRequested`] / [`ScreenPaneEvent::StopRequested`].
    pub fn set_host_lifecycle(&mut self, enabled: bool) {
        self.host_lifecycle = enabled;
    }

    /// Match terminal-style shifted command shortcuts (when embedded inside a
    /// terminal app such as Rex).
    pub fn set_raw_shortcuts(&mut self, raw: bool) {
        self.raw_shortcuts = raw;
    }

    /// Supply a physical command-key check for raw-mode terminal hosts (such as
    /// Rex's `keymap::command_held`) so Left `Ctrl+Shift+K` passes through to
    /// controlled screens on Mac/BeOS profiles (Astra #25 / Neon #2).
    pub fn set_physical_command_check(&mut self, check: impl Fn(&Keystroke) -> bool + 'static) {
        self.raw_command_check = Some(std::rc::Rc::new(check));
    }

    /// Register a callback invoked once whenever the Live picture well paints at
    /// a new drawn width so a host status bar refreshes its rounded zoom `%` (Opus #13).
    pub fn on_live_scale_changed(&mut self, cb: impl Fn(&mut WindowCx) + 'static) {
        self.live_scale_cb = Some(std::rc::Rc::new(cb));
    }

    /// Hide the pane header's action button row when the host surfaces
    /// `Screen ▾` in its own narrow breadcrumb strip (`tile-v-third`, Opus #3).
    pub fn set_hide_header_actions(&mut self, hide: bool, cx: &mut Cx<Self>) {
        if self.hide_header_actions != hide {
            self.hide_header_actions = hide;
            cx.invalidate();
        }
    }

    /// Show a running screen on the Live tab alone, with no header and no tabs, while the
    /// pane is under [`LIVE_ONLY_H`] high or [`LIVE_ONLY_W`] wide: for a host that names the
    /// screen itself meanwhile (Agent Armada, while Fill Password…'s sheet is open beside or
    /// under it). Off, as it is unless asked, a cramped pane keeps what it can of them.
    pub fn set_live_only_when_cramped(&mut self, live_only: bool, cx: &mut Cx<Self>) {
        if self.live_only_when_cramped != live_only {
            self.live_only_when_cramped = live_only;
            cx.invalidate();
        }
    }

    /// Use the host's margins around the header and tabs. By default the
    /// pane leaves room around itself, as it does in a separate window.
    pub fn set_host_insets(&mut self, supplied: bool, cx: &mut Cx<Self>) {
        if self.host_insets != supplied {
            self.host_insets = supplied;
            cx.invalidate();
        }
    }

    /// A sheet beside the pane already leaves a gutter. A stopped screen
    /// can give its tabs the outer margins before shortening any names.
    pub fn set_beside_sheet(&mut self, beside: bool, cx: &mut Cx<Self>) {
        if self.beside_sheet != beside {
            self.beside_sheet = beside;
            cx.invalidate();
        }
    }

    /// Control whether the header subtitle includes `· W × H` (set `false` when
    /// the host displays dimensions and zoom in a status bar — Opus Minor).
    pub fn set_show_header_size(&mut self, show: bool, cx: &mut Cx<Self>) {
        if self.show_header_size != show {
            self.show_header_size = show;
            cx.invalidate();
        }
    }

    /// History's speed choices, shared by the transport and its host's menu.
    pub const PLAYBACK_SPEEDS: &'static [&'static str] = &replay::SPEEDS;

    pub fn playback_speed(&self, cx: &WindowCx) -> Option<usize> {
        self.replay.as_ref().map(|r| r.read(cx).speed())
    }

    pub fn set_playback_speed(&mut self, index: usize, cx: &mut Cx<Self>) {
        if self.shown_tab() == Tab::History && let Some(r) = &self.replay {
            r.update(cx, |r, cx| r.set_speed(index, cx));
        }
    }

    /// Whether History has an active filter, or None while its filters are hidden.
    pub fn history_filtered(&self, cx: &WindowCx) -> Option<bool> {
        if self.shown_tab() != Tab::History {
            return None;
        }
        self.replay.as_ref()?.read(cx).filtered(cx)
    }

    /// Whether a text field inside this pane (inline rename or History search)
    /// currently owns keyboard focus so global shortcuts like `⌘K` don't steal typing (Neon #8.4).
    pub fn is_editing_text(&self, cx: &WindowCx) -> bool {
        self.renaming.is_some() || self.replay.as_ref().is_some_and(|r| r.read(cx).is_search_focused(cx))
    }

    /// Open the full `Screen ▾` overflow menu at `at` (used when a narrow host
    /// breadcrumb bar hosts the `Screen ▾` button in `tile-v-third` — Opus #3).
    pub fn open_screen_menu_at(&mut self, at: Point<Pixels>, cx: &mut Cx<Self>) {
        self.learn_spaces(cx);
        let mut menu = self.overflow_menu(true, true, true, true, cx);
        olo_kit::menu::resolve(std::slice::from_mut(&mut menu), self.raw_shortcuts);
        self.open_bound_menu(menu, at, Self::run_overflow_command, cx);
    }

    /// Detach active Take Control on the UI thread for an external host Stop
    /// worker (e.g. Rex's Activity sidebar Stop confirmation — Astra #15 / Neon #4).
    ///
    /// Verifies the pane is still bound to `(id, expected_started)` before
    /// detaching held keys/buttons (`detach_control_for_worker`), emits
    /// `ScreenPaneEvent::Controlling(id, false)` if control was active, and still
    /// returns `Some((source, Vec::new()))` when bound to that session even if an
    /// alert already triggered an async release on deactivation, so the worker's
    /// `release_control_and_wait` awaits any in-flight `pending_release`.
    pub fn detach_control_for_stop(
        &mut self,
        id: &ScreenId,
        expected_started: Option<u64>,
        expected_launch: Option<screens::LaunchIdentity>,
        cx: &mut Cx<Self>,
    ) -> Option<(Arc<dyn ScreenSource>, Vec<SyntheticEvent>)> {
        let cur_src = self.state.source().cloned()?;
        if !self.state.matches_captured_stop(id, &cur_src, expected_started, expected_launch) {
            return None;
        }
        self.pending_take_control = false;
        let (was_controlling, pending) = self.state.detach_control_for_worker();
        if was_controlling {
            cx.emit(ScreenPaneEvent::Controlling(id.clone(), false));
        }
        cx.invalidate();
        pending.or(Some((cur_src, Vec::new())))
    }

    /// Set the screen source shown by this pane (`None` shows nothing).
    pub fn set_source(&mut self, source: Option<Arc<dyn ScreenSource>>, cx: &mut Cx<Self>) {
        let was_controlling = self.state.controlling();
        let prev_id = self.state.screen_id().cloned();
        let next_id = source.as_ref().map(|s| s.id().clone());
        let next_source = source.clone();
        let changed = self.state.set_source(source);
        if was_controlling
            && !self.state.controlling()
            && let Some(id) = prev_id.clone()
        {
            cx.emit(ScreenPaneEvent::Controlling(id, false));
        }
        if changed {
            self.source_binding_gen = self.source_binding_gen.wrapping_add(1);
            self.pending_take_control = false;
            if prev_id != next_id {
                self.passwords_scroll = ScrollHandle::new();
            }
            // (Another screen or source instance chosen: abandon rename and live
            // stream before binding the new source. Preserve cached `Replay`
            // read-only when rebinding the SAME screen across disconnect/reconnect
            // — Final pass B.6 / Astra #10, #13, #28.)
            self.renaming = None;
            self.cancel_hide_timer(cx);
            self.watching = None;
            self.forget_live(cx);
            if prev_id.is_some()
                && prev_id == next_id
                && let (Some(r), Some(src)) = (&self.replay, next_source)
            {
                r.update(cx, |r, cx| r.rebind_source(src, cx));
            } else {
                self.replay = None;
            }
            self.learn_spaces(cx);
        }
        self.sync_watch(cx);
        self.sync_history(cx);
        cx.invalidate();
    }

    /// Bind a new [`ScreenSource`], dropping cached `Replay` even if the logical
    /// [`ScreenId`] matches (used when a host instance is replaced under the same
    /// key so the old host's history is never shown under the new host — Astra #16).
    pub fn set_source_fresh(&mut self, source: Option<Arc<dyn ScreenSource>>, cx: &mut Cx<Self>) {
        self.replay = None;
        self.set_source(source, cx);
    }

    /// Update metadata for the currently shown screen (state, size, title,
    /// capabilities) without rebuilding the pane or history follower.
    pub fn update_info(&mut self, info: ScreenInfo, cx: &mut Cx<Self>) {
        let was_controlling = self.state.controlling();
        let id = info.id.clone();
        if !self.state.update_info(info) {
            return;
        }
        if was_controlling && !self.state.controlling() {
            cx.emit(ScreenPaneEvent::Controlling(id, false));
        }
        self.sync_watch(cx);
        self.sync_history(cx);
        cx.invalidate();
    }

    /// Set the outer width allocated to this pane by its host layout.
    pub fn set_width(&mut self, width: f32, cx: &mut Cx<Self>) {
        if self.width != Some(width) {
            self.width = Some(width);
            cx.invalidate();
        }
    }

    /// Set the outer `(width, height)` allocated to this pane by its host layout.
    pub fn set_size(&mut self, width: f32, height: f32, cx: &mut Cx<Self>) {
        if self.width != Some(width) || self.height != Some(height) {
            self.width = Some(width);
            self.height = Some(height);
            cx.invalidate();
        }
    }

    /// Register host-supplied overflow actions shown inside the header's
    /// `Screen ▾` menu (used when the host hides its breadcrumb strip on short
    /// horizontal tiles so actions remain reachable without stealing height).
    pub fn set_host_overflow(&mut self, actions: Vec<(SharedString, SharedString)>, on_action: impl Fn(&str, &mut WindowCx) + 'static, cx: &mut Cx<Self>) {
        let changed = self.host_overflow != actions;
        self.host_overflow = actions;
        self.host_overflow_cb = Some(std::rc::Rc::new(on_action));
        if changed {
            cx.invalidate();
        }
    }

    /// Clear any host-supplied overflow actions.
    pub fn clear_host_overflow(&mut self, cx: &mut Cx<Self>) {
        if !self.host_overflow.is_empty() || self.host_overflow_cb.is_some() {
            self.host_overflow.clear();
            self.host_overflow_cb = None;
            cx.invalidate();
        }
    }

    /// Current Live picture fit scale (`drawn_width / logical_screen_width`),
    /// reading the actual drawn image rectangle from [`PictureWell`] after well
    /// padding (falling back to the analytical layout estimate only before the
    /// first paint) so status bars match the rendered preview to ±0.5% (Opus #13).
    pub fn live_fit_scale(&self) -> Option<f32> {
        let (sw, sh) = self.state.live_logical_size();
        if sw <= 0.0 || sh <= 0.0 || !self.state.is_running() || self.state.shown_tab() != Tab::Live {
            return None;
        }
        if let Some(pic) = self.live_at.get() {
            let ratio = f32::from(pic.size.width) / (sw as f32);
            if ratio.is_finite() && ratio > 0.0 {
                return Some(ratio);
            }
        }
        if let (Some(pane_w), Some(pane_h)) = (self.width, self.height) {
            return analytical_live_fit_scale(pane_w, pane_h, self.hide_header_actions, self.live_only_when_cramped, self.host_insets, sw as f32, sh as f32);
        }
        None
    }

    /// Whether the Live well currently holds a displayed frame (RGBA or dmabuf).
    pub fn live_has_shot(&self, cx: &WindowCx) -> bool {
        self.live.read(cx).has_shot()
    }

    /// Mark whether the host is performing a screen start/stop operation so the
    /// header's Start Screen button stays disabled.
    pub fn set_busy(&mut self, busy: bool, cx: &mut Cx<Self>) {
        if self.state.busy() != busy {
            self.state.set_busy(busy);
            cx.invalidate();
        }
    }

    pub fn screen_id(&self) -> Option<&ScreenId> {
        self.state.screen_id()
    }

    pub fn info(&self) -> Option<&ScreenInfo> {
        self.state.info()
    }

    pub fn tab(&self) -> Tab {
        self.state.tab()
    }

    pub fn shown_tab(&self) -> Tab {
        self.state.shown_tab()
    }

    pub fn set_tab(&mut self, tab: Tab, cx: &mut Cx<Self>) {
        if tab != Tab::Live {
            self.pending_take_control = false;
        }
        let id = self.state.screen_id().cloned();
        let released = self.state.set_tab(tab);
        if released && let Some(id) = id {
            cx.emit(ScreenPaneEvent::Controlling(id, false));
        }
        self.sync_watch(cx);
        self.sync_history(cx);
        cx.emit(ScreenPaneEvent::TabChanged(tab));
        cx.invalidate();
    }

    /// Tell the pane whether it is currently visible (e.g. its host window or
    /// sidebar panel is shown). When `false`, the live stream is paused
    /// immediately (and closed after the hide grace window to free remote
    /// channels), any lazy remote history stream is closed (unless exporting),
    /// and Take Control is released until visible again.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Cx<Self>) {
        if self.state.visible == visible {
            return;
        }
        if !visible {
            self.pending_take_control = false;
        }
        let id = self.state.screen_id().cloned();
        let released = self.state.set_visible(visible);
        if released && let Some(id) = id {
            cx.emit(ScreenPaneEvent::Controlling(id, false));
        }
        self.sync_watch(cx);
        self.sync_history(cx);
        if visible {
            cx.invalidate();
        }
    }

    /// Override the grace delay before a hidden pane closes its paused live
    /// stream handle (default 5 s; set to a small value or `Duration::ZERO` in
    /// tests).
    pub fn set_hide_close_delay(&mut self, delay: Duration) {
        self.hide_close_delay = delay;
    }

    /// Immediately drop the live stream handle and clear the live buffer
    /// without touching active video exports or cached replay history (used
    /// when leaving a host or hiding the window).
    pub fn release_live_now(&mut self, cx: &mut Cx<Self>) {
        self.cancel_hide_timer(cx);
        if self.watching.take().is_some() {
            self.forget_live(cx);
        }
    }

    fn cancel_hide_timer(&mut self, cx: &mut Cx<Self>) {
        self.hide_close_gen = self.hide_close_gen.wrapping_add(1);
        if let Some(timer) = self.hide_close_timer.take() {
            cx.cancel(timer);
        }
    }

    pub fn controlling(&self) -> bool {
        self.state.controlling()
    }

    /// One-shot Take Control request: takes control immediately if the screen is
    /// local or already has a live picture; otherwise arms a single attempt on the
    /// very first incoming live frame (cleared on stop_controlling, tab change,
    /// hide, or source switch — Astra #4 / Neon #3).
    pub fn request_control_when_ready(&mut self, cx: &mut Cx<Self>) {
        if !self.state.visible {
            self.pending_take_control = false;
            return;
        }
        let Some(info) = self.state.info() else {
            self.pending_take_control = false;
            return;
        };
        if !info.is_running() || !info.capabilities.can_control || info.capabilities.host_disconnected {
            self.pending_take_control = false;
            return;
        }
        if info.id.is_local() || self.live.read(cx).has_shot() || self.state.controlling() {
            self.pending_take_control = false;
            self.take_control(cx);
        } else {
            self.pending_take_control = true;
        }
    }

    pub fn stop_controlling(&mut self, cx: &mut Cx<Self>) {
        self.pending_take_control = false;
        let id = self.state.screen_id().cloned();
        let pending = self.state.control_pending;
        let was_controlling = self.state.stop_controlling();
        if was_controlling && let Some(id) = id {
            cx.emit(ScreenPaneEvent::Controlling(id, false));
        }
        if pending || was_controlling {
            cx.invalidate();
        }
    }

    /// Release control, stop any active live/history streams, and unconditionally
    /// clear the compositor's external GPU buffer key (call before closing the
    /// host window, quitting, or unmounting this pane from a long-lived window).
    pub fn stop_all(&mut self, cx: &mut Cx<Self>) {
        self.stop_controlling(cx);
        self.cancel_hide_timer(cx);
        self.state.cancel_all_shots();
        self.watching = None;
        self.forget_live(cx);
        self.replay = None;
    }

    /// Latest action timestamp currently known to `Replay`, for updating a
    /// host sidebar's "last used" column live.
    pub fn latest_used(&self, cx: &WindowCx) -> Option<(ScreenId, u64)> {
        let r = self.replay.as_ref()?.read(cx);
        let at = replay_last_used(r.actions())?;
        Some((r.id().clone(), at))
    }

    /// Snapshot of menu-bar state for the host window.
    pub fn menu_state(&self, cx: &WindowCx) -> ScreenMenuState {
        let (loaded, has_actions, playing, has_frames, has_gaps, discontiguous_blocked) = match &self.replay {
            Some(r) => {
                let r = r.read(cx);
                let has_gaps = r.export_part().is_some_and(|p| export::has_gaps(&p));
                (r.loaded(), !r.actions().is_empty(), r.playing(), r.has_frames(), has_gaps, r.export_discontiguous_blocked())
            }
            None => (false, false, false, false, false, false),
        };
        let exporting = self.state.is_exporting_current();
        let live_has_shot = self.live.read(cx).has_shot();
        let mut ms = self.state.menu_state(loaded, has_actions, playing, exporting, has_frames, live_has_shot);
        if discontiguous_blocked || !self.state.can_export_selection(has_gaps) {
            ms.can_export = false;
        }
        ms
    }

    /// Move Windows To ▸ each of the person's display-workspaces: every
    /// window on the screen there, programs running on (`moving::give`).
    pub fn give_menu(&self) -> Menu {
        let running = self.state.is_running() && self.state.info().is_some_and(|i| i.capabilities.can_move_windows);
        let mut m = Menu::new("Move Windows To");
        let mut last: Option<&str> = None;
        for (output, index, name) in &self.state.spaces {
            if last.is_some_and(|l| l != output) {
                m = m.separator();
            }
            last = Some(output);
            m = m.item(name.clone(), format!("give:{index}:{output}\t{name}")).enabled(running && !self.state.giving);
        }
        if self.state.spaces.is_empty() {
            m = m.item("Your Display", "give-here").enabled(running && !self.state.giving);
        }
        m
    }

    /// Bind the standalone Control menu's popup actions to this screen.
    pub fn bind_control_menu(&self, menu: &mut Menu) {
        fn bind(menu: &mut Menu, binding: &str, control: &str) {
            use olo_kit::menu::MenuItem;

            for item in &mut menu.items {
                match item {
                    MenuItem::Action(action) => {
                        let command = match action.command.as_ref() {
                            "control" => control,
                            command if command == "give-here" || command.starts_with("give:") => command,
                            _ => continue,
                        };
                        action.popup_command = Some(format!("{CONTROL_POPUP_PREFIX}{binding}\t{command}").into());
                    }
                    MenuItem::Submenu(menu) => bind(menu, binding, control),
                    MenuItem::Separator => {}
                }
            }
        }

        if let Some(binding) = self.control_menu_binding() {
            let control = if self.state.controlling() { "stop-controlling" } else { "take-control" };
            bind(menu, &binding, control);
        }
    }

    fn control_menu_binding(&self) -> Option<String> {
        let source = self.state.source()?;
        let launch = source.launch_identity().map(|launch| (launch.pid, launch.started, launch.token));
        serde_json::to_string(&(source.id(), self.source_binding_gen, launch)).ok()
    }

    /// Dispatch a pane-scoped menu or shortcut command. Returns `true` if
    /// recognized and handled.
    pub fn run_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let (command, from_popup) = if let Some(bound) = command.strip_prefix(CONTROL_POPUP_PREFIX) {
            let Some((binding, command)) = bound.split_once('\t') else { return true };
            if self.control_menu_binding().as_deref() != Some(binding) {
                return true;
            }
            (command, true)
        } else {
            (command, false)
        };
        match command {
            "rename" => self.start_rename(cx),
            "start-screen" => self.start_screen(cx),
            "stop-screen" => self.ask_stop(cx),
            "clear" => self.ask_clear(cx),
            "export" => self.ask_export(cx),
            "screenshot" => self.ask_screenshot(cx),
            "tab-live" => {
                if self.state.is_running() {
                    self.set_tab(Tab::Live, cx);
                }
            }
            "tab-history" => self.set_tab(Tab::History, cx),
            "tab-stats" => self.set_tab(Tab::Stats, cx),
            "tab-passwords" => self.set_tab(Tab::Passwords, cx),
            "find" => {
                self.set_tab(Tab::History, cx);
                if let Some(r) = &self.replay {
                    // Once the tab has drawn its search.
                    let r = r.downgrade();
                    cx.on_next_frame(move |cx| r.update(cx, |r, cx| r.focus_search(cx)));
                }
            }
            "clear-search" | "filter-history" if self.shown_tab() == Tab::History => {
                if let Some(r) = &self.replay {
                    r.update(cx, |r, cx| r.history_menu(command, cx));
                }
            }
            "play" | "previous" | "next" | "latest" => {
                if let Some(r) = &self.replay {
                    r.update(cx, |r, cx| match command {
                        "play" => r.play_pause(cx),
                        "previous" => r.step(-1, cx),
                        "next" => r.step(1, cx),
                        _ => r.latest(cx),
                    });
                }
            }
            "control" => {
                if self.state.controlling() || self.state.control_pending {
                    self.stop_controlling(cx);
                } else {
                    self.take_control(cx);
                }
            }
            "take-control" if from_popup => self.take_control(cx),
            "stop-controlling" if from_popup => self.stop_controlling(cx),
            "give-here" => self.give(None, cx),
            c if c.starts_with("give:") => {
                if let Some(place) = workspace_choice(&c["give:".len()..], &self.state.spaces) {
                    self.give(Some(place), cx);
                }
            }
            _ => return false,
        }
        cx.invalidate();
        true
    }

    fn ensure_live_watch_open(&mut self) {
        let Some(id) = self.state.running_screen_id() else { return };
        if self.watching.as_ref().is_some_and(|(cur, _, _, _)| cur == &id) {
            return;
        }
        let Some(source) = self.state.source().cloned() else { return };
        let watch = WATCHES.fetch_add(1, Ordering::Relaxed);
        let me = self.me.clone();
        // A previous watch can still be delivering a picture when its
        // handle drops. Let it finish in its own slot.
        self.pending_live = Arc::new(Mutex::new(None));
        let pending_live = self.pending_live.clone();
        let live_frame_queued = self.live_frame_queued.clone();
        // B.1 (#5, #10): monotonic per-watch connection generation stamped on
        // the sequential delivery thread so a retired generation's `Reconnecting`
        // status can never wipe a newer connection's first keyframe.
        let conn_gen = Arc::new(AtomicU64::new(1));
        let handle = source.watch_live(
            self.modifiers.clone(),
            Box::new(move |ev| {
                let queue_picture = |shot, capture: Option<CaptureGeneration>| {
                    {
                        let mut slot = pending_live.lock().unwrap_or_else(|e| e.into_inner());
                        if capture.as_ref().is_some_and(|capture| !capture.is_current()) {
                            return;
                        }
                        *slot = Some(QueuedPicture { watch, conn_gen: conn_gen.load(Ordering::Acquire), capture, shot });
                    }
                    if !live_frame_queued.swap(true, Ordering::AcqRel) {
                        me.send(PaneMsg::LiveFrameReady);
                    }
                };
                let queue_failure = |message, capture| {
                    me.send(PaneMsg::LiveFailed { watch, conn_gen: conn_gen.fetch_add(1, Ordering::AcqRel), capture, message });
                };
                let queue_scale = |scale, capture| {
                    me.send(PaneMsg::LiveScale { watch, conn_gen: conn_gen.load(Ordering::Acquire), capture, scale });
                };
                match ev {
                    LiveEvent::Capture { generation, event } => match event {
                        CaptureEvent::Dmabuf(mut buffer) => {
                            let conn_gen = conn_gen.load(Ordering::Acquire);
                            let (tell, capture) = (me.clone(), generation.clone());
                            buffer.refused = Some(Arc::new(move |_| {
                                tell.send(PaneMsg::LiveRefused { watch, conn_gen, capture: capture.clone() });
                            }));
                            me.send(PaneMsg::LiveDmabuf { watch, conn_gen, capture: generation, buffer });
                        }
                        CaptureEvent::Rgba(shot) => queue_picture(shot, Some(generation)),
                        CaptureEvent::Scale(scale) => queue_scale(scale, Some(generation)),
                        CaptureEvent::Failed(message) => queue_failure(message, Some(generation)),
                    },
                    LiveEvent::Rgba(shot) => queue_picture(shot, None),
                    LiveEvent::Scale(scale) => queue_scale(scale, None),
                    LiveEvent::Status(status) => {
                        let cg = if matches!(status, LiveStatus::Reconnecting | LiveStatus::Disconnected(_)) { conn_gen.fetch_add(1, Ordering::AcqRel) } else { conn_gen.load(Ordering::Acquire) };
                        me.send(PaneMsg::LiveStatus { watch, conn_gen: cg, status });
                    }
                    LiveEvent::Control { held, reason } => {
                        me.send(PaneMsg::LiveControl { watch, held, reason });
                    }
                    LiveEvent::Failed(message) => queue_failure(message, None),
                }
            }),
        );
        self.watching = Some((id, watch, false, handle));
    }

    /// Watch the chosen running screen when its Live tab is shown; keep the
    /// handle paused while on another tab or hidden so a remote host stops
    /// capturing without tearing down and re-keyframing the stream on every
    /// tab switch. Drop the handle completely whenever switching screens,
    /// stopping, or when the remote host disconnects so a longer outage never
    /// leaves a dead/exhausted stream handle stuck after reconnect (Finding 10).
    fn sync_watch(&mut self, cx: &mut Cx<Self>) {
        let host_disconnected = self.state.info().is_some_and(|i| i.capabilities.host_disconnected);
        let running_id = if host_disconnected { None } else { self.state.running_screen_id() };
        let want_live = self.state.should_watch_live();
        if self.state.visible {
            self.cancel_hide_timer(cx);
        }
        if self.watching.as_ref().map(|(id, _, _, _)| id) != running_id.as_ref() && self.watching.take().is_some() {
            self.cancel_hide_timer(cx);
            self.forget_live(cx);
        }
        if want_live.is_some() && self.watching.as_ref().is_some_and(|(_, _, paused, handle)| *paused && handle.reopen_on_resume()) {
            self.cancel_hide_timer(cx);
            self.watching = None;
            self.forget_live(cx);
        }
        if self.watching.is_none() && want_live.is_some() {
            self.ensure_live_watch_open();
        }
        if let Some((_, _, paused, handle)) = &mut self.watching {
            let should_pause = want_live.is_none();
            if *paused != should_pause {
                *paused = should_pause;
                handle.set_paused(should_pause);
            }
        }
        if !self.state.visible && self.watching.is_some() {
            if self.hide_close_delay.is_zero() {
                self.cancel_hide_timer(cx);
                self.watching = None;
                self.forget_live(cx);
            } else if self.hide_close_timer.is_none() {
                self.hide_close_gen = self.hide_close_gen.wrapping_add(1);
                let hide_gen = self.hide_close_gen;
                self.hide_close_timer = Some(cx.after_do(self.hide_close_delay, move |pane, cx| {
                    pane.told(PaneMsg::HideGraceElapsed(hide_gen), cx);
                }));
            }
        }
        let shape = self.state.info().and_then(|i| i.size).map(|(w, h)| (w as f32, h as f32));
        self.live.update(cx, |w, _| w.set_shape(shape));
    }

    /// Let go of the frames shown live (the compositor's buffers of them
    /// too), once the window is free to be told.
    fn forget_live(&mut self, cx: &mut Cx<Self>) {
        *self.pending_live.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.live_gen.reset();
        self.state.live_pixel_size = None;
        self.state.live_scale = None;
        let key = self.live.read(cx).external_key();
        self.live.update(cx, |w, cx| w.clear(None, cx));
        cx.set_external_buffer(key, None);
    }

    /// Retire ONLY frames belonging to `(watch, <= retired_gen)` so a queued
    /// `Reconnecting` status never erases a newer connection's first keyframe
    /// (Final pass B.1 / Astra #5, #10). Returns `true` if a newer generation
    /// is already displayed.
    fn forget_live_retired(&mut self, watch: u64, retired_gen: u64, cx: &mut Cx<Self>) -> bool {
        let (clear_displayed, newer_shown) = self.live_gen.retire(&self.pending_live, watch, retired_gen);
        if clear_displayed {
            self.state.live_pixel_size = None;
            self.state.live_scale = self.state.live_scale.take().filter(|s| s.capture.as_ref().is_some_and(CaptureGeneration::is_current));
            let key = self.live.read(cx).external_key();
            self.live.update(cx, |w, cx| w.clear(None, cx));
            cx.set_external_buffer(key, None);
        }
        newer_shown
    }

    pub fn take_control(&mut self, cx: &mut Cx<Self>) {
        if !self.state.visible {
            return;
        }
        let Some(info) = self.state.info() else { return };
        if !info.is_running() || !info.capabilities.can_control || info.capabilities.host_disconnected {
            return;
        }
        // Finding 5 & 24: enforce first-frame picture readiness inside
        // `take_control` for remote screens (even if invoked directly via the
        // agent command dispatcher), while letting local screens take control
        // from History/shortcut before Live opens.
        if !info.id.is_local() && !self.live.read(cx).has_shot() && !self.state.controlling() {
            return;
        }
        let id = info.id.clone();
        let prev_tab = self.state.tab();
        // Ensure the live stream exists before asking a remote source for
        // control (remote `set_controlled(true)` writes `Control` over it),
        // without committing the tab switch until acquisition succeeds.
        let result = match self.state.control_candidate().cloned() {
            Some(source) if source.local_control_source().is_some() => self.take_local_control(source),
            _ => {
                self.ensure_live_watch_open();
                self.state.take_control()
            }
        };
        self.apply_control_result(id, prev_tab, result, cx);
    }

    fn take_local_control(&mut self, source: Arc<dyn ScreenSource>) -> Result<ControlAcquire, String> {
        if let Some(failure) = &self.state.failure {
            return Err(failure.clone());
        }
        let local = source.local_control_source().expect("local control source");
        self.state.control_note = None;
        let (attempt, revision) = local.reserve_control()?;
        let binding = self.source_binding_gen;
        let worker_source = source.clone();
        let me = self.me.clone();
        if let Err(error) = std::thread::Builder::new().name("screen-control".into()).spawn(move || {
            let result = worker_source.local_control_source().expect("local control source").acquire_reserved_control(attempt);
            me.send(PaneMsg::LocalControl { attempt, binding, revision, source: worker_source, result });
        }) {
            local.cancel_control_attempt(attempt);
            return Err(error.to_string());
        }
        self.state.control_pending = true;
        self.state.local_control_attempt = Some(attempt);
        self.state.controlled_source = Some(source);
        Ok(ControlAcquire::Pending)
    }

    fn apply_control_result(&mut self, id: ScreenId, prev_tab: Tab, result: Result<ControlAcquire, String>, cx: &mut Cx<Self>) {
        match result {
            Ok(ControlAcquire::Acquired) => {
                if prev_tab != Tab::Live {
                    cx.emit(ScreenPaneEvent::TabChanged(Tab::Live));
                }
                self.sync_watch(cx);
                self.sync_history(cx);
                self.live_focus.focus(cx);
                cx.emit(ScreenPaneEvent::Controlling(id, true));
                cx.invalidate();
            }
            Ok(ControlAcquire::Pending) => {
                self.sync_watch(cx);
                cx.invalidate();
            }
            Ok(ControlAcquire::Noop) => {
                self.sync_watch(cx);
            }
            Err(e) => {
                self.sync_watch(cx);
                self.alert(&tr!("Couldn’t take control: {}", e), cx);
            }
        }
    }

    fn alert(&self, message: &str, cx: &mut Cx<Self>) {
        open_alert(cx, "Agent Screens", "stop", message, &["OK"], |_, _| {});
    }

    fn start_screen(&mut self, cx: &mut Cx<Self>) {
        if self.state.busy() || self.state.is_running() {
            return;
        }
        let Some(source) = self.state.source().cloned() else { return };
        let id = source.id().clone();
        let binding = self.source_binding_gen;
        self.state.set_busy(true);
        let me = self.me.clone();
        std::thread::spawn(move || me.send(PaneMsg::Started { id, binding, result: Box::new(source.start()) }));
        cx.invalidate();
    }

    fn ask_stop(&mut self, cx: &mut Cx<Self>) {
        let Some(info) = self.state.info().filter(|i| i.is_running()).cloned() else { return };
        let Some(source) = self.state.source().cloned() else { return };
        let expected_launch = source.launch_identity().filter(|_| info.id.is_local());
        if source.local_control_source().is_some() && expected_launch.is_none() {
            self.alert(tr!("The screen or its connection changed. Try again."), cx);
            return;
        }
        // Capture BOTH `started` and `last_used` BY VALUE via the strict helper
        // (sends `Some(0)` ONLY for verified-empty history and fails closed on
        // unreadable/unverified local history or unknown remote `started` — Astra #6 / Neon #2).
        let started = source.session_started().or_else(|| info.started_ms.map(|ms| ms / 1000));
        let (replay_lu, replay_actions, replay_verified_empty, replay_unreadable) = match self.replay.as_ref() {
            Some(r) => {
                let r = r.read(cx);
                let unreadable = r.unavailable().is_some();
                let lu = replay_last_used(r.actions());
                let acts = (r.loaded() && !unreadable).then(|| r.actions().len());
                let empty = r.loaded() && !unreadable && r.actions().is_empty();
                (lu, acts, empty, unreadable)
            }
            None => (None, None, false, false),
        };
        if info.id.is_local() && replay_unreadable {
            self.alert(olo_kit::words::tr(STOP_HISTORY_UNREADABLE), cx);
            return;
        }
        let effective_actions = replay_actions.or(info.actions);
        let verified_empty = if info.id.is_local() { replay_verified_empty || info.actions == Some(0) } else { effective_actions.is_none_or(|n| n == 0) };
        let (expected_started, expected_last_used) = match capture_stop_expectations_strict(info.id.is_local(), started, replay_lu, info.last_used_ms, effective_actions, verified_empty) {
            Ok(v) => v,
            Err(msg) => {
                self.alert(&msg, cx);
                return;
            }
        };
        let target = screen_target(info.display_name(), screen_host_label(&info), info.capabilities.show_location);
        let message = stop_confirmation(&target);
        let me = cx.view_ref();
        let id = info.id.clone();
        let captured_gen = self.source_binding_gen;
        open_alert(cx, "Stop Screen", "warning", &message, &["Cancel", "Stop Screen"], move |choice, cx| {
            if *choice != Some(1) {
                return;
            }
            let (source, id) = (source.clone(), id.clone());
            me.update(cx, move |p, cx| {
                // Astra #1: expire confirmation if the source/connection was
                // replaced while the confirmation dialog was open.
                if p.source_binding_gen != captured_gen || !p.state.matches_captured_stop(&id, &source, expected_started, expected_launch) {
                    p.alert(tr!("The screen or its connection changed. Try again."), cx);
                    return;
                }
                // B.2 (#5/#24) & Astra #15 / Neon #4: detach active control once
                // on the UI thread AND still wait on `release_control_and_wait`
                // if opening the alert already started an async release.
                let (was_controlling, pending) = p.state.detach_control_for_worker();
                if was_controlling {
                    cx.emit(ScreenPaneEvent::Controlling(id.clone(), false));
                }
                let release_first = pending.or_else(|| Some((source.clone(), Vec::new())));
                let messenger = p.me.clone();
                std::thread::spawn(move || {
                    // Astra #3: propagate control-release timeout as an error
                    // instead of proceeding with Stop while keys or ControlLock
                    // are still held.
                    let released = release_first.map_or(Ok(()), |(ctrl_src, up)| match expected_launch {
                        Some(launch) => ctrl_src.release_control_for_launch(launch, up),
                        None => ctrl_src.release_control_and_wait(up),
                    });
                    let result = match (released, expected_launch) {
                        (Err(err), _) => Err(err),
                        (Ok(()), Some(launch)) => source.stop_if_launch(launch, expected_last_used),
                        (Ok(()), None) => source.stop_if_expected(expected_started, expected_last_used),
                    };
                    messenger.send(PaneMsg::Stopped { id, source, started: expected_started, launch: expected_launch, binding: captured_gen, result });
                });
                cx.invalidate();
            });
        });
    }

    fn ask_clear(&mut self, cx: &mut Cx<Self>) {
        let Some(info) = self.state.info().filter(|i| !i.is_running()).cloned() else { return };
        let Some(source) = self.state.source().cloned() else { return };
        if info.id.is_local() {
            let binding = self.source_binding_gen;
            if self.clear_check_binding == Some(binding) {
                return;
            }
            self.clear_check_binding = Some(binding);
            let id = info.id.clone();
            let messenger = self.me.clone();
            std::thread::spawn(move || {
                let result = history::last_used_fast_checked_in(&history::root_dir(), &id.name);
                messenger.send(PaneMsg::ClearChecked { id, source, binding, result });
            });
        } else {
            let checked = capture_clear_last_used(info.last_used_ms);
            self.confirm_clear(info, source, checked, cx);
        }
    }

    fn confirm_clear(&mut self, info: ScreenInfo, source: Arc<dyn ScreenSource>, expected_last_used: Option<u64>, cx: &mut Cx<Self>) {
        let expected_started = Some(0u64);
        let where_str = screen_location(&info).map_or_else(String::new, |location| format!(" {location}"));
        let message = tr!("Clear the history of “{}”{}? This permanently deletes its actions and pictures.", info.display_name(), where_str);
        let me = cx.view_ref();
        let id = info.id.clone();
        let captured_gen = self.source_binding_gen;
        open_alert(cx, "Clear History", "warning", &message, &["Cancel", "Clear History"], move |choice, cx| {
            if *choice != Some(1) {
                return;
            }
            let (source, id) = (source.clone(), id.clone());
            me.update(cx, move |p, cx| {
                // Astra #1: expire confirmation if source/connection changed while dialog was open.
                if p.source_binding_gen != captured_gen || !p.state.matches_captured_session(&id, &source, None) {
                    p.alert(tr!("The screen or its connection changed. Try again."), cx);
                    return;
                }
                let messenger = p.me.clone();
                std::thread::spawn(move || {
                    let res = source.clear_history_expected(expected_started, expected_last_used);
                    messenger.send(PaneMsg::Cleared(id, source, res));
                });
            });
        });
    }

    fn can_export(&self, cx: &WindowCx) -> bool {
        !self.state.info().is_some_and(|i| i.capabilities.host_disconnected)
            && !self.state.is_exporting_current()
            && self.replay.as_ref().is_some_and(|r| {
                let r = r.read(cx);
                r.loaded() && !r.actions().is_empty() && !r.export_discontiguous_blocked()
            })
    }

    /// Whether there's a picture to take: on Live, a live picture (or recorded
    /// history); on History/Stats, a history with recorded frames.
    fn can_shoot(&self, cx: &WindowCx) -> bool {
        if self.state.info().is_some_and(|i| i.capabilities.host_disconnected) {
            return false;
        }
        if self.state.shown_tab() == Tab::Live && self.live.read(cx).has_shot() {
            return true;
        }
        self.replay.as_ref().is_some_and(|r| {
            let r = r.read(cx);
            r.loaded() && r.has_frames()
        })
    }

    fn ask_export(&mut self, cx: &mut Cx<Self>) {
        if !self.can_export(cx) {
            return;
        }
        let Some(replay) = self.replay.as_ref() else { return };
        // Capture screen identity, source, and action selection at Save-panel
        // open time so switching screens or changing filters while the panel is
        // open cannot export the wrong screen into the proposed filename.
        let (id, name, source, part, size) = {
            let r = replay.read(cx);
            (r.id().clone(), r.name.clone(), r.source().clone(), r.export_part(), r.screen_size())
        };
        if let Some(ref p) = part
            && export::has_gaps(p)
            && !source.info().capabilities.can_export_discontiguous
        {
            self.alert("This host only supports exporting a contiguous range of actions. Select adjacent actions or update Olo on the host to export a filtered subset.", cx);
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let dir = [home.join("Videos"), home.clone()].into_iter().find(|d| d.is_dir()).unwrap_or(home);
        // (A part of it, the rows chosen or those a search shows: said in
        // its name.)
        let file = match part.as_ref().map(Vec::len) {
            Some(1) => format!("{name} (1 action).mp4"),
            Some(n) => format!("{name} ({n} actions).mp4"),
            None => format!("{name}.mp4"),
        };
        // Its size: as the screen is, or zoomed (each pixel two or three
        // times over: a small screen easier to read), as far as H.264
        // goes; the last chosen, again. Omit the picker if `last_size` is
        // unknown (`None`) rather than displaying "(0 × 0)".
        let options: Vec<(String, String)> = match size {
            Some((w, h)) if w > 0 && h > 0 => export::zooms(w, h)
                .into_iter()
                .map(|z| {
                    let (vw, vh) = ((w & !1) * z, (h & !1) * z);
                    let label = if z == 1 { tr!("Actual Size ({} × {})", vw, vh) } else { format!("{z}× ({vw} × {vh})") };
                    (z.to_string(), label)
                })
                .collect(),
            _ => Vec::new(),
        };
        let last = LAST_ZOOM.load(Ordering::Relaxed).to_string();
        let value = options.iter().find(|o| o.0 == last).map_or_else(|| "1".to_owned(), |o| o.0.clone());
        let mut panel = file_panel::FilePanel::save(dir, file);
        if options.len() > 1 {
            panel = panel.choices(vec![file_panel::Choice { id: "zoom".into(), label: tr!("Size:").into(), options, value }]);
        }
        let me = self.me.clone();
        file_panel::show(tr!("Export Video"), panel, move |a| {
            if let file_panel::PanelResult::Chosen(path) = a.result {
                let zoom = a.choices.iter().find(|c| c.id == "zoom").and_then(|c| c.value.parse().ok()).unwrap_or(1);
                LAST_ZOOM.store(zoom, Ordering::Relaxed);
                me.send(PaneMsg::ExportTo { id: id.clone(), source: source.clone(), part: part.clone(), path, zoom });
            }
        });
    }

    /// Take Screenshot…: the screen as it was at the time shown, saved
    /// as a PNG where the person says, at a size chosen as a video's is
    /// (each pixel two or three times over: a small screen easier to
    /// read), the last chosen again (Ben, 2026-11-17: "agent screens
    /// needs a "Take Screenshot..." button that takes a screenshot at the
    /// current time point and saves it and the user should be able to
    /// choose the size like they can for the video").
    fn ask_screenshot(&mut self, cx: &mut Cx<Self>) {
        if !self.can_shoot(cx) {
            return;
        }
        let on_live = self.state.shown_tab() == Tab::Live;
        let live_shot = on_live.then(|| self.live.read(cx).current_shot()).flatten();
        let live_has_dmabuf = on_live && live_shot.is_none() && self.live.read(cx).has_shot();
        let (_name, source, at, fallback_at, file, size) = if let Some(ref shot) = live_shot {
            let Some(info) = self.state.info() else { return };
            let Some(source) = self.state.source().cloned() else { return };
            let name = info.id.name.clone();
            let clock = history::clock(history::now_ms());
            let stamp = clock.get(11..19).unwrap_or("live").replace(':', ".");
            (name.clone(), source, 0u64, None, format!("{name} live {stamp}.png"), Some((shot.size[0], shot.size[1])))
        } else if live_has_dmabuf {
            let Some(info) = self.state.info() else { return };
            let Some(source) = self.state.source().cloned() else { return };
            let name = info.id.name.clone();
            let now = history::now_ms();
            let stamp = history::clock(now).get(11..19).unwrap_or("live").replace(':', ".");
            let fallback = self.replay.as_ref().map(|r| r.read(cx).playhead());
            let sz = self.state.live_pixel_size.or_else(|| self.replay.as_ref().and_then(|r| r.read(cx).screen_size()));
            (name.clone(), source, now, fallback, format!("{name} live {stamp}.png"), sz)
        } else {
            let Some(replay) = self.replay.as_ref() else { return };
            let r = replay.read(cx);
            let time = r.time_shown();
            let sz = r.screen_size().or_else(|| r.current_shot_size(cx));
            (r.name.clone(), r.source().clone(), r.playhead(), None, format!("{} at {}.png", r.name, time.replace(':', ".")), sz)
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let dir = [home.join("Pictures"), home.clone()].into_iter().find(|d| d.is_dir()).unwrap_or(home);
        let options: Vec<(String, String)> = match size {
            Some((w, h)) if w > 0 && h > 0 => {
                export::zooms(w, h).into_iter().map(|z| (z.to_string(), if z == 1 { tr!("Actual Size ({} × {})", w, h) } else { format!("{z}× ({} × {})", w * z, h * z) })).collect()
            }
            _ => Vec::new(),
        };
        let last = LAST_SHOT_ZOOM.load(Ordering::Relaxed).to_string();
        let value = options.iter().find(|o| o.0 == last).map_or_else(|| "1".to_owned(), |o| o.0.clone());
        let mut panel = file_panel::FilePanel::save(dir, file).types(&["png"]);
        if options.len() > 1 {
            panel = panel.choices(vec![file_panel::Choice { id: "zoom".into(), label: tr!("Size:").into(), options, value }]);
        }
        let me = self.me.clone();
        let (shot_id, cancel) = self.state.register_shot();
        file_panel::show(tr!("Take Screenshot"), panel, move |a| {
            let file_panel::PanelResult::Chosen(path) = a.result else {
                me.send(PaneMsg::Shot(shot_id, Err("cancelled".into())));
                return;
            };
            let zoom = a.choices.iter().find(|c| c.id == "zoom").and_then(|c| c.value.parse().ok()).unwrap_or(1usize);
            LAST_SHOT_ZOOM.store(zoom, Ordering::Relaxed);
            let source = source.clone();
            let live_shot = live_shot.clone();
            let cancel = cancel.clone();
            let me = me.clone();
            // (Decoded from its keyframe and written on a worker: a 5K
            // screen's picture is tens of megabytes.)
            let _ = std::thread::Builder::new().name("screenshot".into()).spawn(move || {
                let res = if cancel.is_cancelled() {
                    Err("cancelled".into())
                } else if let Some(shot) = live_shot {
                    let frame = olo_screen_codec::Frame { width: shot.size[0], height: shot.size[1], rgba: shot.rgba.clone() };
                    export::save_shot(&frame, zoom, &path).map(|()| path)
                } else {
                    let mut fetched = source.frame_at_pinned(at, &cancel);
                    if matches!(fetched, Ok(None))
                        && let Some(fb) = fallback_at
                    {
                        fetched = source.frame_at_pinned(fb, &cancel);
                    }
                    fetched.and_then(|opt| {
                        let (_, frame) = opt.ok_or_else(|| tr!("No picture from then").to_owned())?;
                        if cancel.is_cancelled() {
                            return Err("cancelled".into());
                        }
                        export::save_shot(&frame, zoom, &path)?;
                        Ok(path)
                    })
                };
                me.send(PaneMsg::Shot(shot_id, res));
            });
        });
    }

    /// An export ended: where the video is, or why not.
    fn exported(&mut self, result: &Result<PathBuf, String>, cx: &mut Cx<Self>) {
        match result {
            Ok(path) => {
                let message = tr!("The video “{}” is saved.", path.file_name().and_then(|n| n.to_str()).unwrap_or(""));
                let path = path.clone();
                let me = cx.view_ref();
                open_alert(cx, "Export Video", "video", &message, &[olo_kit::tracker::LABEL, "OK"], move |choice, cx| {
                    if *choice == Some(0)
                        && let Err(e) = olo_kit::tracker::open(&path)
                    {
                        me.update(cx, move |p, cx| p.alert(&tr!("Tracker couldn’t show it: {}", e), cx));
                    }
                });
            }
            Err(e) if e == "cancelled" => {}
            Err(e) => self.alert(&tr!("The video couldn’t be made: {}", e), cx),
        }
    }

    /// The person's display-workspaces, asked on a worker.
    fn learn_spaces(&mut self, cx: &mut Cx<Self>) {
        if self.workspace_request.is_some() {
            return;
        }
        let Some(source) = self.state.source().cloned() else { return };
        if !source.info().capabilities.can_move_windows {
            return;
        }
        let binding = self.source_binding_gen;
        self.workspace_request = Some(binding);
        cx.work(move || source.person_workspaces(), move |result| PaneMsg::Spaces(binding, result));
    }

    /// Every window on the chosen screen to the person's workspace
    /// `index` of `output` (None: wherever they come), on a worker.
    fn give(&mut self, to: Option<WorkspaceChoice>, cx: &mut Cx<Self>) {
        if self.state.giving || !self.state.is_running() {
            return;
        }
        let Some(source) = self.state.source().cloned() else { return };
        let id = source.id().clone();
        let binding = self.source_binding_gen;
        let launch = source.launch_identity();
        self.state.giving = true;
        let me = self.me.clone();
        let worker = std::thread::Builder::new().name("screen-give".into()).spawn(move || {
            let (label, target) = to.map_or((None, None), |place| (Some(place.label), Some((place.index, place.output))));
            let result = source.give_windows(launch, target);
            me.send(PaneMsg::Given { id, binding, launch, label, result })
        });
        if let Err(error) = worker {
            self.state.giving = false;
            if let Some(message) = give_result_alert(None, Err(error.to_string())) {
                self.alert(&message, cx);
            }
        }
        cx.invalidate();
    }

    fn menu_at(&mut self, menu: Menu, at: Point<Pixels>, cx: &mut Cx<Self>) {
        self.open_bound_menu(
            menu,
            at,
            |pane, cmd, cx| {
                pane.run_command(cmd, cx);
            },
            cx,
        );
    }

    fn matches_binding(&self, id: &ScreenId, binding: u64, launch: Option<screens::LaunchIdentity>) -> bool {
        self.source_binding_gen == binding && self.state.source().is_some_and(|source| source.id() == id && source.launch_identity() == launch)
    }

    fn open_bound_menu(&self, menu: Menu, at: Point<Pixels>, run: fn(&mut Self, &str, &mut Cx<Self>), cx: &mut Cx<Self>) {
        let Some(source) = self.state.source() else { return };
        let id = source.id().clone();
        let binding = self.source_binding_gen;
        let launch = source.launch_identity();
        let me = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
            let cmd = cmd.to_owned();
            let id = id.clone();
            me.update(cx, move |pane, cx| {
                if pane.matches_binding(&id, binding, launch) {
                    run(pane, &cmd, cx);
                }
            });
        });
    }

    fn title_pressed(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.renaming.is_none() && !self.state.info().is_some_and(|i| i.capabilities.host_disconnected) && self.title_at.get().contains(&e.position) {
            cx.prevent_default();
            cx.stop_propagation();
            self.start_rename(cx);
        }
    }

    /// Return saves the title. Escape keeps the previous one.
    fn start_rename(&mut self, cx: &mut Cx<Self>) {
        if let Some(field) = &self.renaming {
            field.focus(cx);
            return;
        }
        let Some(info) = self.state.info() else { return };
        let shown = info.display_name().to_owned();
        let field = olo_kit::widgets::text_field(cx, |f| f.name("Name"));
        field.update(cx, |f, cx| {
            f.set_text(shown, cx);
            f.select_all_text(cx);
        });
        field.focus(cx);
        cx.subscribe(&field, |p: &mut ScreenPane, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered) {
                p.finish_rename(true, cx);
            }
        });
        self.renaming = Some(field);
        cx.invalidate();
    }

    /// The rename done (`keep`: as typed) or given up.
    fn finish_rename(&mut self, keep: bool, cx: &mut Cx<Self>) {
        let Some(field) = self.renaming.take() else { return };
        let Some(source) = self.state.source().cloned() else { return };
        let Some(id) = self.state.screen_id().cloned() else { return };
        if keep {
            let typed = field.read(cx).text().to_owned();
            let title = self.state.normalize_rename(&typed);
            // Finding 33: reject out-of-policy titles at edit time before
            // mutating displayed state or sending a request that fails locally.
            if let Some(ref t) = title
                && t.len() > crate::rex_sock::MAX_LABEL_LEN
            {
                self.alert(&tr!("Screen name is too long (at most {} bytes).", crate::rex_sock::MAX_LABEL_LEN), cx);
                cx.invalidate();
                return;
            }
            // Finding 26 & Final pass B.8: do not invent/commit the renamed title
            // optimistically before the RPC succeeds, and capture `(source, info_rev)`
            // so a delayed Rename reply never overwrites newer Follow metadata.
            let me = self.me.clone();
            let info_rev = self.state.info_rev;
            std::thread::spawn(move || {
                let res = source.rename(title.as_deref());
                me.send(PaneMsg::Renamed(id, source, info_rev, title, res));
            });
        }
        cx.invalidate();
    }

    /// The history of the chosen screen, made when it's first wanted.
    fn ensure_replay(&mut self, cx: &mut Cx<Self>) {
        let Some(source) = self.state.source().cloned() else { return };
        let id = source.id().clone();
        if self.replay.as_ref().is_some_and(|r| r.read(cx).id() == &id) {
            return;
        }
        let replay = cx.new_view(|cx| Replay::new(source, cx));
        // (The header and sidebar say the newest action.)
        cx.subscribe(&replay, |p: &mut ScreenPane, update: &ReplayUpdated, cx| {
            if matches!(update, ReplayUpdated::HistoryApplied)
                && let Some(replay) = &p.replay
            {
                let replay = replay.read(cx);
                if let Some(event) = replay_activity_event(replay.id(), replay.loaded(), replay.actions()) {
                    cx.emit(event);
                }
            }
            cx.invalidate();
        });
        let export_ui = self.state.export_for_current();
        replay.update(cx, |r, cx| r.set_exporting(export_ui, cx));
        self.replay = Some(replay);
    }

    /// Keep the history follower open only when needed: eagerly for local
    /// screens (zero-cost `inotify`, feeding the Live header/status bar), and
    /// lazily for remote host screens (opened only while History or Stats is
    /// shown or an export runs, closed otherwise while retaining cached UI).
    fn sync_history(&mut self, cx: &mut Cx<Self>) {
        if self.state.should_follow_history() {
            self.ensure_replay(cx);
            let export_ui = self.state.export_for_current();
            if let Some(r) = &self.replay {
                r.update(cx, |r, cx| {
                    r.set_history_active(true);
                    r.set_exporting(export_ui, cx);
                });
            }
        } else if let Some(r) = &self.replay {
            let export_ui = self.state.export_for_current();
            r.update(cx, |r, cx| {
                r.set_history_active(false);
                r.set_exporting(export_ui, cx);
            });
        }
    }

    /// Build the overflow popup menu for `"Screen ▾"` containing folded pane
    /// actions, optional local `Move Windows To ▸` submenu (Astra #22), host
    /// overflow actions, and destructive `Stop Screen…` / `Clear History…` last
    /// after a separator (Opus #3).
    fn overflow_menu(&self, include_export: bool, include_shot: bool, include_lifecycle: bool, include_move: bool, cx: &WindowCx) -> Menu {
        let Some(info) = self.state.info() else { return Menu::new("") };
        let running = info.is_running();
        let disconnected = info.capabilities.host_disconnected;
        let mut menu = Menu::new("");
        let mut has_any = false;
        if include_shot {
            menu = menu.item("Take Screenshot…", "screenshot").enabled(self.can_shoot(cx));
            has_any = true;
        }
        if include_export {
            menu = menu.item("Export Video…", "export").enabled(self.can_export(cx));
            has_any = true;
        }
        if include_move && running && !disconnected && info.capabilities.can_move_windows && olo_kit::moving::menus_offer() {
            menu = menu.submenu(self.give_menu());
            has_any = true;
        }
        if !self.host_overflow.is_empty() {
            if has_any {
                menu = menu.separator();
            }
            for (label, cmd) in &self.host_overflow {
                menu = menu.item(label.to_string(), format!("__host__:{cmd}"));
            }
            has_any = true;
        }
        if include_lifecycle {
            if has_any {
                menu = menu.separator();
            }
            if running {
                menu = menu.item("Stop Screen…", "stop-screen").enabled(!disconnected);
            } else {
                menu = menu.item("Start Screen", "start-screen").enabled(!self.state.busy() && !disconnected);
                menu = menu.item("Clear History…", "clear").enabled(!disconnected);
            }
        }
        menu
    }

    fn run_overflow_command(&mut self, cmd: &str, cx: &mut Cx<Self>) {
        if let Some(host_cmd) = cmd.strip_prefix("__host__:") {
            if let Some(cb) = self.host_overflow_cb.clone() {
                cb(host_cmd, cx);
            }
            return;
        }
        match cmd {
            "stop-screen" if self.host_lifecycle => {
                if let Some(id) = self.state.screen_id().cloned() {
                    cx.emit(ScreenPaneEvent::StopRequested(id));
                }
            }
            "start-screen" if self.host_lifecycle => {
                if let Some(id) = self.state.screen_id().cloned() {
                    cx.emit(ScreenPaneEvent::StartRequested(id));
                }
            }
            other => {
                self.run_command(other, cx);
            }
        }
    }

    /// Compact inline status text + color role for `tile-h-third` (Neon-look #12 / Astra #22):
    /// shows any exceptional refusal/warning/error note prominently in amber/red,
    /// otherwise compact `Running · <host>` (or `Stopped · <host>`).
    fn compact_inline_status(&self, info: &ScreenInfo) -> (String, CompactStatusTone) {
        if show_restart_limit(info) {
            return (screen_state_word(info).to_owned(), CompactStatusTone::Error);
        }
        if info.capabilities.host_disconnected {
            return (
                match &info.id.location {
                    ScreenLocation::Host { host_label, .. } => tr!("Disconnected · {}", host_label),
                    ScreenLocation::Local => tr!("Disconnected").to_owned(),
                },
                CompactStatusTone::Muted,
            );
        }
        if let Some(note) = &self.state.control_note {
            return (note.clone(), CompactStatusTone::Warning);
        }
        if !info.capabilities.can_control
            && let Some(reason) = &info.capabilities.control_disabled_reason
        {
            return (reason.clone(), CompactStatusTone::Warning);
        }
        if let Some(err) = &self.state.failure {
            return (err.clone(), CompactStatusTone::Error);
        }
        match &self.state.live_status {
            LiveStatus::Reconnecting => return (tr!("Reconnecting…").to_owned(), CompactStatusTone::Warning),
            LiveStatus::Warning(msg) if !msg.is_empty() => return (msg.clone(), CompactStatusTone::Warning),
            LiveStatus::Disconnected(msg) if !msg.is_empty() => return (msg.clone(), CompactStatusTone::Error),
            _ => {}
        }
        if self.state.controlling() {
            return (tr!("You have control").to_owned(), CompactStatusTone::Control);
        }
        let loc = screen_host_label(info).or_else(|| info.capabilities.show_location.then(|| tr!("This Computer")));
        let state_word = if info.is_running() { tr!("Running") } else { tr!("Stopped") };
        // (Whose it is, where that is said, as the full header says it: the host is its
        // window's heading's to say. "Running · lead" didn't say "lead" was a name.)
        let label = match (&info.owner, loc) {
            (Some(owner), _) => format!("{state_word} · {}", tr!("{}’s screen", owner)),
            (None, Some(h)) => format!("{state_word} · {h}"),
            (None, None) => state_word.to_owned(),
        };
        (label, if info.is_running() { CompactStatusTone::Running } else { CompactStatusTone::Muted })
    }

    // With no picture, Live already centers its placeholder or the
    // longer reconnecting message. Keep other notices in the header.
    fn status_in_live_well(&self, info: &ScreenInfo, label: &str, has_shot: bool) -> bool {
        self.shown_tab() == Tab::Live && !info.capabilities.host_disconnected && !has_shot && label == self.state.live_placeholder()
    }

    /// Single-row compact strip placed right of the TabView's tabs on short wide
    /// horizontal tiles (`tile-h-third`, Opus #7 / Neon-look #12 / Astra #22).
    fn compact_inline_bar(&mut self, info: &ScreenInfo, cx: &mut Cx<Self>) -> Element {
        let disconnected = info.capabilities.host_disconnected;
        let running = info.is_running();
        let has_shot = self.live.read(cx).has_shot();
        let controlling = self.state.controlling();
        let can_control = !disconnected && info.capabilities.can_control && (info.id.is_local() || has_shot || controlling);
        let control_label = control_label(controlling, self.state.control_pending);
        // Keep the compact buttons above the page border when the 22 pt tab
        // strip lands between device pixels.
        let control_btn = Button::new(control_label).small().id("take-control").min_width(inline_control_width()).enabled(can_control).on_click(cx.listener(|p: &mut ScreenPane, _, cx| {
            if p.state.controlling() || p.state.control_pending {
                p.stop_controlling(cx);
            } else {
                p.take_control(cx);
            }
        }));
        let overflow_btn = inline_screen_menu().on_click(cx.listener(|p: &mut ScreenPane, _, cx| {
            let at = cx.mouse_position();
            p.open_screen_menu_at(at, cx);
        }));

        let title = SharedString::from(info.display_name().to_owned());
        let (status_label, status_tone) = self.compact_inline_status(info);
        let in_well = self.status_in_live_well(info, &status_label, has_shot);
        let status_label = SharedString::from(status_label);
        let title_at = self.title_at.clone();
        let face = canvas(move |g, r| {
            title_at.set(Default::default());
            olo_kit::review::own_grid(g, r);
            let p = theme::palette();
            let icon_sz = INLINE_ICON;
            let icon = style::snap(g, Bounds { origin: point(r.left(), r.center().y - px(icon_sz / 2.0)), size: size(px(icon_sz), px(icon_sz)) });
            icons::paint(g, icon, "agent-screens");
            let x = icon.right() + px(m::TIGHT);
            let avail = (r.right() - x).max(px(0.0));
            if avail < px(24.0) {
                return;
            }
            let baseline = style::baseline_at(g, r.center().y, style::PLAIN_SIZE);
            let title_font = style::ui_font(FontWeight::BOLD);
            let title_w = style::text_width(title.clone(), style::PLAIN_SIZE, title_font.clone());
            let title_room = avail.min(title_w + px(2.0));
            let t = style::label_on_baseline_fit(g, x, baseline, style::Align::Left, title.clone(), style::PLAIN_SIZE, title_font, c(p.panel_text), title_room);
            title_at.set(t);
            agent::record(g, agent::Node { role: "Heading", name: Some(title.clone()), bounds: t, enabled: true, clickable: !disconnected, ..Default::default() });

            let sx = t.right() + px(10.0);
            let sroom = (r.right() - sx).max(px(0.0));
            // (Its dot wherever there is room for that: under 48 points, the status went
            // altogether, and with it what an agent reads of it.)
            if sroom >= px(13.0) && !status_label.is_empty() {
                let dot_center = point(sx + px(4.0), r.center().y);
                let (dot_color, text_ink, weight) = match status_tone {
                    CompactStatusTone::Running => (Some(c(p.success)), style::secondary_text(&p), FontWeight::NORMAL),
                    CompactStatusTone::Control => (Some(c(p.keyboard_navigation)), c(p.panel_text), FontWeight::NORMAL),
                    CompactStatusTone::Warning => (Some(c(p.warning)), c(olo_theme::readable(p.warning, p.panel_background, 4.5)), FontWeight::BOLD),
                    CompactStatusTone::Error => (Some(c(p.failure)), c(olo_theme::readable(p.failure, p.panel_background, 4.5)), FontWeight::BOLD),
                    CompactStatusTone::Muted => (None, style::secondary_text(&p), FontWeight::NORMAL),
                };
                let text_x = if let Some(dc) = dot_color {
                    paint_status_dot(g, dot_center, 7.0, dc);
                    sx + px(13.0)
                } else {
                    if disconnected {
                        paint_status_ring(g, dot_center, 7.0, tertiary_ink(&p, p.panel_background));
                    } else if !running {
                        paint_status_dot(g, dot_center, 7.0, style::disabled_text(&p));
                    }
                    sx + px(13.0)
                };
                let text_room = (r.right() - text_x).max(px(0.0));
                let fits = |t: &str| style::text_width(t.to_owned(), style::SMALL_SIZE, style::ui_font(weight)) <= text_room;
                match if !in_well && text_room >= px(24.0) { status_said_whole(&status_label, status_tone, fits) } else { None } {
                    // (Said whole to an agent where a part of it is drawn: "lead’s screen"
                    // alone lost what the dot says, that it runs.)
                    Some(label) => {
                        let st_r = style::label_on_baseline_fit(g, text_x, baseline, style::Align::Left, SharedString::from(label), style::SMALL_SIZE, style::ui_font(weight), text_ink, text_room);
                        agent::record(g, agent::Node::label(status_label.clone(), st_r));
                    }
                    // (Drawn as its dot alone, said whole to an agent.)
                    None => status_dot_label(g, status_label.clone(), sx, r),
                }
            }
        })
        .flex_1()
        .min_w_0()
        .h_full();

        let control_btn = (self.shown_tab() == Tab::Live).then_some(control_btn);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::SPACING))
            .h(px(olo_kit::widgets::SMALL_BUTTON_HEIGHT))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::title_pressed))
            .child(face)
            .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(HEADER_BTN_GAP)).children(control_btn).child(overflow_btn))
            .into_any_element()
    }

    /// The chosen screen's name, how it's doing, and what can be done
    /// with it.
    fn header(&mut self, layout: PaneChromeLayout, width: f32, cx: &mut Cx<Self>) -> Element {
        let Some(info) = self.state.info().cloned() else { return div().into_any_element() };
        let now = history::now_ms();
        let (actions, last, started) = match &self.replay {
            Some(r) => {
                let r = r.read(cx);
                (r.actions().len(), replay_last_used(r.actions()), r.started())
            }
            None => (0, None, None),
        };
        let running = info.is_running();
        let disconnected = info.capabilities.host_disconnected;
        let line_parts = self.state.header_subtitle_parts(actions, last, started, now, self.show_header_size);
        let state_word = screen_state_word(&info);
        let limited = show_restart_limit(&info);
        let has_location = info.capabilities.show_location || screen_host_label(&info).is_some();
        let compact_status = layout.hide_subtitle.then(|| self.compact_inline_status(&info));
        let in_well = compact_status.as_ref().is_some_and(|(label, _)| self.status_in_live_well(&info, label, self.live.read(cx).has_shot()));
        let title = SharedString::from(info.display_name().to_owned());
        let renaming_now = self.renaming.is_some();
        let hide_sub = layout.hide_subtitle;
        // A short tile puts the reason beside the title with a gap and a status dot.
        let inline_reason = if limited && hide_sub { px(10.0 + 13.0) + style::text_width(state_word.to_owned(), style::SMALL_SIZE, style::ui_font(FontWeight::BOLD)) } else { px(0.0) };
        let icon_sz = if hide_sub { 24.0_f32 } else { 32.0_f32 };
        let icon_gap = if hide_sub { 8.0 } else { m::SPACING };
        let title_at = self.title_at.clone();
        let face = canvas(move |g, r| {
            title_at.set(Default::default());
            if r.size.width < px(icon_sz) {
                return;
            }
            olo_kit::review::own_grid(g, r);
            let p = theme::palette();
            let icon = style::snap(g, Bounds { origin: point(r.left(), r.center().y - px(icon_sz / 2.0)), size: size(px(icon_sz), px(icon_sz)) });
            icons::paint(g, icon, "agent-screens");
            let x = icon.right() + px(icon_gap);
            let w = (r.right() - x).max(px(0.0));
            // (No room for even a few letters, in a window made narrow:
            // none, rather than an "…" over the buttons beside it.)
            if w < px(24.0) {
                return;
            }
            // (Its field over it while it's renamed.)
            if !renaming_now {
                // Neon-look #8: vertically center the 2-line title+subtitle block
                // against the 32 pt icon (`4..36`) and 24 pt buttons (`8..32`).
                let (title_y, title_pt) = if hide_sub { (r.center().y, 14.0) } else { (r.top() + px(13.0), 15.0) };
                let title_room = (w - inline_reason).max(px(24.0));
                let t = style::label_fit(g, x, title_y, style::Align::Left, title.clone(), title_pt, style::ui_font(FontWeight::BOLD), c(p.panel_text), title_room);
                agent::record(g, agent::Node { role: "Heading", name: Some(title.clone()), bounds: t, enabled: true, clickable: !disconnected, ..Default::default() });
                title_at.set(t);
                if hide_sub
                    && let Some((ref label, tone)) = compact_status
                    && !label.is_empty()
                {
                    let sx = t.right() + px(10.0);
                    let sroom = (r.right() - sx).max(px(0.0));
                    if sroom >= px(13.0) {
                        let dot_center = point(sx + px(4.0), r.center().y);
                        let (dc, ink, weight) = match tone {
                            CompactStatusTone::Running => (Some(c(p.success)), style::secondary_text(&p), FontWeight::NORMAL),
                            CompactStatusTone::Control => (Some(c(p.keyboard_navigation)), c(p.panel_text), FontWeight::NORMAL),
                            CompactStatusTone::Warning => (Some(c(p.warning)), c(olo_theme::readable(p.warning, p.panel_background, 4.5)), FontWeight::BOLD),
                            CompactStatusTone::Error => (Some(c(p.failure)), c(olo_theme::readable(p.failure, p.panel_background, 4.5)), FontWeight::BOLD),
                            CompactStatusTone::Muted => (None, style::secondary_text(&p), FontWeight::NORMAL),
                        };
                        if let Some(dc) = dc {
                            paint_status_dot(g, dot_center, 7.0, dc);
                        } else if disconnected {
                            paint_status_ring(g, dot_center, 7.0, tertiary_ink(&p, p.panel_background));
                        } else {
                            paint_status_dot(g, dot_center, 7.0, style::disabled_text(&p));
                        }
                        let text_x = sx + px(13.0);
                        let text_room = (r.right() - text_x).max(px(0.0));
                        let fits = |t: &str| style::text_width(t.to_owned(), style::SMALL_SIZE, style::ui_font(weight)) <= text_room;
                        match if !in_well && text_room >= px(24.0) { status_said_whole(label, tone, fits) } else { None } {
                            Some(said) => {
                                let baseline = style::baseline_at(g, title_y, title_pt);
                                let st_r = style::label_on_baseline_fit(g, text_x, baseline, style::Align::Left, said, style::SMALL_SIZE, style::ui_font(weight), ink, text_room);
                                agent::record(g, agent::Node::label(label.clone(), st_r));
                            }
                            // (Drawn as its dot alone, said whole to an agent.)
                            None => status_dot_label(g, label.clone().into(), sx, r),
                        }
                    }
                }
            }
            // (Left out while a name is typed or in compact single-row mode.)
            if renaming_now || hide_sub {
                return;
            }
            let line_y = r.top() + px(28.5);
            // Raise dot slightly to align optically with the x-height and `·` dividers.
            let dot_center = point(x + px(4.0), line_y - px(0.5));
            if disconnected {
                paint_status_ring(g, dot_center, 8.0, tertiary_ink(&p, p.panel_background));
            } else {
                let dot = if running {
                    c(p.success)
                } else if limited {
                    c(p.failure)
                } else {
                    style::disabled_text(&p)
                };
                paint_status_dot(g, dot_center, 8.0, dot);
            }
            let sub_w = (w - px(14.0)).max(px(0.0));
            let plain = style::ui_font(FontWeight::NORMAL);
            let mut shown = line_parts.clone();
            let mut text = shown.join(" · ");
            // Drop whole trailing segments rather than cutting mid-word (Opus #3).
            while shown.len() > 1 && style::text_width(text.clone(), style::PLAIN_SIZE, plain.clone()) > sub_w {
                shown.pop();
                text = shown.join(" · ");
            }
            // If even `"Running on <long-host>"` exceeds room, drop `" on <host>"`
            // whole before ever resorting to mid-word ellipsis.
            if shown.len() == 1 && has_location && style::text_width(text.clone(), style::PLAIN_SIZE, plain.clone()) > sub_w {
                text = state_word.to_owned();
            }
            let sub_ink = if disconnected {
                tertiary_ink(&p, p.panel_background)
            } else if limited {
                c(olo_theme::readable(p.failure, p.panel_background, 4.5))
            } else {
                style::secondary_text(&p)
            };
            let t = style::label_fit(g, x + px(14.0), line_y, style::Align::Left, text.clone(), style::PLAIN_SIZE, plain, sub_ink, sub_w);
            agent::record(g, agent::Node::label(text, t));
        })
        .absolute()
        .inset_0();
        let face = div().flex_1().min_w_0().h_full().relative().child(face).on_mouse_down(MouseButton::Left, cx.listener(Self::title_pressed));
        let face = match &self.renaming {
            Some(field) => face.child(
                div()
                    .absolute()
                    .left(px(icon_sz + icon_gap))
                    .right_0()
                    .max_w(px(RENAME_W))
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .on_key_down(cx.listener(|p: &mut ScreenPane, e: &KeyDownEvent, cx| {
                        if e.keystroke.key == "escape" {
                            p.finish_rename(false, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(TextControl::new(cx, field)),
            ),
            None => face,
        };
        // Opus Minor / Neon-look #6: use `Button::new("Screen").menu()` so its
        // downward chevron matches `All types ▾` and `Kind: All Actions ▾` identically.
        let overflow = Button::new("Screen").menu().id("screen-overflow").min_width(0.0);
        let menu_width = overflow.natural_width();
        let make_overflow_btn = |inc_export: bool, inc_shot: bool, inc_life: bool, inc_move: bool, cx: &mut Cx<Self>| {
            overflow.on_click(cx.listener(move |p: &mut ScreenPane, _, cx| {
                if inc_move {
                    p.learn_spaces(cx);
                }
                let mut menu = p.overflow_menu(inc_export, inc_shot, inc_life, inc_move, cx);
                olo_kit::menu::resolve(std::slice::from_mut(&mut menu), p.raw_shortcuts);
                let at = cx.mouse_position();
                p.open_bound_menu(menu, at, Self::run_overflow_command, cx);
            }))
        };

        // 1. Short narrow tile (`hide_footer_caption` without wide inline tab merge):
        //    Take Control (regular weight) + `Screen ▾` (with Move Windows To ▸ when local).
        if layout.hide_footer_caption {
            let has_shot = self.live.read(cx).has_shot();
            let controlling = self.state.controlling();
            let can_control = !disconnected && info.capabilities.can_control && (info.id.is_local() || has_shot || controlling);
            let control_label = control_label(controlling, self.state.control_pending);
            let control_btn = Button::new(control_label).id("take-control").min_width(control_width(false).max(120.0)).enabled(can_control).on_click(cx.listener(|p: &mut ScreenPane, _, cx| {
                if p.state.controlling() || p.state.control_pending {
                    p.stop_controlling(cx);
                } else {
                    p.take_control(cx);
                }
            }));
            let overflow_btn = make_overflow_btn(true, true, true, true, cx);
            let btn_row = div().flex_shrink_0().flex().flex_row().items_center().gap(px(HEADER_BTN_GAP)).child(control_btn).child(overflow_btn);
            return div().flex().flex_row().items_center().gap(px(m::SPACING)).h(px(COMPACT_HEADER_H)).flex_shrink_0().child(face).child(btn_row).into_any_element();
        }

        // 2. Narrow host-breadcrumb mode (`tile-v-third`, Opus #3): host places
        //    `Screen ▾` in its breadcrumb strip right of `Show Terminal`, so the
        //    pane header omits the action button row completely (saving ~32 pt).
        if self.hide_header_actions {
            return div().w_full().h(px(HEADER_H)).flex_shrink_0().flex().flex_row().items_center().child(face).into_any_element();
        }

        let shot = Button::new("Take Screenshot…").min_width(ACTION_MIN).enabled(self.can_shoot(cx)).on_click(cx.listener(|p: &mut ScreenPane, _, cx| p.ask_screenshot(cx)));
        let start_btn = (!running).then(|| {
            let busy = self.state.busy();
            Button::new(if busy { "Starting…" } else { "Start Screen" }).id("start-screen").min_width(ACTION_MIN).enabled(!busy && !disconnected).on_click(cx.listener(|p: &mut ScreenPane, _, cx| {
                if p.host_lifecycle {
                    if let Some(id) = p.state.screen_id().cloned() {
                        cx.emit(ScreenPaneEvent::StartRequested(id));
                    }
                } else {
                    p.start_screen(cx);
                }
            }))
        });

        // Let the Screen menu take the buttons before they crowd out
        // the name or the reason the window server stopped.
        let face_width = if layout.wrap_buttons {
            0.0
        } else {
            let text_width = if limited && !hide_sub {
                let reason = style::text_width(state_word.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
                ACTION_MIN.max(14.0 + f32::from(reason).ceil())
            } else {
                ACTION_MIN + f32::from(inline_reason)
            };
            icon_sz + icon_gap + text_width + m::SPACING
        };
        let room = width - face_width - menu_width;
        let start_width = start_btn.as_ref().map_or(0.0, |start| start.natural_width() + HEADER_BTN_GAP);
        let show_shot = (!layout.wrap_buttons || running) && start_width + shot.natural_width() + HEADER_BTN_GAP <= room;
        let mut buttons: Vec<Element> = Vec::new();
        if show_shot {
            buttons.push(shot.into_any_element());
        }
        if let Some(start) = start_btn
            && start_width <= room
        {
            buttons.push(start.into_any_element());
        }
        buttons.push(make_overflow_btn(true, !show_shot, true, false, cx).into_any_element());
        if layout.wrap_buttons {
            let row1 = div().w_full().h(px(HEADER_H)).flex().flex_row().items_center().child(face);
            let row2 = div().w_full().mt(px(HEADER_BTN_GAP)).flex().flex_row().items_center().justify_end().gap(px(HEADER_BTN_GAP)).children(buttons);
            return div().w_full().flex_shrink_0().flex().flex_col().child(row1).child(row2).into_any_element();
        }

        if hide_sub {
            let btn_row = div().flex_shrink_0().flex().flex_row().items_center().gap(px(HEADER_BTN_GAP)).children(buttons);
            div().flex().flex_row().items_center().gap(px(m::SPACING)).h(px(COMPACT_HEADER_H)).flex_shrink_0().child(face).child(btn_row).into_any_element()
        } else {
            header_bar(face.into_any_element(), buttons)
        }
    }

    /// EmptyState-style disconnected host explanation (shared between the Live
    /// well and offline History/Stats tabs when no cached replay is loaded).
    fn disconnected_panel(&self, info: &ScreenInfo, on_well: bool, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let (host_id, host_label) = match &info.id.location {
            ScreenLocation::Host { host_id, host_label } => (host_id.clone(), host_label.clone()),
            ScreenLocation::Local => (String::new(), tr!("this computer").to_owned()),
        };
        let bg = if on_well { p.shade(p.panel_background, 1.18) } else { p.panel_background };
        let title_ink = c(olo_theme::readable(p.panel_text, bg, 7.0));
        // On the medium-grey Live viewport fill (`on_well`), render the second
        // line in primary ink too so it reads crisply in light & dark (Gemini 4).
        let body_ink = if on_well { title_ink } else { c(olo_theme::readable(olo_theme::mix(p.panel_text, bg, 0.30), bg, 4.5)) };
        let title_str = SharedString::from(tr!("“{}” is disconnected.", host_label));
        let detail_str = SharedString::from(tr!("Reconnect to it in Olo Rex Client to see this screen again."));
        let icon = canvas(|g, b| {
            icons::paint_faded(g, b, "rex", DISABLED_OPACITY);
        })
        .w(px(32.0))
        .h(px(32.0))
        .flex_shrink_0();
        let title_el = {
            let s = title_str.clone();
            canvas(move |g, b| {
                let t = style::label_fit(g, b.center().x, b.center().y, style::Align::Center, s.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), title_ink, b.size.width);
                agent::record(g, agent::Node::label(s.clone(), t));
            })
            .w_full()
            .h(px(m::LABEL_ROW))
        };
        let detail_el = {
            let s = detail_str.clone();
            canvas(move |g, b| {
                let t = style::label_fit(g, b.center().x, b.center().y, style::Align::Center, s.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), body_ink, b.size.width);
                agent::record(g, agent::Node::label(s.clone(), t));
            })
            .w_full()
            .h(px(m::LABEL_ROW))
        };
        let show_rex = (!host_id.is_empty()).then(|| {
            let hid = host_id.clone();
            Button::new("Show in Olo Rex Client").id("show-in-rex").on_click(cx.listener(move |_: &mut ScreenPane, _, cx| {
                cx.emit(ScreenPaneEvent::OpenHost(hid.clone()));
            }))
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(m::WINDOW_INSET * 2.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(360.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(icon)
                    .child(div().h(px(16.0)))
                    .child(title_el)
                    .child(div().h(px(4.0)))
                    .child(detail_el)
                    .children(show_rex.map(|btn| div().mt(px(20.0)).child(btn))),
            )
            .into_any_element()
    }

    /// The screen as it is now, and Take Control.
    fn live_tab(&mut self, layout: PaneChromeLayout, cx: &mut Cx<Self>) -> Element {
        let Some(info) = self.state.info().filter(|i| i.is_running()).cloned() else { return div().into_any_element() };
        let p = theme::palette();
        let has_shot = self.live.read(cx).has_shot();
        let disconnected = info.capabilities.host_disconnected;
        let is_loading = self.state.is_live_loading(has_shot);
        if disconnected || is_loading {
            self.live.update(cx, |w, cx| w.clear(None, cx));
        } else if !has_shot {
            let placeholder = SharedString::from(self.state.live_placeholder());
            self.live.update(cx, |w, cx| w.clear(Some(placeholder), cx));
        }
        let controlling = self.state.controlling();
        // Over the picture: the ring saying the keys go there, and the
        // person's pointer and keys sent on to the screen.
        let at = self.live_at.clone();
        let ring = canvas(move |g, _| {
            let Some(pic) = at.get() else { return };
            if !controlling {
                return;
            }
            let p = theme::palette();
            let ring = pic.dilate(px(3.0));
            g.paint_quad(olo_kit::outline(ring, c(p.keyboard_navigation), olo_kit::BorderStyle::Solid).border_widths(px(2.0)));
        })
        .absolute()
        .inset_0();
        let well_overlay: Option<Element> = if disconnected {
            Some(div().absolute().inset_0().child(self.disconnected_panel(&info, true, cx)).into_any_element())
        } else if is_loading {
            let well_bg = p.shade(p.panel_background, 1.18);
            // Primary ink on the medium-grey Live viewport fill so the loading
            // label meets >= 4.5:1 crisply in light & dark looks (Gemini 4).
            let body_ink = c(olo_theme::readable(p.panel_text, well_bg, 7.0));
            let label_str = SharedString::from(self.state.loading_label());
            let label_el = {
                let s = label_str.clone();
                canvas(move |g, b| {
                    let t = style::label_fit(g, b.center().x, b.center().y, style::Align::Center, s.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), body_ink, b.size.width);
                    agent::record(g, agent::Node::label(s.clone(), t));
                })
                .w_full()
                .h(px(m::LABEL_ROW))
            };
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .px(px(m::WINDOW_INSET * 2.0))
                    .child(div().w_full().max_w(px(320.0)).flex().flex_col().items_center().child(label_el).child(div().h(px(10.0))).child(barber_bar(132.0, 11.0, label_str)))
                    .into_any_element(),
            )
        } else {
            None
        };
        let mut input = div().absolute().inset_0().child(ring);
        if controlling {
            let button = |b: MouseButton| match b {
                MouseButton::Left => Some(screens::LEFT),
                MouseButton::Right => Some(screens::RIGHT),
                MouseButton::Middle => Some(screens::MIDDLE),
                _ => None,
            };
            input = input
                // (Every move over the picture; anywhere in the window
                // while a button is held: a drag goes on outside it.)
                .hears_motion()
                .on_drag_move(cx.listener(move |p: &mut ScreenPane, e: &MouseMoveEvent, _| {
                    let Some(pic) = p.live_at.get() else { return };
                    let over = pic.contains(&e.position) && p.live_hovered;
                    if over || !p.state.pressed.is_empty() {
                        let (x, y) = p.state.screen_point(pic, e.position);
                        p.state.handle_pointer_move(x, y);
                    }
                }))
                .on_hover(cx.listener(|p: &mut ScreenPane, over: &bool, _| p.live_hovered = *over))
                .on_any_mouse_down(cx.listener(move |p: &mut ScreenPane, e: &MouseDownEvent, cx| {
                    let Some(pic) = p.live_at.get().filter(|pic| pic.contains(&e.position)) else { return };
                    let Some(button) = button(e.button) else { return };
                    let (x, y) = p.state.screen_point(pic, e.position);
                    p.live_focus.focus(cx);
                    p.state.handle_pointer_button(x, y, button, true);
                    cx.prevent_default();
                    cx.stop_propagation();
                }))
                .on_window_mouse_up(cx.listener(move |p: &mut ScreenPane, e: &MouseUpEvent, _| {
                    let Some(button) = button(e.button) else { return };
                    let Some(pic) = p.live_at.get() else { return };
                    let (x, y) = p.state.screen_point(pic, e.position);
                    p.state.handle_pointer_button(x, y, button, false);
                }))
                .on_scroll_wheel(cx.listener(move |p: &mut ScreenPane, e: &ScrollWheelEvent, cx| {
                    let Some(pic) = p.live_at.get() else { return };
                    let (x, y) = p.state.screen_point(pic, e.position);
                    if p.state.handle_scroll(x, y, e.delta) {
                        cx.stop_propagation();
                    }
                }));
        }
        // Opus #2: let the Live well fill the full height between tabs and the
        // bottom-pinned caption row so tall narrow tiles (`v-half`, `v-third`)
        // have zero dead empty void inside the tab frame.
        // (Tab and ⇧Tab on a screen being controlled go to it, as every
        // key: `key` stops them before the window moves the keyboard on.)
        let mut picture = div()
            .id("live-picture")
            .track_focus(&self.live_focus)
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .on_key_down(cx.listener(|p: &mut ScreenPane, e: &KeyDownEvent, cx| p.key(e.keystroke.clone(), true, e.is_held, cx)))
            .on_key_up(cx.listener(|p: &mut ScreenPane, e: &KeyUpEvent, cx| p.key(e.keystroke.clone(), false, false, cx)))
            .on_modifiers_changed(cx.listener(|p: &mut ScreenPane, e: &ModifiersChangedEvent, cx| {
                if p.state.handle_modifiers(&e.modifiers) {
                    cx.stop_propagation();
                }
            }))
            // When the keyboard leaves the picture, within its window or
            // with it, the person's releases go elsewhere, so what the
            // picture pressed on the screen is let go of (`keyboard_left`).
            .on_focus_changed(cx.listener(|p: &mut ScreenPane, focused: &bool, _| {
                if !*focused {
                    p.state.keyboard_left();
                }
            }))
            .on_window_activated(cx.listener(|p: &mut ScreenPane, active: &bool, _| {
                if !*active {
                    p.state.keyboard_left();
                }
            }))
            .child(&self.live)
            .children(well_overlay)
            .child(input);
        if controlling && self.state.source().is_some_and(|source| source.takes_text()) {
            let binding = self.source_binding_gen;
            // The screen may be asking for a password. Ordinary keys
            // stop in key(), but a canceled dead key commits its accent
            // separately, before the next key arrives.
            picture = picture.text_purpose(olo_kit::TextPurpose::Password).on_text_input(cx.listener(move |p: &mut ScreenPane, event: &olo_kit::TextInputEvent, _| {
                if let olo_kit::TextInputEvent::Insert(text) = event
                    && !text.is_empty()
                    && p.state.controlling()
                    && p.source_binding_gen == binding
                    && let Some(source) = p.state.source()
                {
                    source.send_text(text.clone());
                }
            }));
        }

        // Short horizontal tile (`tile-h-third`, `hide_footer_caption`):
        // Take Control lives on the title/tab row and the well takes the full tab panel height.
        if layout.hide_footer_caption {
            return div().size_full().flex().flex_col().child(picture).into_any_element();
        }

        // What is going on, and the control button.
        let now = history::now_ms();
        let replay = self.replay.as_ref().map(|r| r.read(cx));
        let latest = replay.and_then(|r| {
            if info.id.is_local() && r.unavailable().is_some() {
                return None;
            }
            let acts = r.actions();
            let a = acts.iter().rev().find(|a| !a.is_oversized())?;
            self.state.latest_action_is_current(a, acts.len()).then_some(a)
        });
        let latest_runs = self.state.live_latest_runs(latest, now);
        let (mut status_text, primary_ink) = self.state.live_status_line(replay);
        // State each status once: when the Live well has no picture yet and
        // already displays the disconnected or loading overlay (or identical
        // placeholder sentence), leave the footer line quiet unless there is
        // an explicit version-skew/control note or a known `Latest:` action.
        let has_skew_note = !info.capabilities.can_control && info.capabilities.control_disabled_reason.is_some();
        if !has_shot && latest_runs.is_none() && !has_skew_note && (disconnected || is_loading || status_text == self.state.live_placeholder()) {
            status_text.clear();
        }
        let color = if primary_ink && !disconnected { c(p.panel_text) } else { style::secondary_text(&p) };
        // Stop Controlling already says who has control. Preserve warnings
        // even when the rest of the caption has to be shortened.
        let control_notice = controlling && !matches!(&self.state.live_status, LiveStatus::Warning(msg) if !msg.is_empty());
        let pane_w_for_caption = self.width.unwrap_or(800.0);
        let status = canvas(move |g, b| {
            if let Some((cmd, suffix)) = &latest_runs {
                let ui = style::ui_font(FontWeight::NORMAL);
                let mono = style::mono_font(FontWeight::NORMAL);
                let mono_sz = style::PLAIN_SIZE - 1.0;
                // Opus #3 / Neon-look #2 / Agy-look #6: never mid-word middle-truncate
                // a command (`click --na…rm Total'`). Prefer full `Latest: {cmd}  ·  {age}`,
                // then drop `"Latest: "` if `{cmd}  ·  {age}` fits whole, then drop the
                // trailing age segment and end-truncate `{cmd}` cleanly at a word/token
                // boundary (`click --name 'Confirm…'`).
                let prefix = tr!("Latest:");
                let full_with_prefix: SharedString = format!("{prefix} {cmd}{suffix}").into();
                let prefix_runs = [
                    TextRun { len: prefix.len() + 1, font: ui.clone(), color, background_color: None, underline: None, strikethrough: None, size: None },
                    TextRun { len: cmd.len(), font: mono.clone(), color, background_color: None, underline: None, strikethrough: None, size: Some(px(mono_sz)) },
                    TextRun { len: suffix.len(), font: ui.clone(), color, background_color: None, underline: None, strikethrough: None, size: None },
                ];
                let full_w = g.text_system().shape_line(full_with_prefix.clone(), px(style::PLAIN_SIZE), &prefix_runs, None).width;
                if pane_w_for_caption >= 480.0 && full_w <= b.size.width {
                    let t = style::label_runs(g, b.left(), b.center().y, style::Align::Left, full_with_prefix.clone(), style::PLAIN_SIZE, &prefix_runs);
                    agent::record(g, agent::Node::label(full_with_prefix, t));
                    return;
                }
                let compact_full: SharedString = format!("{cmd}{suffix}").into();
                let compact_full_runs = [
                    TextRun { len: cmd.len(), font: mono.clone(), color, background_color: None, underline: None, strikethrough: None, size: Some(px(mono_sz)) },
                    TextRun { len: suffix.len(), font: ui.clone(), color, background_color: None, underline: None, strikethrough: None, size: None },
                ];
                let compact_full_w = g.text_system().shape_line(compact_full.clone(), px(style::PLAIN_SIZE), &compact_full_runs, None).width;
                if compact_full_w <= b.size.width {
                    let t = style::label_runs(g, b.left(), b.center().y, style::Align::Left, compact_full, style::PLAIN_SIZE, &compact_full_runs);
                    agent::record(g, agent::Node::label(full_with_prefix, t));
                    return;
                }
                let short_cmd = truncate_command_clean(g, cmd, mono_sz, &mono, b.size.width);
                let cmd_only: SharedString = short_cmd.clone().into();
                let cmd_runs = [TextRun { len: short_cmd.len(), font: mono, color, background_color: None, underline: None, strikethrough: None, size: Some(px(mono_sz)) }];
                let t = style::label_runs_fit(g, b.left(), b.center().y, style::Align::Left, cmd_only, style::PLAIN_SIZE, &cmd_runs, b.size.width);
                if short_cmd != cmd.as_str() {
                    g.note_cut(full_with_prefix.clone(), t);
                }
                agent::record(g, agent::Node::label(full_with_prefix, t));
                return;
            }
            if status_text.is_empty() || (control_notice && style::text_width(status_text.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) > b.size.width) {
                return;
            }
            let t = style::label_fit(g, b.left(), b.center().y, style::Align::Left, status_text.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), color, b.size.width);
            agent::record(g, agent::Node::label(status_text.clone(), t));
        })
        .flex_1()
        .min_w_0()
        .h_full();
        let can_control = !disconnected && info.capabilities.can_control && (info.id.is_local() || has_shot || controlling);
        let pending = self.state.control_pending;
        let control_label = control_label(controlling, pending);
        // Opus #6: draw `Stop Controlling` as a normal regular-weight button
        // (no `.pushed(controlling)` double state). As wide as the widest of
        // its words, so it keeps its width as they change, and no wider (140
        // points, it ran past the well's edge in a vertical third: Opus's
        // look of Wave 2A's tiles).
        let control_w = control_width(false);
        let control = Button::new(control_label).id("take-control").min_width(control_w).enabled(can_control).on_click(cx.listener(|p: &mut ScreenPane, _, cx| {
            if p.state.controlling() || p.state.control_pending {
                p.stop_controlling(cx);
            } else {
                p.take_control(cx);
            }
        }));
        // Beside it, every window on the screen to one of the person's
        // display-workspaces.
        let offer_move = info.capabilities.can_move_windows && olo_kit::moving::menus_offer();
        let give = Button::new("Move Windows To…").id("give-windows").enabled(!self.state.giving).on_click(cx.listener(|p: &mut ScreenPane, _, cx| {
            p.learn_spaces(cx);
            let menu = p.give_menu();
            let at = cx.mouse_position();
            p.menu_at(menu, at, cx);
        }));
        let live_gap = if layout.outer_gap < m::SPACING { layout.outer_gap } else { m::SPACING };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(live_gap))
            .child(picture)
            .child(div().flex().flex_row().items_center().gap(px(m::SPACING)).h(px(m::CONTROL_HEIGHT)).flex_shrink_0().child(status).children(offer_move.then_some(give)).child(control))
            .into_any_element()
    }

    /// A key on the picture being controlled: to the screen, but for the
    /// one that stops controlling (⌘K, respecting keyboard-profile overrides
    /// and physical command-key provenance in raw terminal mode — Astra #25 / Neon #2).
    fn key(&mut self, k: Keystroke, pressed: bool, held: bool, cx: &mut Cx<Self>) {
        if !self.state.controlling() {
            return;
        }
        let physical_cmd = self.raw_command_check.as_ref().is_none_or(|f| f(&k));
        if pressed && is_control_shortcut_with_command(&k, self.raw_shortcuts, physical_cmd) {
            return;
        }
        cx.stop_propagation();
        self.state.handle_key(&k, pressed, held, cx.physical_keycode());
    }

    fn told(&mut self, msg: PaneMsg, cx: &mut Cx<Self>) {
        match msg {
            PaneMsg::HideGraceElapsed(hide_gen) => {
                if hide_gen == self.hide_close_gen {
                    self.hide_close_timer = None;
                    if !self.state.visible && self.watching.take().is_some() {
                        self.forget_live(cx);
                    }
                }
                return;
            }
            PaneMsg::LiveSized => {
                if let Some(cb) = self.live_scale_cb.clone() {
                    cb(cx);
                }
            }
            PaneMsg::LiveScale { watch, conn_gen, capture, scale } => {
                let stale = match &capture {
                    Some(local) => !local.is_current(),
                    None => self.live_gen.is_retired(watch, conn_gen) || self.live_gen.shown.is_some_and(|(w, g)| w == watch && g > conn_gen),
                };
                if stale
                    || !self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch)
                    || !(0.5..=8.0).contains(&scale)
                    || self.state.live_scale.as_ref().is_some_and(|s| s.applies_to(watch, conn_gen) && s.value == scale)
                {
                    return;
                }
                self.state.live_scale = Some(OutputScale { watch, conn_gen, capture, value: scale });
                if let Some((w, h)) = self.state.live_pixel_size {
                    self.state.on_live_frame_size(w, h);
                    if let Some(cb) = self.live_scale_cb.clone() {
                        cb(cx);
                    }
                    cx.invalidate();
                }
                return;
            }
            PaneMsg::LiveFrameReady => {
                self.live_frame_queued.store(false, Ordering::Release);
                let pending = self.pending_live.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(QueuedPicture { watch, conn_gen, capture, shot }) = pending
                    && self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch)
                    && capture.as_ref().is_none_or(CaptureGeneration::is_current)
                    && self.live_gen.accept_frame(watch, conn_gen)
                {
                    let had_shot = self.live.read(cx).has_shot();
                    let prev_size = self.state.live_pixel_size;
                    self.state.failure = None;
                    self.state.live_status = LiveStatus::Streaming;
                    self.state.on_live_picture(watch, conn_gen, shot.size[0], shot.size[1]);
                    self.live.update(cx, |w, cx| w.set_shot(shot, cx));
                    // B.1 (#5): tell the backend that the pane has accepted and
                    // displayed a live picture from this connection so remote
                    // Take Control can now be granted.
                    if let Some(src) = self.state.source() {
                        src.note_live_frame_accepted();
                    }
                    if !had_shot || prev_size != self.state.live_pixel_size {
                        let shape = self.state.info().and_then(|i| i.size).map(|(w, h)| (w as f32, h as f32));
                        self.live.update(cx, |w, _| w.set_shape(shape));
                        cx.invalidate();
                    }
                    if self.pending_take_control && self.state.shown_tab() == Tab::Live {
                        self.pending_take_control = false;
                        self.take_control(cx);
                    }
                }
                return;
            }
            PaneMsg::LiveDmabuf { watch, conn_gen, capture, buffer } => {
                if !self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch) || !capture.is_current() || !self.live_gen.accept_frame(watch, conn_gen) {
                    return (buffer.released)(buffer.id);
                }
                let had_shot = self.live.read(cx).has_shot();
                let prev_size = self.state.live_pixel_size;
                self.state.failure = None;
                self.state.live_status = LiveStatus::Streaming;
                self.state.on_live_picture(watch, conn_gen, buffer.width as usize, buffer.height as usize);
                let size = (buffer.width, buffer.height);
                let key = self.live.update(cx, |w, cx| {
                    w.set_live(size, cx);
                    w.external_key()
                });
                cx.set_external_buffer(key, Some(buffer));
                if let Some(src) = self.state.source() {
                    src.note_live_frame_accepted();
                }
                if !had_shot || prev_size != self.state.live_pixel_size {
                    cx.invalidate();
                }
                if self.pending_take_control && self.state.shown_tab() == Tab::Live {
                    self.pending_take_control = false;
                    self.take_control(cx);
                }
                return;
            }
            PaneMsg::LiveRefused { watch, conn_gen, capture } => {
                // A newer frame may show by now, and it was taken.
                if !self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch) || !capture.is_current() || self.live_gen.is_retired(watch, conn_gen) {
                    return;
                }
                // The desktop moved to another GPU. Watch again with what
                // it takes now, or in pictures if that hasn't changed.
                let now = olo_kit::external_modifiers(XRGB8888);
                self.modifiers = if now == self.modifiers { Vec::new() } else { now };
                self.watching = None;
                self.forget_live(cx);
                self.sync_watch(cx);
            }
            PaneMsg::LiveStatus { watch, conn_gen, status } => {
                if self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch) {
                    let newer_shown = match &status {
                        LiveStatus::Disconnected(msg) => {
                            let stale = self.forget_live_retired(watch, conn_gen, cx);
                            if !stale {
                                self.live.update(cx, |w, cx| w.clear(Some(SharedString::from(msg.clone())), cx));
                            }
                            stale
                        }
                        // B.1 (#5, #10): clear ONLY the retired generation's
                        // pixels so a newer connection's already-queued first
                        // keyframe is never erased.
                        LiveStatus::Reconnecting => self.forget_live_retired(watch, conn_gen, cx),
                        _ => false,
                    };
                    if !newer_shown {
                        let id = self.state.screen_id().cloned();
                        if self.state.on_live_status(status)
                            && let Some(id) = id
                        {
                            cx.emit(ScreenPaneEvent::Controlling(id, false));
                        }
                    }
                }
            }
            PaneMsg::LiveControl { watch, held, reason } => {
                if self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch) {
                    let prev_tab = self.state.tab();
                    let shown_tab = self.state.shown_tab();
                    let was_pending = self.state.control_pending;
                    let refusal = (!held && was_pending).then(|| reason.clone()).flatten();
                    let id = self.state.screen_id().cloned();
                    match self.state.on_remote_control(held, reason) {
                        Some(true) => {
                            if prev_tab != Tab::Live {
                                cx.emit(ScreenPaneEvent::TabChanged(Tab::Live));
                            }
                            self.sync_watch(cx);
                            self.sync_history(cx);
                            self.live_focus.focus(cx);
                            if let Some(id) = id {
                                cx.emit(ScreenPaneEvent::Controlling(id, true));
                            }
                        }
                        Some(false) => {
                            if let Some(id) = id {
                                cx.emit(ScreenPaneEvent::Controlling(id, false));
                            }
                        }
                        None => {
                            if let Some(msg) = refusal
                                && shown_tab != Tab::Live
                            {
                                self.alert(&tr!("Couldn’t take control: {}", msg), cx);
                            }
                        }
                    }
                }
            }
            PaneMsg::LocalControl { attempt, binding, revision, source, result } => {
                let pending = self.state.local_control_attempt == Some(attempt);
                let same_source = self.state.source().is_some_and(|s| Arc::ptr_eq(s, &source));
                let local = source.local_control_source();
                let current = local.is_some_and(|local| local.accepts_control_result(attempt, revision, result.as_ref().ok().copied()));
                if !pending || !same_source || self.source_binding_gen != binding || !current {
                    if let Some(local) = local {
                        local.cancel_control_attempt(attempt);
                    }
                    if pending {
                        self.stop_controlling(cx);
                        self.sync_watch(cx);
                    }
                    return;
                }
                let prev_tab = self.state.tab();
                let id = source.id().clone();
                self.state.local_control_attempt = None;
                self.state.control_pending = false;
                self.state.controlled_source = None;
                let result = result.map(|_| {
                    self.state.grant_control(source);
                    ControlAcquire::Acquired
                });
                self.apply_control_result(id, prev_tab, result, cx);
            }
            PaneMsg::LiveFailed { watch, conn_gen, capture, message } => {
                if self.watching.as_ref().is_some_and(|(_, id, _, _)| *id == watch) && capture.as_ref().is_none_or(CaptureGeneration::is_current) {
                    let stale = self.forget_live_retired(watch, conn_gen, cx);
                    if !stale {
                        self.live.update(cx, |w, cx| w.clear(Some(SharedString::from(message.clone())), cx));
                        let id = self.state.screen_id().cloned();
                        let refusal = (self.state.local_control_attempt.is_some() && self.state.shown_tab() != Tab::Live).then(|| message.clone());
                        if self.state.on_live_failed(message)
                            && let Some(id) = id
                        {
                            cx.emit(ScreenPaneEvent::Controlling(id, false));
                        }
                        if let Some(message) = refusal {
                            self.alert(&tr!("Couldn’t take control: {}", message), cx);
                            cx.invalidate();
                        }
                    }
                }
            }
            PaneMsg::Spaces(binding, result) => {
                if self.workspace_request != Some(binding) {
                    return;
                }
                self.workspace_request = None;
                if self.source_binding_gen != binding {
                    self.learn_spaces(cx);
                    return;
                }
                if let Ok(spaces) = result {
                    self.state.spaces = spaces;
                }
            }
            PaneMsg::Shot(shot_id, Ok(path)) => {
                self.state.finish_shot(shot_id);
                let message = tr!("The screenshot “{}” is saved.", path.file_name().and_then(|n| n.to_str()).unwrap_or(""));
                let me = cx.view_ref();
                open_alert(cx, "Take Screenshot", "screenshot", &message, &[olo_kit::tracker::LABEL, "OK"], move |choice, cx| {
                    if *choice == Some(0)
                        && let Err(e) = olo_kit::tracker::open(&path)
                    {
                        me.update(cx, move |p, cx| p.alert(&tr!("Tracker couldn’t show it: {}", e), cx));
                    }
                });
            }
            PaneMsg::Shot(shot_id, Err(e)) => {
                self.state.finish_shot(shot_id);
                if e != "cancelled" {
                    self.alert(&tr!("The screenshot couldn’t be made: {}", e), cx);
                }
            }
            PaneMsg::ExportTo { id, source, part, path, zoom } => {
                let Some(cancel) = self.state.begin_export(id.clone(), path.clone()) else {
                    return;
                };
                self.sync_history(cx);
                let me = self.me.clone();
                // (A name of its own: one started here unnamed takes the looper's,
                // `w>…`, and app_server makes a focused window's loopers realtime
                // by name: video encoding at realtime, Ben's export of 2026-11-15
                // ended the app.)
                let _ = std::thread::Builder::new().name("export".into()).spawn(move || {
                    let mut told = -1;
                    let result = source.export_video_cancellable(part.as_deref(), zoom, &path, &cancel, &mut |done| {
                        let pct = (done * 100.0) as i32;
                        if pct != told {
                            told = pct;
                            me.send(PaneMsg::ExportProgress { id: id.clone(), done });
                        }
                        !cancel.is_cancelled()
                    });
                    // Cleanup of temporary `.part` files belongs solely to their
                    // exclusive creator (`ExclusivePartFile`) — never unlink a
                    // guessed sibling filename here.
                    me.send(PaneMsg::Exported { id, result: result.map(|_| path) });
                });
            }
            PaneMsg::ExportProgress { id, done } => {
                if self.state.update_export_progress(&id, done)
                    && let Some(r) = &self.replay
                {
                    let ui = self.state.export_for_current();
                    r.update(cx, |r, cx| r.set_exporting(ui, cx));
                }
            }
            PaneMsg::Exported { id, result } => {
                let is_current = self.state.finish_export(&id);
                if is_current && let Some(r) = &self.replay {
                    r.update(cx, |r, cx| r.set_exporting(None, cx));
                }
                self.sync_history(cx);
                self.exported(&result, cx);
            }
            PaneMsg::Given { id, binding, launch, label, result } => {
                self.state.giving = false;
                let icon = if result.is_ok() { "warning" } else { "stop" };
                if self.matches_binding(&id, binding, launch)
                    && let Some(message) = give_result_alert(label.as_deref(), result)
                {
                    open_alert(cx, "Agent Screens", icon, &message, &["OK"], |_, _| {});
                }
            }
            PaneMsg::Started { id, binding, result } => {
                // A reconnect can give a different screen the same host key and name.
                if self.source_binding_gen != binding {
                    return;
                }
                match *result {
                    Ok(info) => {
                        if self.state.on_started_reply(&id, Some(info.clone())) {
                            cx.emit(ScreenPaneEvent::Started(info));
                        }
                    }
                    Err(e) => {
                        if self.state.on_started_reply(&id, None) {
                            self.alert(&tr!("The screen couldn’t be started: {}", screens::start_error_message(&e)), cx);
                        }
                    }
                }
            }
            PaneMsg::Stopped { id, source, started, launch, binding, result } => {
                if let Err(e) = result {
                    self.alert(&e, cx);
                } else {
                    if self.source_binding_gen == binding
                        && launch.is_none_or(|launch| source.launch_identity().is_none_or(|current| current == launch))
                        && self.state.on_stopped_reply(&id, &source, started.filter(|_| launch.is_none()))
                    {
                        cx.emit(ScreenPaneEvent::Controlling(id.clone(), false));
                    }
                    cx.emit(ScreenPaneEvent::Stopped(id));
                }
            }
            PaneMsg::Renamed(id, source, captured_info_rev, title, r) => match r {
                Ok(()) => {
                    // B.8 (#26/#27): never let a delayed Rename reply overwrite
                    // newer Follow metadata or a replacement source under the same ID.
                    if self.state.matches_captured_session(&id, &source, None)
                        && (id.is_local() || self.state.info_rev == captured_info_rev)
                        && let Some(info) = self.state.info.as_mut()
                    {
                        info.title = title.clone();
                    }
                    cx.emit(ScreenPaneEvent::Renamed(id, title));
                }
                Err(e) => {
                    self.alert(&e, cx);
                    cx.emit(ScreenPaneEvent::RenameFailed(id));
                }
            },
            PaneMsg::ClearChecked { id, source, binding, result } => {
                if self.clear_check_binding != Some(binding) {
                    return;
                }
                self.clear_check_binding = None;
                if self.source_binding_gen != binding || !self.state.matches_captured_session(&id, &source, None) {
                    return;
                }
                let Some(info) = self.state.info().filter(|i| !i.is_running()).cloned() else { return };
                match result {
                    Ok(checked) => self.confirm_clear(info, source, capture_clear_last_used(checked), cx),
                    Err(error) => self.alert(&error, cx),
                }
            }
            PaneMsg::Cleared(id, source, r) => {
                if let Err(e) = r {
                    let reason = e.trim_start_matches("olo-screen: ").trim_start_matches("olo screen: ");
                    let message = if reason == olo_screen_codec::history_files::STOP_TO_CLEAR { olo_kit::words::tr(olo_screen_codec::history_files::STOP_TO_CLEAR) } else { &e };
                    self.alert(message, cx);
                } else {
                    if self.state.matches_captured_session(&id, &source, None) {
                        self.replay = None;
                        self.forget_live(cx);
                    }
                    cx.emit(ScreenPaneEvent::Cleared(id));
                }
            }
        }
        // A screen come or gone changes what Live and History show.
        self.sync_watch(cx);
        self.sync_history(cx);
        cx.invalidate();
    }
}

struct WorkspaceChoice {
    index: u32,
    output: String,
    label: String,
}

fn workspace_choice(command: &str, spaces: &[(String, u32, String)]) -> Option<WorkspaceChoice> {
    let (target, label) = command.split_once('\t').map_or((command, None), |(target, label)| (target, Some(label)));
    let (index, output) = target.split_once(':')?;
    let index = index.parse::<u32>().ok()?;
    let label = label
        .or_else(|| spaces.iter().find(|(name, i, _)| name == output && *i == index).map(|(_, _, label)| label.as_str()))
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("Workspace {}", u64::from(index) + 1));
    Some(WorkspaceChoice { index, output: output.into(), label })
}

#[cfg(test)]
fn workspace_alert_report(failures: &[(u64, &str, bool)], stayed: bool) -> moving::Outcome {
    let went = moving::Went {
        pid: 40,
        now: 40,
        app_id: "olo.tracker".into(),
        windows: vec![101, 102, 103],
        how: "kit",
        note: None,
        not_placed: failures.iter().map(|&(window, why, confirmed_absent)| moving::NotPlaced { window, why: why.into(), confirmed_absent }).collect(),
    };
    let stayed = if stayed { [1, 2].map(|window| moving::Stayed { window, app_id: "olo.tracker".into(), why: "Tracker refused the move".into(), code: None }).into() } else { Vec::new() };
    moving::Outcome { went: vec![went], stayed }
}

#[cfg(test)]
#[test]
fn workspace_alerts_keep_the_chosen_place_and_show_each_reason_once() {
    if olo_kit::lint::own_program("pane::workspace_alerts_keep_the_chosen_place_and_show_each_reason_once").is_some() {
        return;
    }
    let german = std::env::var("OLO_LANGUAGE").is_ok_and(|language| language == "de");
    olo_kit::words::set(if german { "de" } else { "en" });
    let place = workspace_choice("1:DP:2\tD1 Workspace 2: Work", &[]).unwrap();
    assert_eq!((place.index, place.output.as_str(), place.label.as_str()), (1, "DP:2", "D1 Workspace 2: Work"));
    let legacy = workspace_choice("1:DP:2", &[("DP:2".into(), 1, "D1 Workspace 2".into())]).unwrap();
    assert_eq!(legacy.label, "D1 Workspace 2");

    let all = if german {
        format!("Die Fenster haben {} nicht erreicht. Sie liegen auf Ihrem Desktop.", place.label)
    } else {
        format!("The windows didn’t reach {}. They are on your desktop.", place.label)
    };
    let some = if german {
        format!("Einige Fenster haben {} nicht erreicht. Sie liegen auf Ihrem Desktop.", place.label)
    } else {
        format!("Some windows didn’t reach {}. They are on your desktop.", place.label)
    };
    let report = |failures: &[(u64, &str, bool)], stayed| give_result_alert(Some(&place.label), Ok(workspace_alert_report(failures, stayed)));
    let missing = "no display \"DP:2\"";
    let display = if german { "Bildschirm DP:2 ist nicht mehr verfügbar." } else { "Display DP:2 is no longer available." };
    let timeout = if german { "Fensterserver antwortet nicht." } else { "Window Server isn’t answering." };
    let all_failed = [(101, missing, false), (102, missing, false), (103, "window closed after arrival", true)];
    assert_eq!(report(&all_failed, false).unwrap(), format!("{all}\n\n{display}"));
    assert_eq!(report(&all_failed[..1], false).unwrap(), format!("{some}\n\n{display}"));
    let stayed = tr!("Some windows stayed on the agent screen.");
    let mixed = [(101, missing, false), (102, missing, false), (103, "compositor request timed out", false)];
    assert_eq!(report(&mixed, true).unwrap(), format!("{stayed} {some}\n\nTracker refused the move\n\n{display}\n\n{timeout}"));
    assert!(report(&all_failed[2..], false).is_none());
    assert!(give_result_alert(None, Ok(workspace_alert_report(&mixed, false))).is_none());
}

/// Translate the screen and compositor diagnostics at the window. The CLI
/// keeps the original reasons in its move report.
fn move_explanation(error: &str) -> String {
    let reason =
        error.strip_prefix("the person's display: ").or_else(|| error.strip_prefix("screen ")?.split_once(": ").filter(|(name, _)| screens::valid_name(name)).map(|(_, why)| why)).unwrap_or(error);
    if let Some(name) = reason.strip_prefix("no display named ").or_else(|| reason.strip_prefix("no display ")) {
        let name = serde_json::from_str::<String>(name).unwrap_or_else(|_| name.to_owned());
        return tr!("Display {} is no longer available.", name);
    }
    if let Some(name) = reason.strip_prefix("screen ").and_then(|s| s.strip_suffix(" is busy. Try again.")) {
        return tr!("{} is busy. Try moving its windows again later.", name.trim_matches('"'));
    }
    match reason {
        "" => tr!("Try again.").to_owned(),
        "window owner could not be verified" => tr!("Agent Screens couldn’t tell which app that window belongs to.").to_owned(),
        "no such window" => tr!("{} couldn’t find that window.", tr!("Agent Screens")),
        _ if reason.starts_with("compositor ") => tr!("{} isn’t answering.", tr!("Window Server")),
        _ if reason.starts_with("invalid compositor reply: ") || reason.starts_with("unexpected reply ") => tr!("The window server sent an unexpected reply.").to_owned(),
        _ if reason.starts_with("no workspace at index ") || reason.starts_with("workspace ") && reason.contains(" is outside the desktop's ") => {
            tr!("The selected workspace is no longer available.").to_owned()
        }
        _ if reason.starts_with("screen ") && reason.ends_with(" has no windows to give") => tr!("There are no windows to move on this screen.").to_owned(),
        _ if reason.starts_with("there's no screen ") || reason.starts_with("the session for screen ") || reason.ends_with("refusing to move its windows") => {
            tr!("The screen or its connection changed. Try again.").to_owned()
        }
        _ => error.to_owned(),
    }
}

pub(crate) fn give_result_alert(place: Option<&str>, result: Result<moving::Outcome, String>) -> Option<String> {
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => return Some(format!("{}\n\n{}", tr!("The windows couldn’t be moved."), move_explanation(error.trim()))),
    };
    let mut headings = Vec::new();
    let mut reasons = Vec::new();
    if !outcome.stayed.is_empty() {
        let heading = if outcome.went.is_empty() { tr!("The windows couldn’t be moved.") } else { tr!("Some windows stayed on the agent screen.") };
        headings.push(heading.to_owned());
        // Applications supply their own refusal text.
        reasons.extend(outcome.stayed.into_iter().map(|s| s.why));
    }
    if let Some(place) = place {
        let mut on_desktop: usize = outcome.went.iter().map(|went| went.windows.len()).sum();
        let mut failed = 0;
        for failure in outcome.went.iter().flat_map(|went| &went.not_placed) {
            if failure.confirmed_absent {
                on_desktop -= 1;
            } else {
                failed += 1;
                reasons.push(move_explanation(&failure.why));
            }
        }
        if failed != 0 {
            headings.push(if headings.is_empty() && failed == on_desktop {
                tr!("The windows didn’t reach {}. They are on your desktop.", place)
            } else {
                tr!("Some windows didn’t reach {}. They are on your desktop.", place)
            });
        }
    }
    if headings.is_empty() {
        return None;
    }
    // The kit draws the first paragraph in bold. Keep both consequences
    // together when some windows stayed and others missed their workspace.
    let mut message = headings.join(" ");
    let mut seen = HashSet::new();
    for reason in reasons {
        if !reason.is_empty() && !seen.contains(&reason) {
            message.push_str("\n\n");
            message.push_str(&reason);
            seen.insert(reason);
        }
    }
    Some(message)
}

impl View for ScreenPane {
    type Message = PaneMsg;

    fn message(&mut self, msg: PaneMsg, cx: &mut Cx<Self>) {
        self.told(msg, cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(info) = self.state.info().cloned() else {
            return div().size_full().into_any_element();
        };
        self.sync_history(cx);
        let running = info.is_running();
        let pane_w = self.width.unwrap_or_else(|| f32::from(cx.viewport_size().width));
        let pane_h = self.height.unwrap_or_else(|| f32::from(cx.viewport_size().height));
        let shown = self.state.shown_tab();
        let compact_page = pane_h < 260.0;
        let short_shares = compact_page && shown == Tab::Passwords && matches!(info.capabilities.passwords, PasswordsMode::Local(_));
        // The title field lives in the header. Keep it there while editing,
        // even when a horizontal tile would put the title beside the tabs.
        let editing_title = self.renaming.is_some();
        let mut layout = plan_pane_chrome(pane_w, pane_h, running && shown == Tab::Live, self.live_only_when_cramped && !editing_title);
        if compact_page && shown != Tab::Live {
            layout.hide_subtitle = true;
            layout.outer_py = m::TIGHT;
            layout.outer_gap = m::TIGHT;
            layout.wrap_buttons = false;
        }
        let tabs = self.state.tabs();
        let labels: Vec<SharedString> = tabs.iter().map(|t| SharedString::from(t.label())).collect();
        let i = tabs.iter().position(|t| *t == shown).unwrap_or(0);
        let mut tab_view = TabView::new("screen-tabs", labels, i);
        let (layout, mut inset) = layout.outer_insets(self.host_insets);
        if self.beside_sheet && !running || pane_w < NARROW_HEADER_WRAP_W {
            let whole = tab_view.whole_width();
            inset = ((pane_w - whole) / 2.0).floor().clamp(0.0, inset);
            if pane_w < whole {
                tab_view = tab_view.fit_names();
            }
        }
        // Only a recording needs room for Search and playback. Keep the
        // tabs in place as the person switches to Stats or Passwords.
        let area_h = layout.tab_content_height(pane_h, self.hide_header_actions);
        let inline_recording = !editing_title
            && shown != Tab::Live
            && pane_w >= INLINE_TABS_W
            && area_h < m::CONTROL_HEIGHT + m::TIGHT + olo_kit::widgets::list_height(1, m::LIST_ROW, false)
            && self.replay.as_ref().is_some_and(|replay| {
                let r = replay.read(cx);
                r.loaded() && r.unavailable().is_none() && (!r.actions().is_empty() || r.has_frames())
            });
        let page_inset = if inline_recording { m::WINDOW_INSET - layout.outer_py } else { m::WINDOW_INSET };
        let area_w = (pane_w - 2.0 * (inset + page_inset)).max(120.0);
        if let Some(replay) = &self.replay {
            let area_h = if inline_recording { pane_h - 2.0 * m::WINDOW_INSET - olo_kit::widgets::TAB_HEIGHT } else { area_h };
            replay.update(cx, |r, cx| {
                if r.width != area_w || r.height != area_h || r.running != running || r.compact_empty != compact_page {
                    r.width = area_w;
                    r.height = area_h;
                    r.running = running;
                    r.compact_empty = compact_page;
                    cx.invalidate();
                }
            });
        }
        let show_disconnected_history = matches!(shown, Tab::History | Tab::Stats)
            && should_show_disconnected_for_history(
                info.capabilities.host_disconnected,
                self.replay.as_ref().map(|r| {
                    let r = r.read(cx);
                    (r.loaded(), r.actions().is_empty(), r.unavailable().is_some())
                }),
            );
        let content: Element = if show_disconnected_history {
            self.disconnected_panel(&info, false, cx)
        } else {
            match (shown, &self.replay) {
                (Tab::Live, _) => self.live_tab(layout, cx),
                (Tab::History, Some(replay)) => replay.element(),
                (Tab::Stats, Some(replay)) => stats::view(replay, running, area_w, compact_page, &self.stats_scroll, cx),
                (Tab::Passwords, _) => match &info.capabilities.passwords {
                    PasswordsMode::Local(screen_name) => {
                        if self.shares.as_ref().is_none_or(|(n, _)| n != screen_name) {
                            let for_screen = screen_name.clone();
                            self.shares = Some((screen_name.clone(), cx.new_view(|cx| Shares::new(Some(for_screen), cx))));
                        }
                        let (_, shares) = self.shares.as_ref().expect("made");
                        shares.update(cx, |s, cx| {
                            if s.width != area_w || s.short != short_shares {
                                s.width = area_w;
                                s.short = short_shares;
                                cx.invalidate();
                            }
                        });
                        shares.element()
                    }
                    PasswordsMode::Unavailable(reason) => tab_placeholder(reason.clone(), None, "passwords", compact_page, &self.passwords_scroll),
                    PasswordsMode::Elsewhere { title, detail } => tab_placeholder(title.clone(), Some(detail.clone().into()), "passwords", compact_page, &self.passwords_scroll),
                },
                (_, None) => div().into_any_element(),
            }
        };
        if layout.live_only && shown == Tab::Live {
            return div().size_full().child(content).into_any_element();
        }
        let tab_count = tabs.len();
        let tab_strs: Vec<&str> = tabs.iter().map(|t| t.label()).collect();
        let tab_view = tab_view.on_select(cx.listener(move |p: &mut ScreenPane, i: &usize, cx| {
            if let Some(tab) = tabs.get(*i) {
                p.set_tab(*tab, cx);
            }
        }));
        let tab_body = if inline_recording || layout.hide_footer_caption && shown == Tab::Live {
            let pad = if inline_recording { olo_kit::widgets::tabs::fill_reach() - layout.outer_py } else { COMPACT_WELL_PAD };
            let mut pages: Vec<Element> = Vec::with_capacity(tab_count);
            let mut page = Some(div().size_full().p(px(pad)).child(content).into_any_element());
            for idx in 0..tab_count {
                if idx == i {
                    pages.push(page.take().unwrap());
                } else {
                    pages.push(div().into_any_element());
                }
            }
            tab_view.pages(pages).fill_page(i).into_any_element()
        } else {
            tab_view.child(content).into_any_element()
        };
        let inline = inline_recording || !editing_title && layout.compact_inline_tabs && shown == Tab::Live;
        let tab_outer_w = pane_w - 2.0 * inset;
        if inline && let Some(left) = inline_bar_left(&tab_strs, tab_outer_w, self.host_insets && shown == Tab::Live) {
            let inline_bar = self.compact_inline_bar(&info, cx);
            return div()
                .size_full()
                .px(px(inset))
                .py(px(layout.outer_py))
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .flex()
                        .flex_col()
                        .child(div().flex_1().min_h_0().child(tab_body))
                        .child(div().absolute().top_0().left(px(left)).right_0().h(px(olo_kit::widgets::TAB_HEIGHT)).child(inline_bar)),
                )
                .into_any_element();
        }
        let header = self.header(layout, pane_w - 2.0 * inset, cx);
        div().size_full().px(px(inset)).py(px(layout.outer_py)).flex().flex_col().gap(px(layout.outer_gap)).child(header).child(div().flex_1().min_h_0().child(tab_body)).into_any_element()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactStatusTone {
    Running,
    Control,
    Warning,
    Error,
    Muted,
}

fn inline_control_width() -> f32 {
    control_width(true).max(104.0)
}

fn inline_screen_menu() -> Button {
    Button::new("Screen").menu().small().id("screen-overflow").min_width(0.0)
}

/// Use the existing short header if the translated buttons would
/// squeeze the screen name into the gap between them and the last tab.
fn inline_bar_left(tabs: &[&str], width: f32, reserve_title: bool) -> Option<f32> {
    let left = tab_view_tabs_right_edge(tabs, width) + 14.0;
    if reserve_title {
        let buttons = inline_control_width() + HEADER_BTN_GAP + inline_screen_menu().natural_width();
        let face = INLINE_ICON + m::TIGHT + ACTION_MIN;
        if width - left < face + m::SPACING + buttons {
            return None;
        }
    }
    Some(left)
}

/// Exact right edge of the last rendered tab in `TabView::places` (matching
/// `crates/kit/src/widgets/tabs.rs` `FIRST = 8.0`, `pad_pref = 20.0 / 14.0`,
/// `least = 12.0 / 6.0`, `gap = 2.0 / 3.0`) so `compact_inline_bar` clears the
/// `Passwords` tab's bottom-right foot by a full 14 pt on wide tiles (Opus #4 / Neon-look #1).
fn tab_view_tabs_right_edge(tab_strs: &[&str], outer_w: f32) -> f32 {
    const TAB_FIRST: f32 = 8.0;
    let platinum = theme::palette().theme == "platinum";
    let (pad_pref, least, gap) = if platinum { (14.0_f32, 6.0_f32, 3.0_f32) } else { (20.0_f32, 12.0_f32, 2.0_f32) };
    let bold = style::ui_font(FontWeight::BOLD);
    let names: Vec<f32> = tab_strs.iter().map(|t| f32::from(style::text_width(olo_kit::words::of_text(t), style::PLAIN_SIZE, bold.clone()))).collect();
    let n = names.len().max(1) as f32;
    let room = (outer_w - 2.0 * TAB_FIRST - gap * (n - 1.0)).max(0.0);
    let sum_names: f32 = names.iter().sum();
    let pad = ((room - sum_names) / (2.0 * n)).clamp(least, pad_pref);
    let widths_sum: f32 = names.iter().map(|w| w + 2.0 * pad).sum();
    (TAB_FIRST + widths_sum.min(room) + gap * (n - 1.0)).ceil()
}

/// End-truncate a monospace command string cleanly at a word/token boundary
/// without ever slicing words in the middle (Opus #3 / Neon-look #2).
fn truncate_command_clean(g: &mut Painter, cmd: &str, font_size: f32, font: &olo_kit::Font, max_w: Pixels) -> String {
    let measure = |s: &str| {
        let runs = [TextRun { len: s.len(), font: font.clone(), color: olo_kit::Hsla::black(), background_color: None, underline: None, strikethrough: None, size: Some(px(font_size)) }];
        g.text_system().shape_line(SharedString::from(s.to_owned()), px(style::PLAIN_SIZE), &runs, None).width
    };
    if measure(cmd) <= max_w {
        return cmd.to_owned();
    }
    // Try progressively shorter prefixes ending cleanly at whitespace/token boundaries first.
    let mut best: Option<String> = None;
    let mut last_space = 0usize;
    for (idx, ch) in cmd.char_indices() {
        if ch.is_whitespace() && idx > last_space {
            let trimmed = cmd[..idx].trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '&' | '·' | ',' | ':'));
            if !trimmed.is_empty() {
                let candidate = format!("{trimmed}…");
                if measure(&candidate) <= max_w {
                    best = Some(candidate);
                } else {
                    break;
                }
            }
            last_space = idx;
        }
    }
    if let Some(b) = best {
        return b;
    }
    // Single very long token: truncate cleanly from the end on a char boundary.
    let mut cut = 0usize;
    for (idx, _) in cmd.char_indices().skip(1) {
        let candidate = format!("{}…", &cmd[..idx]);
        if measure(&candidate) <= max_w {
            cut = idx;
        } else {
            break;
        }
    }
    if cut > 0 { format!("{}…", &cmd[..cut]) } else { "…".to_owned() }
}

/// Analytical Live preview fit scale (`drawn_width / logical_screen_width`)
/// matching [`ScreenPane::body`], [`TabView`], and [`PictureWell::paint`] so
/// host status bars report the exact zoom percentage on the same frame after
/// any window resize or tile change (Opus #1 / Neon-look #1).
/// The scale a pane of `pane_w` × `pane_h` points draws a running screen of `screen_w` ×
/// `screen_h` at on its Live tab, its header's buttons shown: for a host weighing one layout
/// of its own against another by the screen each leaves (Agent Armada's fill sheet, beside
/// the screen or under it). `live_only_when_cramped` as the host would set it
/// ([`ScreenPane::set_live_only_when_cramped`]).
pub fn fit_scale_in(pane_w: f32, pane_h: f32, live_only_when_cramped: bool, screen_w: f32, screen_h: f32) -> Option<f32> {
    analytical_live_fit_scale(pane_w, pane_h, false, live_only_when_cramped, false, screen_w, screen_h)
}

/// Like [`fit_scale_in`] when the host already provides the outside
/// margins ([`ScreenPane::set_host_insets`]).
pub fn fit_scale_in_page(pane_w: f32, pane_h: f32, live_only_when_cramped: bool, screen_w: f32, screen_h: f32) -> Option<f32> {
    analytical_live_fit_scale(pane_w, pane_h, false, live_only_when_cramped, true, screen_w, screen_h)
}

fn analytical_live_fit_scale(pane_w: f32, pane_h: f32, hide_header_actions: bool, live_only_when_cramped: bool, host_insets: bool, sw: f32, sh: f32) -> Option<f32> {
    if pane_w <= 0.0 || pane_h <= 0.0 || sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let (layout, inset) = plan_pane_chrome(pane_w, pane_h, true, live_only_when_cramped).outer_insets(host_insets);
    let tab_outer_w = (pane_w - 2.0 * inset).max(1.0);
    let tab_h = olo_kit::widgets::TAB_HEIGHT;
    let frame_pts = 2.0_f32;
    let (well_w, well_h) = if layout.live_only {
        (pane_w, pane_h)
    } else if layout.compact_inline_tabs && (!host_insets || inline_bar_left(&Tab::RUNNING.map(Tab::label), tab_outer_w, true).is_some()) {
        let tab_outer_h = (pane_h - 2.0 * layout.outer_py).max(1.0);
        let w = (tab_outer_w - 2.0 * frame_pts - 2.0 * COMPACT_WELL_PAD).max(1.0);
        let h = (tab_outer_h - tab_h - 2.0 * frame_pts - 2.0 * COMPACT_WELL_PAD).max(1.0);
        (w, h)
    } else if layout.hide_footer_caption {
        let tab_outer_h = (pane_h - 2.0 * layout.outer_py - COMPACT_HEADER_H - layout.outer_gap).max(1.0);
        let w = (tab_outer_w - 2.0 * frame_pts - 2.0 * COMPACT_WELL_PAD).max(1.0);
        let h = (tab_outer_h - tab_h - 2.0 * frame_pts - 2.0 * COMPACT_WELL_PAD).max(1.0);
        (w, h)
    } else {
        let live_gap = if layout.outer_gap < m::SPACING { layout.outer_gap } else { m::SPACING };
        let w = (tab_outer_w - 2.0 * m::WINDOW_INSET).max(1.0);
        let tab_content_h = layout.tab_content_height(pane_h, hide_header_actions).max(1.0);
        let h = (tab_content_h - live_gap - m::CONTROL_HEIGHT).max(1.0);
        (w, h)
    };
    let inner_w = (well_w - 4.0).max(1.0);
    let inner_h = (well_h - 4.0).max(1.0);
    let pad = if inner_h < 130.0 { m::TIGHT } else { m::SPACING };
    let rw = (inner_w - 2.0 * pad).max(1.0);
    let rh = (inner_h - 2.0 * pad).max(1.0);
    let aspect = sw / sh;
    let pw = if rw / rh > aspect { rh * aspect } else { rw };
    let ratio = pw / sw;
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

/// Whether `Tab::History` / `Tab::Stats` should render the disconnected panel
/// instead of `Replay` / `stats::view` (Agy-review R2 #3): when disconnected,
/// show `disconnected_panel` if no replay exists, if initial history never
/// finished loading (`!loaded`), or if it has no cached actions and holds a
/// disconnect/unavailable error — while preserving already-loaded cached
/// read-only History & Stats.
fn should_show_disconnected_for_history(host_disconnected: bool, replay_state: Option<(bool, bool, bool)>) -> bool {
    if !host_disconnected {
        return false;
    }
    match replay_state {
        None => true,
        Some((loaded, actions_empty, has_unavailable)) => !loaded || (actions_empty && has_unavailable),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    use olo_kit::Point;
    use olo_screen_codec::{Frame, FrameIndex, FrameMark};

    use super::*;
    use crate::source::{HistoryEvent, HistoryHandle, NoopHandle, PaneCapabilities};

    #[test]
    fn action_log_replay_activity_reports_a_loaded_empty_history() {
        let id = ScreenId::local("qa");
        let click = history::Action { at: 148, ms: 3, kind: "click".into(), ..Default::default() };
        let placeholder = history::Action { kind: "oversized".into(), ..Default::default() };
        assert!(replay_activity_event(&id, false, &[]).is_none());
        let real = [click, placeholder.clone()];
        assert_eq!(replay_last_used(&real), Some(151));
        assert!(matches!(replay_activity_event(&id, true, &real), Some(ScreenPaneEvent::Used(shown, Some(151))) if shown == id));
        assert!(matches!(replay_activity_event(&id, true, &[]), Some(ScreenPaneEvent::Used(shown, None)) if shown == id));
        assert!(matches!(replay_activity_event(&id, true, &[placeholder]), Some(ScreenPaneEvent::Used(shown, None)) if shown == id));
    }

    #[test]
    fn action_log_array_cannot_supply_a_clear_confirmation() {
        use std::io::Write as _;
        let folder = crate::test_dir::new("replay-clear-token-");
        let runtime = folder.path().join("rt");
        let root = folder.path().join("state");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(root.join("qa")).unwrap();
        let path = root.join("qa/actions.jsonl");
        std::fs::write(&path, b"{\"at\":148,\"kind\":\"click\"}\n").unwrap();
        let listed = history::last_used_fast_checked_in(&root, "qa").unwrap();
        let mut reader = history::Reader::default();
        let (actions, _) = reader.more_checked_in(&root, "qa").unwrap();
        assert_eq!(actions.last().unwrap().at, 148);
        assert_eq!(capture_clear_last_used(listed), Some(148));
        writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), r#"[150,0,"click"]"#).unwrap();
        let replay = reader.more_checked_in(&root, "qa");
        let refused_row = replay.is_err();
        let confirmed = capture_clear_last_used(listed);
        history::record_in(&root, "qa", &history::Action { at: 147, ms: 1, kind: "click".into(), ..Default::default() });
        let receipt = olo_screen_codec::history_files::queue_action(root.clone(), "qa".into(), r#"{"at":149,"ms":0,"kind":"passkey"}"#.into()).unwrap();
        receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
        assert_eq!(history::last_used_fast_in(&root, "qa"), Some(150));
        let before = std::fs::read(&path).unwrap();
        let refused_clear = screens::clear_history_if_stopped_expected_in(&runtime, &root, "qa", Some(0), confirmed).is_err_and(|err| err.contains("newer activity"));
        assert_eq!((refused_row, confirmed, refused_clear, std::fs::read(&path).ok() == Some(before)), (true, Some(148), true, true));
    }

    #[test]
    fn action_log_replay_cannot_raise_clear_above_an_unterminated_tail() {
        let folder = crate::test_dir::new("replay-older-tail-");
        let runtime = folder.path().join("rt");
        let root = folder.path().join("state");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(root.join("qa")).unwrap();
        let path = root.join("qa/actions.jsonl");
        std::fs::write(&path, b"{\"at\":150,\"ms\":0,\"kind\":\"click\"}\n{\"at\":148,\"ms\":0,\"kind\":\"click\"}").unwrap();
        let listed = history::last_used_fast_checked_in(&root, "qa").unwrap();
        assert_eq!(listed, Some(148));
        let (actions, _) = history::Reader::default().more_checked_in(&root, "qa").unwrap();
        assert_eq!(actions.last().unwrap().at, 150);
        let confirmed = capture_clear_last_used(listed);
        history::record_in(&root, "qa", &history::Action { at: 147, ms: 1, kind: "click".into(), ..Default::default() });
        let direct = history::last_used_fast_in(&root, "qa");
        let receipt = olo_screen_codec::history_files::queue_action(root.clone(), "qa".into(), r#"{"at":149,"kind":"passkey"}"#.into()).unwrap();
        receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
        let queued = history::last_used_fast_in(&root, "qa");
        let before = std::fs::read(&path).unwrap();
        let refused = screens::clear_history_if_stopped_expected_in(&runtime, &root, "qa", Some(0), confirmed).is_err_and(|err| err.contains("newer activity"));
        let unknown = capture_clear_last_used(None);
        assert_eq!((confirmed, direct, queued, refused, std::fs::read(&path).ok() == Some(before), unknown), (Some(148), Some(149), Some(150), true, true, Some(0)));
    }

    #[test]
    fn action_log_clear_accepts_an_unchanged_unterminated_newer_tail() {
        let folder = crate::test_dir::new("replay-newer-tail-");
        let runtime = folder.path().join("rt");
        let root = folder.path().join("state");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(root.join("qa")).unwrap();
        let path = root.join("qa/actions.jsonl");
        std::fs::write(&path, b"{\"at\":148,\"kind\":\"click\"}\n{\"at\":150,\"kind\":\"click\"}").unwrap();
        let checked = history::last_used_fast_checked_in(&root, "qa").unwrap();
        let (actions, _) = history::Reader::default().more_checked_in(&root, "qa").unwrap();
        assert_eq!(actions.last().unwrap().at, 148);
        let confirmed = capture_clear_last_used(checked);
        let cleared = screens::clear_history_if_stopped_expected_in(&runtime, &root, "qa", Some(0), confirmed).is_ok();
        assert_eq!((checked, confirmed, cleared, !path.exists()), (Some(150), Some(150), true, true));
    }

    #[derive(Default)]
    struct MockLog {
        controlled_calls: Vec<bool>,
        inputs: Vec<Vec<SyntheticEvent>>,
        /// Text, and how many of `inputs` came before it.
        texts: Vec<(usize, String)>,
        clipboard_joins: usize,
        clipboard_drops: usize,
        renames: Vec<Option<String>>,
        /// The modifiers each live watch was started with.
        watches: Vec<Vec<u64>>,
    }

    struct ClipboardGuard(Arc<Mutex<MockLog>>);
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            self.0.lock().unwrap().clipboard_drops += 1;
        }
    }

    type TestQuery<T> = mpsc::Sender<mpsc::Sender<Result<T, String>>>;
    type LiveCallback = Box<dyn Fn(LiveEvent) + Send + Sync>;
    type HistoryCallback = Box<dyn Fn(HistoryEvent) + Send + Sync>;

    struct MockSource {
        id: ScreenId,
        info: Mutex<ScreenInfo>,
        log: Arc<Mutex<MockLog>>,
        allow_clipboard: bool,
        workspace_queries: Option<TestQuery<Vec<(String, u32, String)>>>,
        give_queries: Option<TestQuery<moving::Outcome>>,
        history_callbacks: Option<mpsc::Sender<HistoryCallback>>,
        live_callbacks: Option<mpsc::Sender<LiveCallback>>,
        /// Each batch of input, as it is sent.
        inputs_told: Option<mpsc::Sender<Vec<SyntheticEvent>>>,
        /// Its screen took `OwnRepeats` (`ScreenSource::forwards_repeats`).
        repeats: bool,
    }

    impl MockSource {
        fn local_running(name: &str) -> Arc<MockSource> {
            let id = ScreenId::local(name);
            let info = ScreenInfo {
                id: id.clone(),
                title: None,
                state: ScreenState::Running,
                size: Some((1440, 900)),
                scale: 1.0,
                sound: false,
                started_ms: None,
                last_used_ms: None,
                disconnected_at_ms: None,
                actions: None,
                controlled: false,
                owner: None,
                capabilities: PaneCapabilities::local(name),
            };
            Arc::new(MockSource {
                id,
                info: Mutex::new(info),
                log: Arc::default(),
                allow_clipboard: true,
                workspace_queries: None,
                give_queries: None,
                history_callbacks: None,
                live_callbacks: None,
                inputs_told: None,
                repeats: false,
            })
        }

        fn remote_running(host_id: &str, host_label: &str, name: &str, can_control: bool, reason: Option<&str>) -> Arc<MockSource> {
            let id = ScreenId::host(host_id, host_label, name);
            let mut caps = PaneCapabilities::remote_default();
            caps.can_control = can_control;
            caps.control_disabled_reason = reason.map(str::to_owned);
            let info = ScreenInfo {
                id: id.clone(),
                title: None,
                state: ScreenState::Running,
                size: Some((1280, 800)),
                scale: 1.0,
                sound: false,
                started_ms: Some(1_000),
                last_used_ms: None,
                disconnected_at_ms: None,
                actions: None,
                controlled: false,
                owner: None,
                capabilities: caps,
            };
            Arc::new(MockSource {
                id,
                info: Mutex::new(info),
                log: Arc::default(),
                allow_clipboard: false,
                workspace_queries: None,
                give_queries: None,
                history_callbacks: None,
                live_callbacks: None,
                inputs_told: None,
                repeats: false,
            })
        }
    }

    impl ScreenSource for MockSource {
        fn id(&self) -> &ScreenId {
            &self.id
        }
        fn info(&self) -> ScreenInfo {
            self.info.lock().unwrap().clone()
        }
        fn watch_live(&self, modifiers: Vec<u64>, on_event: LiveCallback) -> Box<dyn LiveHandle> {
            self.log.lock().unwrap().watches.push(modifiers);
            if let Some(callbacks) = &self.live_callbacks {
                let _ = callbacks.send(on_event);
            }
            Box::new(NoopHandle)
        }
        fn set_controlled(&self, on: bool) -> Result<(), String> {
            self.log.lock().unwrap().controlled_calls.push(on);
            self.info.lock().unwrap().controlled = on;
            Ok(())
        }
        fn send_input(&self, events: Vec<SyntheticEvent>) {
            if let Some(told) = &self.inputs_told {
                let _ = told.send(events.clone());
            }
            self.log.lock().unwrap().inputs.push(events);
        }
        fn takes_text(&self) -> bool {
            // (As the clipboard's: a screen of this computer.)
            self.allow_clipboard
        }
        fn forwards_repeats(&self) -> bool {
            self.repeats
        }
        fn send_text(&self, text: String) {
            let mut log = self.log.lock().unwrap();
            let before = log.inputs.len();
            log.texts.push((before, text));
        }
        fn join_clipboard(&self) -> Option<Box<dyn Send>> {
            if self.allow_clipboard {
                self.log.lock().unwrap().clipboard_joins += 1;
                Some(Box::new(ClipboardGuard(self.log.clone())))
            } else {
                None
            }
        }
        fn follow_history(&self, on_event: HistoryCallback) -> Box<dyn HistoryHandle> {
            if let Some(callbacks) = &self.history_callbacks {
                callbacks.send(on_event).unwrap_or_else(|_| panic!("history fixture was dropped"));
            }
            Box::new(NoopHandle)
        }
        fn frame_at(&self, _: u64) -> Result<Option<(u64, Frame)>, String> {
            Ok(None)
        }
        fn export_video(&self, _: Option<&[usize]>, _: usize, _: &Path, _: &mut dyn FnMut(f32) -> bool) -> Result<export::Made, String> {
            Err("mock".into())
        }
        fn start(&self) -> Result<ScreenInfo, String> {
            let mut info = self.info.lock().unwrap();
            info.state = ScreenState::Running;
            Ok(info.clone())
        }
        fn stop(&self) -> Result<(), String> {
            self.info.lock().unwrap().state = ScreenState::Stopped;
            Ok(())
        }
        fn clear_history(&self) -> Result<(), String> {
            Ok(())
        }
        fn rename(&self, title: Option<&str>) -> Result<(), String> {
            self.log.lock().unwrap().renames.push(title.map(str::to_owned));
            self.info.lock().unwrap().title = title.map(str::to_owned);
            Ok(())
        }
        fn person_workspaces(&self) -> Result<Vec<(String, u32, String)>, String> {
            let Some(queries) = &self.workspace_queries else { return Ok(Vec::new()) };
            let (reply, result) = mpsc::channel();
            queries.send(reply).map_err(|e| e.to_string())?;
            result.recv_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?
        }
        fn give_windows(&self, _: Option<screens::LaunchIdentity>, _: Option<(u32, String)>) -> Result<moving::Outcome, String> {
            let Some(queries) = &self.give_queries else { return Err("no move fixture".into()) };
            let (reply, result) = mpsc::channel();
            queries.send(reply).map_err(|e| e.to_string())?;
            result.recv_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?
        }
    }

    fn change_pane(window: &olo_kit::WindowHandle<ScreenPane>, change: impl FnOnce(&mut ScreenPane, &mut Cx<ScreenPane>) + Send + 'static) {
        let (done, called) = mpsc::channel();
        window.with(move |cx| {
            cx.update_main_view(change).unwrap();
            done.send(()).unwrap();
        });
        called.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn action_log_cached_replay_interactions_do_not_report_activity() {
        struct ActivityHost {
            pane: Child<ScreenPane>,
            used: Vec<Option<u64>>,
        }
        impl View for ActivityHost {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div().size_full().child(&self.pane).into_any_element()
            }
        }

        let _lint = olo_kit::lint::Lint::new();
        let (callbacks, history) = mpsc::channel();
        let source = |disconnected: bool| {
            let mut source = MockSource::remote_running("h1", "dev-box", "C", false, None);
            {
                let mut info = source.info.lock().unwrap();
                info.state = ScreenState::Stopped;
                info.started_ms = None;
                info.capabilities.can_export_discontiguous = false;
                info.capabilities.host_disconnected = disconnected;
            }
            Arc::get_mut(&mut source).unwrap().history_callbacks = Some(callbacks.clone());
            source
        };
        let first = source(false);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Replay activity test", 1000.0, 800.0), move |cx| {
            let pane = cx.new_view(|cx| ScreenPane::new(Tab::History, cx));
            cx.subscribe(&pane, |host: &mut ActivityHost, event: &ScreenPaneEvent, _| {
                if let ScreenPaneEvent::Used(_, at) = event {
                    host.used.push(*at);
                }
            });
            pane.update(cx, |pane, cx| pane.set_source(Some(first), cx));
            ActivityHost { pane, used: Vec::new() }
        });
        let wait = Duration::from_secs(5);
        let first_history = history.recv_timeout(wait).unwrap();
        let click = |at, text: &str| history::Action { at, kind: "click".into(), args: vec![text.into()], ..Default::default() };
        first_history(HistoryEvent::loaded(vec![click(148, "first"), click(151, "last")], true, Arc::default()));
        olo_kit::lint::until_drawn(&window, "initial history activity", |host, _| host.used == [Some(151)]);

        let offline = source(true);
        window.update(move |host, cx| {
            host.used.clear();
            host.pane.update(cx, |pane, cx| pane.set_source(Some(offline), cx));
        });
        let _offline_history = history.recv_timeout(wait).unwrap();
        let reconnect = source(false);
        window.update(move |host, cx| host.pane.update(cx, |pane, cx| pane.set_source(Some(reconnect), cx)));
        let current_history = history.recv_timeout(wait).unwrap();
        olo_kit::lint::until_drawn(&window, "cached replay after reconnect", |host, cx| host.pane.read(cx).latest_used(cx).is_some_and(|(_, at)| at == 151));

        window.update(|host, cx| {
            host.pane.update(cx, |pane, cx| {
                pane.replay.as_ref().unwrap().update(cx, |replay, cx| replay.choose_search_for_test("click", cx));
            });
        });
        olo_kit::lint::until_drawn(&window, "cached history search", |host, cx| host.pane.read(cx).replay.as_ref().is_some_and(|r| r.read(cx).filtered(cx) == Some(true)));
        let after_search = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|host: &mut ActivityHost, _| host.used.len()).unwrap());

        let row = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Row" && n.name.as_ref().is_some_and(|name| name.contains("first"))).expect("first cached action row");
        let at = point(px(row.x + row.width / 2.0), px(row.y + row.height / 2.0));
        olo_kit::lint::drawn(&window, move |cx| cx.headless_click(at));
        olo_kit::lint::until_drawn(&window, "cached action selection", |host, cx| host.pane.read(cx).replay.as_ref().is_some_and(|r| r.read(cx).playhead() == 148));
        let after_selection = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|host: &mut ActivityHost, _| host.used.len()).unwrap());

        assert!(!olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|host: &mut ActivityHost, cx| host.pane.read(cx).menu_state(cx).can_screenshot).unwrap()));
        let frames = Arc::new(FrameIndex { frames: vec![FrameMark { at: 152, key: true }], last_size: Some((1280, 800)) });
        current_history(HistoryEvent::loaded(Vec::new(), false, frames));
        olo_kit::lint::until_drawn(&window, "updated history index and screenshot menu", |host, cx| {
            let pane = host.pane.read(cx);
            pane.replay.as_ref().is_some_and(|r| r.read(cx).has_frames()) && pane.menu_state(cx).can_screenshot && pane.latest_used(cx).is_some_and(|(_, at)| at == 151)
        });
        let after_index = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|host: &mut ActivityHost, _| host.used.len()).unwrap());

        current_history(HistoryEvent::Failed("fixture reload failed".into()));
        olo_kit::lint::until_drawn(&window, "failed reconnect history", |host, cx| host.pane.read(cx).replay.as_ref().is_some_and(|r| r.read(cx).unavailable().is_some()));
        let after_failure = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|host: &mut ActivityHost, _| host.used.len()).unwrap());

        let fresh = source(false);
        window.update(move |host, cx| host.pane.update(cx, |pane, cx| pane.set_source(Some(fresh), cx)));
        let fresh_history = history.recv_timeout(wait).unwrap();
        fresh_history(HistoryEvent::loaded(vec![click(149, "replacement")], true, Arc::default()));
        olo_kit::lint::until_drawn(&window, "fresh history activity", |host, _| host.used.last() == Some(&Some(149)));
        fresh_history(HistoryEvent::loaded(Vec::new(), true, Arc::default()));
        olo_kit::lint::until_drawn(&window, "empty history withdrawal", |host, _| host.used.last() == Some(&None));
        let delivered = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|host: &mut ActivityHost, _| host.used.clone()).unwrap());
        window.close();
        assert_eq!((after_search, after_selection, after_index, after_failure, delivered), (0, 0, 0, 0, vec![Some(149), None]));
    }

    #[test]
    fn the_pane_coalesces_outstanding_workspace_queries() {
        let _lint = olo_kit::lint::Lint::new();
        let (queries, asked) = mpsc::channel();
        let mut source = MockSource::local_running("workspace-test");
        Arc::get_mut(&mut source).unwrap().workspace_queries = Some(queries);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Workspace test", 640.0, 480.0), |cx| ScreenPane::new(Tab::Live, cx));
        change_pane(&window, move |pane, cx| pane.set_source(Some(source), cx));
        let reply = asked.recv_timeout(Duration::from_secs(5)).unwrap();
        change_pane(&window, |pane, cx| {
            pane.learn_spaces(cx);
            pane.learn_spaces(cx);
        });
        let extra = asked.recv_timeout(Duration::from_millis(500));
        reply.send(Err("desktop did not answer".into())).unwrap();
        assert!(matches!(extra, Err(mpsc::RecvTimeoutError::Timeout)), "a refresh started while another was outstanding");
        olo_kit::lint::until_drawn(&window, "the failed workspace refresh", |pane, _| pane.workspace_request.is_none());
        change_pane(&window, |pane, cx| pane.learn_spaces(cx));
        asked.recv_timeout(Duration::from_secs(5)).unwrap().send(Ok(vec![("DP-1".into(), 0, "Workspace 1".into())])).unwrap();
        olo_kit::lint::until_drawn(&window, "the refreshed workspace menu", |pane, _| pane.state.spaces.iter().any(|(_, _, label)| label == "Workspace 1"));
        window.close();
    }

    #[test]
    fn a_late_start_cannot_open_a_replacement_screens_live_tab() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Start test", 640.0, 480.0), |cx| ScreenPane::new(Tab::History, cx));
        change_pane(&window, |pane, cx| {
            let first = MockSource::remote_running("h1", "old", "qa", false, None);
            first.stop().unwrap();
            pane.set_source(Some(first.clone()), cx);
            pane.set_busy(true, cx);
            let delayed = PaneMsg::Started { id: first.id().clone(), binding: pane.source_binding_gen, result: Box::new(first.start()) };
            let replacement = MockSource::remote_running("h1", "new", "qa", false, None);
            replacement.stop().unwrap();
            pane.set_source_fresh(Some(replacement), cx);
            pane.set_busy(true, cx);
            pane.told(delayed, cx);
        });
        let displayed = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.menu_state(cx)).unwrap());
        assert_eq!((displayed.running, displayed.busy, displayed.shown_tab), (false, true, Tab::History));
        change_pane(&window, |pane, cx| {
            pane.set_busy(false, cx);
            pane.run_command("start-screen", cx);
        });
        olo_kit::lint::until_drawn(&window, "the replacement screen to start", |pane, cx| pane.shown_tab() == Tab::Live && !pane.menu_state(cx).busy);
        window.close();
    }

    #[test]
    fn a_move_menu_cannot_move_windows_from_a_replacement_screen() {
        let _lint = olo_kit::lint::Lint::new();
        let (queries, asked) = mpsc::channel();
        let first = MockSource::local_running("move-menu-test");
        let mut replacement = MockSource::local_running("move-menu-test");
        Arc::get_mut(&mut replacement).unwrap().give_queries = Some(queries);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Move menu test", 640.0, 480.0), |cx| ScreenPane::new(Tab::Live, cx));
        change_pane(&window, move |pane, cx| pane.set_source(Some(first), cx));
        change_pane(&window, |pane, cx| pane.menu_at(pane.give_menu(), point(px(20.0), px(20.0)), cx));
        change_pane(&window, move |pane, cx| pane.set_source(Some(replacement), cx));
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::menu::choose_shown(cx, "give-here")));
        let giving = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, _| pane.state.giving).unwrap());
        if giving {
            asked.recv_timeout(Duration::from_secs(5)).unwrap().send(Ok(moving::Outcome::default())).unwrap();
        }
        assert!(!giving, "a stale menu started a move on the replacement screen");
        change_pane(&window, |pane, cx| pane.menu_at(pane.give_menu(), point(px(20.0), px(20.0)), cx));
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::menu::choose_shown(cx, "give-here")));
        asked.recv_timeout(Duration::from_secs(5)).unwrap().send(Ok(moving::Outcome::default())).unwrap();
        window.close();
    }

    #[test]
    fn live_reports_a_pending_or_failed_local_history_until_it_can_be_read() {
        let _lint = olo_kit::lint::Lint::new();
        let (pictures, live) = mpsc::channel();
        let (events, history) = mpsc::channel();
        let mut source = MockSource::local_running("work");
        let mock = Arc::get_mut(&mut source).unwrap();
        mock.live_callbacks = Some(pictures);
        mock.history_callbacks = Some(events);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Live", 1050.0, 680.0), move |cx| {
            let mut pane = ScreenPane::new(Tab::Live, cx);
            pane.set_source(Some(source), cx);
            pane
        });
        let live = live.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        let history = history.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        let shown = || {
            let nodes = olo_kit::lint::nodes(&window);
            nodes.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join("\n")
        };
        live(LiveEvent::Status(LiveStatus::Streaming));
        live(LiveEvent::Rgba(Arc::new(Shot { size: [3, 1], rgba: vec![4; 12] })));
        olo_kit::lint::until_drawn(&window, "the first picture", |pane, _| pane.state.live_pixel_size == Some((3, 1)));
        let waiting = shown();

        history(HistoryEvent::loaded(vec![history::Action { at: 100, kind: "click".into(), ..Default::default() }], true, Arc::default()));
        olo_kit::lint::until_drawn(&window, "the first action", |pane, cx| pane.latest_used(cx).is_some_and(|(_, time)| time == 100));
        let current = shown();

        history(HistoryEvent::Failed("unreadable /private/fixture".into()));
        olo_kit::lint::until_drawn(&window, "the failed read", |pane, cx| pane.replay.as_ref().is_some_and(|r| r.read(cx).unavailable().is_some()));
        let failed = shown();

        history(HistoryEvent::loaded(Vec::new(), true, Arc::default()));
        olo_kit::lint::until_drawn(&window, "the replacement history", |pane, cx| {
            pane.replay.as_ref().is_some_and(|r| {
                let r = r.read(cx);
                r.loaded() && r.actions().is_empty() && r.unavailable().is_none()
            })
        });
        let empty = shown();
        window.close();

        assert!(waiting.contains(tr!("Reading the history…")) && !waiting.contains(tr!("No actions yet")), "{waiting}");
        assert!(current.contains(tr!("Latest:")) && current.contains("click"), "{current}");
        assert!(failed.contains(tr!("Unavailable")) && !failed.contains(tr!("Latest:")) && !failed.contains("/private/") && !failed.contains(tr!("No actions yet")), "{failed}");
        assert!(empty.contains(tr!("No actions yet")) && !empty.contains(tr!("Unavailable")), "{empty}");
    }

    #[test]
    fn result_filter_counts_follow_a_history_replaced_with_the_same_number_of_actions() {
        let _lint = olo_kit::lint::Lint::new();
        let (callbacks, history) = mpsc::channel();
        let mut source = MockSource::local_running("work");
        Arc::get_mut(&mut source).unwrap().history_callbacks = Some(callbacks);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("History", 1050.0, 680.0), move |cx| {
            let mut pane = ScreenPane::new(Tab::History, cx);
            pane.set_source(Some(source), cx);
            pane.set_tab(Tab::History, cx);
            pane
        });
        let history = history.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        for (at, error, failed, ok) in [(100, None, "0", "1"), (200, Some("window closed".to_owned()), "1", "0")] {
            history(HistoryEvent::loaded(vec![history::Action { at, kind: "click".into(), error, ..Default::default() }], true, Arc::default()));
            olo_kit::lint::until_drawn(&window, "replaced action", move |pane, cx| pane.latest_used(cx).is_some_and(|(_, time)| time == at));
            let result = olo_kit::lint::nodes(&window).into_iter().find(|node| node.role == "ComboBox" && node.name.as_deref() == Some(tr!("Result"))).unwrap();
            let at = point(px(result.x + result.width / 2.0), px(result.y + result.height / 2.0));
            for down in [true, false] {
                olo_kit::lint::drawn(&window, move |cx| cx.headless_clicks(at, olo_kit::MouseButton::Left, down, olo_kit::Modifiers::default(), 1)).recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
            }
            let menu = olo_kit::lint::drawn(&window, olo_kit::menu::shown).expect("Result menu");
            for (cmd, count) in [("v:failed", failed), ("v:ok", ok)] {
                let item = menu.find_action(cmd).unwrap_or_else(|| panic!("Missing {cmd} in the Result menu"));
                assert!(item.keys.is_none(), "A shortcut hides the count for {cmd}");
                assert_eq!(item.detail.as_ref().map(|detail| detail.prefix.as_str()), Some(count), "{cmd}");
            }
            olo_kit::lint::drawn(&window, olo_kit::menu::put_away);
        }
        window.close();
    }

    #[test]
    fn a_screen_rename_draft_stays_visible_in_a_horizontal_tile() {
        if crate::private_test_process(concat!(module_path!(), "::a_screen_rename_draft_stays_visible_in_a_horizontal_tile"), "pane-title-") {
            return;
        }
        use olo_kit::lint;
        let _lint = lint::Lint::new();
        let source = MockSource::local_running("work");
        let log = source.log.clone();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Screens", 800., 460.), move |cx| {
            let mut pane = ScreenPane::new(Tab::Live, cx);
            pane.set_source(Some(source), cx);
            pane
        });
        let rename = || {
            change_pane(&window, |pane, cx| {
                pane.run_command("rename", cx);
            })
        };
        let visible = |title: &'static str| {
            lint::drawn(&window, move |cx| {
                agent::tree(cx).nodes.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some(title) && n.focused && !n.offscreen && n.width > 0. && n.height > 0.)
            })
        };
        let resize = |height| {
            lint::drawn(&window, move |cx| cx.resize_window(size(px(800.), px(height))));
            lint::settle(&window);
        };
        rename();
        lint::drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Review 版".into())));
        assert!(visible("Review 版"), "the full header did not show the draft");
        resize(198.);
        assert!(visible("Review 版"), "the compact header hid the draft");
        rename();
        assert!(visible("Review 版"), "choosing Rename again replaced the draft");
        resize(460.);
        assert!(visible("Review 版"));
        lint::drawn(&window, |cx| cx.headless_key("escape")).recv_timeout(lint::HANG_GUARD).unwrap();
        resize(198.);
        let title = lint::nodes(&window).into_iter().find(|n| n.role == "Heading" && n.name.as_deref() == Some("work")).expect("Escape should restore the original title");
        let at = point(px(title.x + title.width / 2.), px(title.y + title.height / 2.));
        lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::HANG_GUARD).unwrap();
        assert!(visible("work"), "clicking the compact title did not open Rename");
        assert!(log.lock().unwrap().renames.is_empty());
        window.close();
    }

    #[test]
    fn history_playback_stays_inside_narrow_and_short_tiles() {
        if crate::private_test_process(concat!(module_path!(), "::history_playback_stays_inside_narrow_and_short_tiles"), "pane-tiles-") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let mut clipped = Vec::new();
        // The viewer leaves 804 points beside its list. The last two
        // panes are Armada's horizontal tiles.
        for (width, height) in [(320., 725.), (320., 224.), (350., 725.), (350., 198.), (548., 224.), (804., 614.), (884., 198.), (716., 178.), (716., 112.)] {
            let (callbacks, history) = mpsc::channel();
            let mut source = MockSource::local_running("work");
            Arc::get_mut(&mut source).unwrap().history_callbacks = Some(callbacks);
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("History", width, height), move |cx| {
                let mut pane = ScreenPane::new(Tab::History, cx);
                pane.set_source(Some(source), cx);
                pane.set_tab(Tab::History, cx);
                pane
            });
            let history = history.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
            let mut actions = Vec::new();
            if width == 804. {
                actions.extend([10, 20, 30].map(|at| history::Action { at, kind: "click".into(), ..Default::default() }));
            }
            actions.push(history::Action { at: 100, kind: "run".into(), args: vec!["olo-tracker".into()], ..Default::default() });
            history(HistoryEvent::loaded(actions, true, Arc::default()));
            olo_kit::lint::until_drawn(&window, "loaded history", |pane, cx| pane.latest_used(cx).is_some_and(|(_, time)| time == 100));
            let nodes = olo_kit::lint::nodes(&window);
            let action = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("olo-tracker")));
            if action.is_none_or(|n| n.offscreen || n.height < m::LIST_ROW || n.y + n.height > height - m::TIGHT) {
                clipped.push((width, height, "olo-tracker", action.map(|n| (n.x, n.y, n.width, n.height))));
            }
            if width == 804. {
                let label = olo_kit::words::count(4, "1 action", "{n} actions");
                let count = nodes.iter().find(|n| n.role == "Label" && n.name.as_ref() == Some(&label)).unwrap();
                assert!(count.x + count.width <= width - 2.0 * m::WINDOW_INSET + 0.5, "{count:?}");
            }
            for name in [tr!("Previous Action"), tr!("Play"), tr!("Next Action"), tr!("Follow Live")] {
                let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name));
                if button.is_none_or(|n| n.offscreen || n.x + n.width > width - m::WINDOW_INSET || n.y + n.height > height - m::WINDOW_INSET) {
                    clipped.push((width, height, name, button.map(|n| (n.x, n.y, n.width, n.height))));
                }
            }
            window.close();
        }
        assert!(clipped.is_empty(), "{clipped:?}");
    }

    #[test]
    fn a_short_passwords_tab_keeps_open_passwords_inside_the_tab() {
        let test = concat!(module_path!(), "::a_short_passwords_tab_keeps_open_passwords_inside_the_tab");
        if crate::private_test_process_with(test, "pane-passwords-", |cmd| {
            cmd.env("OLO_KEYCHAIN_SOCKET", "absent.sock");
        }) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Screens", 350., 198.), |cx| {
            let mut pane = ScreenPane::new(Tab::Passwords, cx);
            pane.set_source(Some(MockSource::local_running("work")), cx);
            pane.set_tab(Tab::Passwords, cx);
            pane
        });
        let open = tr!("Open Passwords");
        olo_kit::lint::until_drawn(&window, "the unavailable Passwords service", move |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some(open)));
        let button = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(open)).unwrap();
        window.close();
        assert!(!button.offscreen && button.height >= m::CONTROL_HEIGHT && button.y + button.height <= 198. - m::WINDOW_INSET, "{button:?}");
    }

    #[test]
    fn german_history_shows_the_time_filter_and_the_selected_speed_beside_the_screen_list() {
        let test = concat!(module_path!(), "::german_history_shows_the_time_filter_and_the_selected_speed_beside_the_screen_list");
        if crate::private_test_process_with(test, "pane-replay-", |cmd| {
            cmd.env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        }) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let mut missing = Vec::new();
        // 548 points remain beside both lists in Armada’s 1060-point window.
        for (width, stopped) in [(1050., false), (548., false), (548., true)] {
            let (callbacks, history) = mpsc::channel();
            let mut source = MockSource::local_running("work");
            if stopped {
                source.info.lock().unwrap().state = ScreenState::Stopped;
            }
            Arc::get_mut(&mut source).unwrap().history_callbacks = Some(callbacks);
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("History", width, 540.), move |cx| {
                let mut pane = ScreenPane::new(Tab::History, cx);
                pane.set_source(Some(source), cx);
                pane.set_tab(Tab::History, cx);
                pane
            });
            let history = history.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
            history(HistoryEvent::loaded(vec![history::Action { at: 100, kind: "click".into(), ..Default::default() }], true, Arc::default()));
            olo_kit::lint::until_drawn(&window, "loaded history", |pane, cx| pane.latest_used(cx).is_some_and(|(_, time)| time == 100));
            window.update(|pane, cx| pane.set_playback_speed(2, cx));
            let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
            let menus: Vec<_> = nodes.iter().filter(|n| n.role == "ComboBox" && !n.offscreen).map(|n| (n.name.clone(), n.value.clone())).collect();
            if !menus.iter().any(|(_, v)| v.as_deref() == Some("4×")) || width == 1050. && !menus.iter().any(|(k, _)| k.as_deref() == Some("Wann")) {
                missing.push((width, stopped, menus));
            }
            window.close();
        }
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn the_control_notice_fits_beside_the_german_release_button_or_stays_out() {
        let test = concat!(module_path!(), "::the_control_notice_fits_beside_the_german_release_button_or_stays_out");
        if crate::private_test_process_with(test, "pane-control-", |cmd| {
            cmd.env("OLO_LANGUAGE", "de");
        }) {
            return;
        }
        let mut lint = olo_kit::lint::Lint::new();
        assert_eq!(olo_kit::words::current().code, "de");
        let notice = tr!("You have control of this screen’s pointer and keys.");
        let release = tr!("Stop Controlling");
        for width in [800.0, 320.0] {
            let options = olo_kit::WindowOptions::new("Control", width, 540.0);
            let tree = lint.tree_after(
                &options,
                |cx| ScreenPane::new(Tab::Live, cx),
                move |pane, cx| {
                    pane.set_size(width, 540.0, cx);
                    pane.set_source(Some(MockSource::local_running("work")), cx);
                    pane.live.update(cx, |live, cx| live.set_shot(Arc::new(Shot { size: [1, 1], rgba: vec![255; 4] }), cx));
                    pane.take_control(cx);
                },
            );
            assert!(tree.iter().any(|node| node.name.as_deref() == Some(release)), "missing release button at {width}");
            assert_eq!(tree.iter().any(|node| node.name.as_deref() == Some(notice)), width > 320.0, "control notice at {width}");
        }
    }

    #[test]
    fn a_give_reply_from_another_screen_does_not_show_an_alert() {
        let _lint = olo_kit::lint::Lint::new();
        let (queries, asked) = mpsc::channel();
        let mut first = MockSource::local_running("first");
        Arc::get_mut(&mut first).unwrap().give_queries = Some(queries.clone());
        let mut second = MockSource::local_running("second");
        Arc::get_mut(&mut second).unwrap().give_queries = Some(queries);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Give test", 640.0, 480.0), |cx| ScreenPane::new(Tab::Live, cx));
        change_pane(&window, move |pane, cx| {
            pane.set_source(Some(first), cx);
            pane.give(None, cx);
        });
        let reply = asked.recv_timeout(Duration::from_secs(5)).unwrap();
        change_pane(&window, move |pane, cx| pane.set_source(Some(second), cx));
        reply.send(Err("first screen refused the move".into())).unwrap();
        olo_kit::lint::until_drawn(&window, "the first move reply", |pane, _| !pane.state.giving);
        let alert_title = tr!("Agent Screens");
        let alerts = || {
            olo_kit::ask_windows(Duration::from_secs(5), move |cx| {
                let tree = olo_kit::agent::tree(cx);
                if tree.title != alert_title {
                    return None;
                }
                cx.close_window();
                Some(tree.nodes)
            })
        };
        let stale = alerts();
        change_pane(&window, |pane, cx| pane.give(None, cx));
        asked.recv_timeout(Duration::from_secs(5)).unwrap().send(Err("screen second: compositor request timed out".into())).unwrap();
        olo_kit::lint::until_drawn(&window, "the second move reply", |pane, _| !pane.state.giving);
        let current = alerts();
        change_pane(&window, |pane, cx| pane.give(None, cx));
        asked.recv_timeout(Duration::from_secs(5)).unwrap().send(Ok(workspace_alert_report(&[], true))).unwrap();
        olo_kit::lint::until_drawn(&window, "the partial move reply", |pane, _| !pane.state.giving);
        let partial = alerts();
        window.close();
        assert!(stale.is_empty(), "a move on the previous screen opened an alert");
        let timed_out = tr!("{} isn’t answering.", tr!("Window Server"));
        assert!(current.iter().flatten().any(|node| node.name.as_ref() == Some(&timed_out)));
        assert!(partial.iter().flatten().any(|node| node.name.as_deref() == Some(tr!("Some windows stayed on the agent screen."))));
        assert_eq!(partial.iter().flatten().filter(|node| node.name.as_deref() == Some("Tracker refused the move")).count(), 1);
    }

    #[test]
    fn deadlines_fix1_the_pane_discards_capture_events_queued_before_resume() {
        struct FixtureCaptureHandle(CaptureGeneration);

        impl LiveHandle for FixtureCaptureHandle {
            fn set_paused(&mut self, paused: bool) {
                if paused {
                    self.0.cancel();
                }
            }
        }

        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Capture test", 800.0, 600.0), |cx| ScreenPane::new(Tab::Live, cx));
        let (send, result) = mpsc::channel();
        change_pane(&window, move |pane, cx| {
            let source: Arc<dyn ScreenSource> = MockSource::local_running("capturing");
            pane.set_source(Some(source.clone()), cx);
            pane.ensure_live_watch_open();
            let generation = CaptureGeneration::default();
            let (_, watch, _, handle) = pane.watching.as_mut().unwrap();
            let watch = *watch;
            *handle = Box::new(FixtureCaptureHandle(generation.clone()));
            let earlier = Arc::new(Shot { size: [1, 1], rgba: vec![1, 2, 3, 255] });
            *pane.pending_live.lock().unwrap() = Some(QueuedPicture { watch, conn_gen: 1, capture: Some(generation.clone()), shot: earlier });
            let delayed_failure = PaneMsg::LiveFailed { watch, conn_gen: 2, capture: Some(generation.clone()), message: "earlier capture failed".into() };
            let released = Arc::new(AtomicBool::new(false));
            let released_by_pane = released.clone();
            let delayed_dmabuf = PaneMsg::LiveDmabuf {
                watch,
                conn_gen: 3,
                capture: generation,
                buffer: ExternalBuffer {
                    id: 9,
                    width: 2,
                    height: 2,
                    fourcc: 0,
                    modifier: 0,
                    planes: Vec::new(),
                    released: Arc::new(move |_| released_by_pane.store(true, Ordering::Release)),
                    refused: None,
                },
            };
            pane.set_tab(Tab::History, cx);
            pane.set_tab(Tab::Live, cx);
            pane.state.failure = Some("current capture is still recovering".into());
            pane.told(PaneMsg::LiveFrameReady, cx);
            let rgba_ignored = pane.state.failure.is_some() && pane.state.live_pixel_size.is_none();
            pane.state.failure = None;
            pane.state.grant_control(source);
            pane.told(delayed_failure, cx);
            let failure_ignored = pane.controlling() && pane.state.failure.is_none();
            pane.told(delayed_dmabuf, cx);
            let dmabuf_ignored = pane.state.live_pixel_size.is_none() && released.load(Ordering::Acquire);
            let current = CaptureGeneration::default();
            let shot = Arc::new(Shot { size: [3, 1], rgba: vec![4; 12] });
            *pane.pending_live.lock().unwrap() = Some(QueuedPicture { watch, conn_gen: 4, capture: Some(current.clone()), shot });
            pane.told(PaneMsg::LiveFrameReady, cx);
            let rgba_accepted = pane.state.live_pixel_size == Some((3, 1));
            pane.told(PaneMsg::LiveFailed { watch, conn_gen: 5, capture: Some(current), message: "current capture failed".into() }, cx);
            let failure_accepted = !pane.controlling() && pane.state.failure.as_deref() == Some("current capture failed");
            pane.set_tab(Tab::History, cx);
            pane.told(PaneMsg::LiveFailed { watch, conn_gen: 6, capture: None, message: "watch retired".into() }, cx);
            let terminal_accepted = pane.state.failure.as_deref() == Some("watch retired");
            send.send([rgba_ignored, failure_ignored, dmabuf_ignored, rgba_accepted, failure_accepted, terminal_accepted]).unwrap();
            pane.stop_all(cx);
        });
        window.close();
        assert_eq!(result.recv().unwrap(), [true; 6], "the pane mishandled a stale, current or terminal capture event");
    }

    #[test]
    fn a_click_follows_a_live_scale_change_without_a_new_picture() {
        use olo_kit::lint::{HANG_GUARD, drawn, until_drawn};
        let _lint = olo_kit::lint::Lint::new();
        for local in [true, false] {
            let mut source = if local { MockSource::local_running("desk") } else { MockSource::remote_running("machine", "host", "desk", true, None) };
            let (callbacks, watched) = mpsc::channel();
            Arc::get_mut(&mut source).unwrap().live_callbacks = Some(callbacks);
            let log = source.log.clone();
            let descriptor = source.info();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Live", 800., 600.), |cx| ScreenPane::new(Tab::Live, cx));
            change_pane(&window, move |pane, cx| pane.set_source(Some(source), cx));
            let post = Arc::new(watched.recv_timeout(HANG_GUARD).unwrap());
            let generation = CaptureGeneration::default();
            let frame = Arc::new(Shot { size: [120, 60], rgba: vec![255; 120 * 60 * 4] });
            post(if local { LiveEvent::Capture { generation: generation.clone(), event: CaptureEvent::Rgba(frame) } } else { LiveEvent::Rgba(frame) });
            until_drawn(&window, "the live picture", |pane, cx| pane.live_has_shot(cx) && pane.live_at.get().is_some());
            change_pane(&window, |pane, cx| pane.take_control(cx));
            let recovered = if local { (40., 20.) } else { (60., 30.) };
            for (scale, expected) in [(Some(1.0), (60., 30.)), (Some(1.5), (40., 20.)), (None, recovered)] {
                if let Some(scale) = scale {
                    post(if local { LiveEvent::Capture { generation: generation.clone(), event: CaptureEvent::Scale(scale) } } else { LiveEvent::Scale(scale) });
                    if local {
                        let expired = CaptureGeneration::default();
                        expired.cancel();
                        post(LiveEvent::Capture { generation: expired, event: CaptureEvent::Scale(2.0) });
                    }
                } else if !local {
                    // Hold the UI for one turn. The old picture is dropped.
                    // Its scale message and Reconnecting arrive after the
                    // first keyframe from a host without scale updates.
                    let send = post.clone();
                    change_pane(&window, move |pane, cx| {
                        pane.stop_controlling(cx);
                        send(LiveEvent::Rgba(Arc::new(Shot { size: [80, 40], rgba: vec![0; 80 * 40 * 4] })));
                        send(LiveEvent::Scale(2.0));
                        send(LiveEvent::Status(LiveStatus::Reconnecting));
                        send(LiveEvent::Status(LiveStatus::Streaming));
                        send(LiveEvent::Rgba(Arc::new(Shot { size: [120, 60], rgba: vec![255; 120 * 60 * 4] })));
                    });
                    change_pane(&window, |pane, cx| pane.take_control(cx));
                } else {
                    // A single failed screenshot leaves the subscription
                    // running. No fresh scale arrives with the next shot.
                    post(LiveEvent::Capture { generation: generation.clone(), event: CaptureEvent::Failed("fixture capture lost".into()) });
                    until_drawn(&window, "the interrupted capture", |pane, _| pane.state.failure.is_some());
                    let shot = Arc::new(Shot { size: [120, 60], rgba: vec![255; 120 * 60 * 4] });
                    post(LiveEvent::Capture { generation: generation.clone(), event: CaptureEvent::Rgba(shot) });
                    until_drawn(&window, "the next local picture", |pane, cx| pane.live_has_shot(cx) && pane.live_at.get().is_some());
                    change_pane(&window, |pane, cx| pane.take_control(cx));
                }
                let inventory = descriptor.clone();
                change_pane(&window, move |pane, cx| pane.update_info(inventory, cx));
                let at = drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, _| pane.live_at.get().unwrap().center()).unwrap());
                drawn(&window, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(HANG_GUARD).unwrap();
                for down in [true, false] {
                    drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(HANG_GUARD).unwrap();
                }
                let pressed = log.lock().unwrap().inputs.drain(..).find_map(|batch| match batch.as_slice() {
                    [SyntheticEvent::Move { x, y }, SyntheticEvent::Button { pressed: true, .. }] => Some((*x, *y)),
                    _ => None,
                });
                assert_eq!(pressed, Some(expected), "local {local}, scale {scale:?}");
            }
            window.close();
        }
    }

    #[test]
    fn a_compact_live_header_keeps_the_failure_in_the_well_and_the_tip_on_its_dot() {
        use olo_kit::lint::{HANG_GUARD, drawn, until_drawn};
        let _lint = olo_kit::lint::Lint::new();
        const LOST: &str = "Connection to host screen lost.";
        const NOTICE: &str = "Waiting for the host to allow control of this screen.";
        const SHORT: &str = "View only";
        // A separate header with ample room and an inline header with
        // a different warning that would end halfway through a word.
        for (width, reason) in [(600.0, None), (780.0, Some(NOTICE)), (600.0, Some(SHORT))] {
            let (callbacks, watched) = mpsc::channel();
            let mut source = MockSource::remote_running("machine", "host", "Review notes", reason.is_none(), reason);
            Arc::get_mut(&mut source).unwrap().live_callbacks = Some(callbacks);
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Live", width, 190.0), |cx| ScreenPane::new(Tab::Live, cx));
            change_pane(&window, move |pane, cx| pane.set_source(Some(source), cx));
            let live = watched.recv_timeout(HANG_GUARD).unwrap();
            live(LiveEvent::Status(LiveStatus::Disconnected(LOST.into())));
            until_drawn(&window, "lost screen", |pane, _| matches!(&pane.state.live_status, LiveStatus::Disconnected(msg) if msg == LOST));
            let (lines, nodes, tips, lost_width, short_width) = drawn(&window, |cx| {
                let lines = olo_kit::review::drawn_text(cx);
                let lost = style::text_width(LOST, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
                let short = style::text_width(SHORT, style::SMALL_SIZE, style::ui_font(FontWeight::BOLD));
                (lines, cx.agent_nodes(), cx.cut_texts(), f32::from(lost), f32::from(short))
            });
            window.close();
            // Review keeps a sample of each line. Match the painted words
            // to the full agent label and measure them in the window's font.
            let painted = |name: &str| {
                lines
                    .iter()
                    .filter_map(|line| {
                        let mid = line.rect.center();
                        let at = point(px(mid.x), px(mid.y));
                        let named = nodes.iter().any(|n| n.role == "Label" && n.name.as_ref().map(SharedString::as_str) == Some(name) && n.bounds.contains(&at));
                        let cut = tips.iter().any(|(area, full)| area.contains(&at) && full.as_str() == name);
                        named.then_some((line.rect.width(), cut))
                    })
                    .collect::<Vec<_>>()
            };
            assert!(matches!(painted(LOST).as_slice(), [(w, false)] if (*w - lost_width).abs() < 1.0), "{width} pt: {lines:?}");
            if reason == Some(SHORT) {
                assert!(matches!(painted(SHORT).as_slice(), [(w, false)] if (*w - short_width).abs() < 1.0), "{width} pt: {lines:?}");
            } else {
                assert!(painted(NOTICE).is_empty(), "{width} pt: {lines:?}");
                let label = reason.unwrap_or(LOST);
                let dot = nodes
                    .iter()
                    .any(|n| n.role == "Label" && n.name.as_ref().map(SharedString::as_str) == Some(label) && tips.iter().any(|(at, full)| at.contains(&n.bounds.center()) && full.as_str() == label));
                assert!(dot, "the dot must still tell the whole status to agents and on hover");
            }
        }
    }

    #[test]
    fn a_retired_watch_cannot_replace_the_next_screens_only_picture() {
        use olo_kit::lint::{HANG_GUARD, drawn};
        let _lint = olo_kit::lint::Lint::new();
        let (callbacks, watched) = mpsc::channel();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Live", 800., 600.), |cx| ScreenPane::new(Tab::Live, cx));
        let select = |name: &str| {
            let mut source = MockSource::remote_running("machine", "host", name, true, None);
            Arc::get_mut(&mut source).unwrap().live_callbacks = Some(callbacks.clone());
            change_pane(&window, move |pane, cx| pane.set_source(Some(source), cx));
            watched.recv_timeout(HANG_GUARD).unwrap()
        };
        let old = select("previous");
        let next = select("current");
        // The old worker took its last frame out of the delivery queue
        // before Stop. Its callback finishes after the new keyframe.
        change_pane(&window, move |_, _| {
            next(LiveEvent::Scale(1.5));
            next(LiveEvent::Rgba(Arc::new(Shot { size: [120, 60], rgba: vec![255; 120 * 60 * 4] })));
            old(LiveEvent::Scale(2.0));
            old(LiveEvent::Rgba(Arc::new(Shot { size: [80, 40], rgba: vec![0; 80 * 40 * 4] })));
        });
        let view = drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| (pane.live_has_shot(cx), pane.state.live_logical_size())).unwrap());
        window.close();
        assert_eq!(view, (true, (80., 40.)));
    }

    /// The desktop can move to another GPU while a screen is watched. The
    /// frames made for the first one can't be shown, and a watch that
    /// went on with them would leave the picture empty.
    #[test]
    fn a_screen_whose_frames_the_desktop_no_longer_takes_is_watched_again() {
        let _lint = olo_kit::lint::Lint::new();
        let (callbacks, watched) = mpsc::channel();
        let mut source = MockSource::local_running("moved");
        Arc::get_mut(&mut source).unwrap().live_callbacks = Some(callbacks);
        let log = source.log.clone();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Moved test", 800.0, 600.0), |cx| ScreenPane::new(Tab::Live, cx));
        change_pane(&window, move |pane, cx| {
            // What the desktop took as the window opened. It takes none now.
            pane.modifiers = vec![7];
            pane.set_source(Some(source), cx);
        });
        let first = watched.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        let (release, released) = mpsc::channel();
        for id in [1, 2] {
            let release = release.clone();
            first(LiveEvent::Capture {
                generation: CaptureGeneration::default(),
                event: CaptureEvent::Dmabuf(ExternalBuffer {
                    id,
                    width: 2,
                    height: 2,
                    fourcc: XRGB8888,
                    modifier: 7,
                    planes: Vec::new(),
                    released: Arc::new(move |id| release.send(id).unwrap()),
                    refused: None,
                }),
            });
        }
        let second = watched.recv_timeout(olo_kit::lint::HANG_GUARD).expect("the screen is watched again");
        assert_eq!([(); 2].map(|()| released.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap()), [1, 2], "its frames went back");
        second(LiveEvent::Rgba(Arc::new(Shot { size: [3, 1], rgba: vec![4; 12] })));
        olo_kit::lint::until_drawn(&window, "the screen's picture", |pane, _| pane.state.live_pixel_size == Some((3, 1)));
        assert_eq!(log.lock().unwrap().watches, [vec![7], vec![]], "once, with what the desktop takes now");
        window.close();
    }

    /// Leaving the Live tab and coming back starts a new capture on the
    /// same watch, and so does a connection that is made again. A refusal
    /// of a frame from before that is late, and must not take down the
    /// picture that shows now.
    #[test]
    fn a_late_refusal_of_an_earlier_captures_frame_leaves_the_picture_alone() {
        let _lint = olo_kit::lint::Lint::new();
        for reconnected in [false, true] {
            let (callbacks, watched) = mpsc::channel();
            let mut source = MockSource::local_running("resumed");
            Arc::get_mut(&mut source).unwrap().live_callbacks = Some(callbacks);
            let log = source.log.clone();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Late test", 800.0, 600.0), |cx| ScreenPane::new(Tab::Live, cx));
            change_pane(&window, move |pane, cx| {
                pane.modifiers = vec![7];
                pane.set_source(Some(source), cx);
            });
            let live = Arc::new(watched.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap());
            let (release, released) = mpsc::channel();
            let (earlier, events, pane) = (CaptureGeneration::default(), live.clone(), window.clone());
            // The window takes what is sent to it in order, and shows the
            // frame only after this turn. The display thread's refusal so
            // comes behind what makes it late.
            change_pane(&window, move |_, _| {
                events(LiveEvent::Capture {
                    generation: earlier.clone(),
                    event: CaptureEvent::Dmabuf(ExternalBuffer {
                        id: 1,
                        width: 2,
                        height: 2,
                        fourcc: XRGB8888,
                        modifier: 7,
                        planes: Vec::new(),
                        released: Arc::new(move |id| release.send(id).unwrap()),
                        refused: None,
                    }),
                });
                if reconnected {
                    events(LiveEvent::Status(LiveStatus::Reconnecting));
                } else {
                    pane.with(move |_| earlier.cancel());
                }
            });
            // The refusal is on its way before the frame comes back.
            assert_eq!(released.recv_timeout(olo_kit::lint::HANG_GUARD), Ok(1));
            live(LiveEvent::Capture { generation: CaptureGeneration::default(), event: CaptureEvent::Rgba(Arc::new(Shot { size: [3, 1], rgba: vec![4; 12] })) });
            let watches = log.clone();
            olo_kit::lint::until_drawn(&window, "the new capture's picture", move |pane, _| pane.state.live_pixel_size == Some((3, 1)) || watches.lock().unwrap().watches.len() > 1);
            assert_eq!(log.lock().unwrap().watches, [vec![7]], "the watch goes on, reconnected: {reconnected}");
            window.close();
        }
    }

    #[test]
    fn local_watch_failure_reports_a_pending_take_from_history_once() {
        if olo_kit::lint::own_program("pane::tests::local_watch_failure_reports_a_pending_take_from_history_once").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Take test", 800.0, 600.0), |cx| ScreenPane::new(Tab::History, cx));
        let alert_title = tr!("Agent Screens");
        for cancelled in [false, true] {
            change_pane(&window, move |pane, cx| {
                let source: Arc<dyn ScreenSource> = MockSource::local_running("taking");
                pane.set_source(Some(source.clone()), cx);
                pane.ensure_live_watch_open();
                let watch = pane.watching.as_ref().unwrap().1;
                let attempt = u64::from(cancelled) + 1;
                pane.state.control_pending = true;
                pane.state.local_control_attempt = Some(attempt);
                pane.state.controlled_source = Some(source.clone());
                if cancelled {
                    pane.stop_controlling(cx);
                }
                pane.told(PaneMsg::LiveFailed { watch, conn_gen: 1, capture: None, message: "fixture launch was replaced".into() }, cx);
                pane.told(PaneMsg::LocalControl { attempt, binding: pane.source_binding_gen, revision: 0, source, result: Err("fixture late take refusal".into()) }, cx);
                assert_eq!(pane.shown_tab(), Tab::History);
                assert!(!pane.state.control_pending);
            });
            let messages = olo_kit::ask_windows(Duration::from_secs(5), move |cx| {
                let tree = olo_kit::agent::tree(cx);
                if tree.title == alert_title && tree.nodes.iter().any(|node| node.name.as_deref().is_some_and(|name| name.contains("fixture "))) {
                    cx.close_window();
                    Some(tree.nodes.into_iter().filter_map(|node| node.name).collect::<Vec<_>>())
                } else {
                    None
                }
            });
            if cancelled {
                assert!(messages.is_empty(), "a cancelled take reported a late error");
            } else {
                assert_eq!(messages.len(), 1, "the current watch failure did not report the pending take exactly once");
                assert!(messages[0].iter().any(|name| name.contains("fixture launch was replaced")), "{messages:?}");
            }
        }
        window.close();
    }

    fn keystroke(key: &str, mods: Modifiers) -> Keystroke {
        Keystroke { key: key.into(), key_char: None, modifiers: mods, names: None, composing: false }
    }

    #[test]
    fn keys_and_notches() {
        assert_eq!(evdev("a"), Some(30));
        assert_eq!(evdev("!"), Some(2));
        assert_eq!(evdev("?"), Some(53));
        assert_eq!(evdev("enter"), Some(28));
        assert_eq!(evdev("space"), Some(57));
        assert_eq!(evdev("f12"), Some(88));
        assert_eq!(evdev("insert"), Some(110));
        assert_eq!(evdev("é"), None);
        assert_eq!((notch(0.0), notch(-3.0), notch(0.5)), (0, -1, 1));
    }

    #[test]
    fn mock_source_drives_tabs_control_and_input_release() {
        let src = MockSource::local_running("agent");
        let mut pane = PaneState::new(Tab::Live);
        assert!(pane.set_source(Some(src.clone())));
        assert_eq!(pane.shown_tab(), Tab::Live);
        assert_eq!(pane.tabs(), vec![Tab::Live, Tab::History, Tab::Stats, Tab::Passwords]);
        assert_eq!(pane.should_watch_live(), Some(ScreenId::local("agent")));

        // Input is ignored while not controlling.
        assert!(!pane.handle_key(&keystroke("a", Modifiers::default()), true, false, None));
        assert!(!pane.handle_pointer_button(10.0, 20.0, screens::LEFT, true));
        assert!(src.log.lock().unwrap().inputs.is_empty());

        // Take Control locks screen, joins local clipboard, and forwards input.
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());
        assert_eq!(src.log.lock().unwrap().controlled_calls, vec![true]);
        assert_eq!(src.log.lock().unwrap().clipboard_joins, 1);

        // Press Ctrl+A and mouse button down, plus a wheel scroll.
        let ctrl = Modifiers { control: true, ..Default::default() };
        assert!(pane.handle_key(&keystroke("a", ctrl), true, false, None));
        // Held repeat is suppressed (this screen repeats keys itself,
        // `forwards_repeats` false).
        assert!(pane.handle_key(&keystroke("a", ctrl), true, true, None));
        assert!(pane.handle_pointer_button(50.0, 60.0, screens::LEFT, true));
        assert!(pane.handle_scroll(50.0, 60.0, ScrollDelta::Lines(Point { x: 0.0, y: -2.0 })));

        // Virtual-keyboard shifted character without Shift modifier presses & releases Shift around key.
        assert!(pane.handle_key(&keystroke("!", Modifiers::default()), true, false, None));

        // Switching tab away from Live releases control, drops clipboard, and sends up events for held key/button.
        assert!(pane.set_tab(Tab::History));
        assert!(!pane.controlling());
        assert_eq!(pane.should_watch_live(), None);
        let log = src.log.lock().unwrap();
        assert_eq!(log.controlled_calls, vec![true, false]);
        assert_eq!(log.clipboard_drops, 1);
        let last = log.inputs.last().unwrap();
        assert!(last.contains(&SyntheticEvent::Key { key: 30, pressed: false }));
        assert!(last.contains(&SyntheticEvent::Button { button: screens::LEFT, pressed: false }));
    }

    /// On a German or a Russian keyboard ü and д reach the agent's screen as
    /// themselves, among the keys as they were typed, and again while held.
    /// Its US keyboard has no key for them: ü came out as [.
    #[test]
    fn a_character_no_us_key_types_reaches_the_screen_as_text() {
        let typed = |key: &str, types: &str| Keystroke { key_char: Some(types.into()), ..keystroke(key, Modifiers::default()) };
        let (a, umlaut, russian) = (typed("a", "a"), typed("[", "ü"), typed("l", "д"));
        let source = MockSource::local_running("agent");
        let remote = MockSource::remote_running("h1", "build-box", "web", true, None);
        for source in [&source, &remote] {
            let mut pane = PaneState::new(Tab::Live);
            pane.set_source(Some(source.clone()));
            assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
            for (key, held) in [(&a, false), (&umlaut, false), (&umlaut, true), (&a, false), (&russian, false)] {
                pane.handle_key(key, true, held, None);
                pane.handle_key(key, false, false, None);
            }
            // With Ctrl it is a shortcut, by its key.
            pane.handle_key(&Keystroke { modifiers: Modifiers { control: true, ..Default::default() }, ..umlaut.clone() }, true, false, None);
        }
        let pressed = |source: &MockSource| {
            source.log.lock().unwrap().inputs.iter().flatten().filter_map(|e| if let SyntheticEvent::Key { key, pressed: true } = e { Some(*key) } else { None }).collect::<Vec<_>>()
        };
        assert_eq!(pressed(&source), [30, 30, 29, 26]);
        assert_eq!(source.log.lock().unwrap().texts, [(2, "ü".into()), (2, "ü".into()), (4, "д".into())]);
        // (Another computer's screen takes no text.)
        assert_eq!(pressed(&remote), [30, 26, 30, 38, 29, 26]);
        assert!(remote.log.lock().unwrap().texts.is_empty());
    }

    #[test]
    fn a_canceled_dead_key_reaches_the_screen_before_the_next_key() {
        let test = concat!(module_path!(), "::a_canceled_dead_key_reaches_the_screen_before_the_next_key");
        if crate::private_test_process(test, "pane-compose-") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let source = MockSource::local_running("work");
        let log = source.log.clone();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Control", 800.0, 540.0), |cx| ScreenPane::new(Tab::Live, cx));
        change_pane(&window, move |pane, cx| {
            pane.set_source(Some(source), cx);
            pane.live.update(cx, |live, cx| live.set_shot(Arc::new(Shot { size: [1, 1], rgba: vec![255; 4] }), cx));
            pane.take_control(cx);
        });
        // A German keyboard cannot combine ^ with Q. Wayland commits
        // the accent on its own before delivering the Q key.
        let queued = olo_kit::lint::drawn(&window, |cx| {
            cx.headless_text_input(olo_kit::TextInputEvent::Mark("^".into()));
            cx.headless_text_input(olo_kit::TextInputEvent::Insert("^".into()));
            cx.headless_key("q")
        });
        queued.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        let purpose = olo_kit::lint::drawn(&window, |cx| cx.input_method_told());
        change_pane(&window, |pane, cx| pane.stop_controlling(cx));
        let after = olo_kit::lint::drawn(&window, |cx| {
            cx.headless_text_input(olo_kit::TextInputEvent::Insert("late".into()));
            cx.input_method_told()
        });
        window.close();
        let (keys, texts) = {
            let log = log.lock().unwrap();
            (log.inputs.iter().flatten().cloned().collect::<Vec<_>>(), log.texts.clone())
        };
        assert_eq!(keys, [SyntheticEvent::Key { key: 16, pressed: true }, SyntheticEvent::Key { key: 16, pressed: false }]);
        assert_eq!(texts, [(0, "^".into())]);
        assert_eq!(purpose, (Some(olo_kit::TextPurpose::Password), None));
        assert_eq!(after, (None, None));
    }

    /// ^ and E on a German keyboard make ê, and ^ and Space make ^. The
    /// first key typed ` on the agent's screen, and ^ came out as nothing.
    #[test]
    fn a_character_two_keys_make_reaches_the_screen_once() {
        let shift = |shift| Modifiers { shift, ..Default::default() };
        let began = Keystroke { composing: true, ..keystroke("`", shift(false)) };
        let made = |name: &str, types: &str, held| Keystroke { key_char: Some(types.into()), ..keystroke(name, shift(held)) };
        let source = MockSource::local_running("agent");
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(source.clone()));
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        let mut sent = |last: &Keystroke, key: &str| {
            for (key, held) in [(&began, false), (&began, true), (last, false)] {
                pane.handle_key(key, true, held, None);
            }
            pane.handle_key(&keystroke(key, last.modifiers), false, false, None);
            pane.handle_modifiers(&shift(false));
            let mut log = source.log.lock().unwrap();
            let keys: Vec<_> = std::mem::take(&mut log.inputs).into_iter().flatten().filter_map(|e| if let SyntheticEvent::Key { key, pressed } = e { Some((key, pressed)) } else { None }).collect();
            (keys, std::mem::take(&mut log.texts).into_iter().map(|(_, text)| text).collect::<Vec<_>>())
        };
        let (shift_down, shift_up) = ((42, true), (42, false));
        assert_eq!(sent(&made("ecircumflex", "ê", false), "e"), (vec![], vec!["ê".to_owned()]));
        assert_eq!(sent(&made("asciicircum", "^", false), "space"), (vec![shift_down, (7, true), (7, false), shift_up], vec![]));
        // (^ is still held as Shift for ` is.)
        assert_eq!(sent(&made("grave", "`", true), "space"), (vec![shift_down, shift_up, (41, true), (41, false), shift_down, shift_up], vec![]));
    }

    /// A press on 1 can come up as ! after the person presses Shift.
    /// The kit omits Shift from the punctuation key's modifiers.
    #[test]
    fn take_control_releases_a_key_even_when_shift_changed_its_name() {
        for source in [MockSource::local_running("agent"), MockSource::remote_running("h1", "build-box", "web", true, None)] {
            let mut pane = PaneState::new(Tab::Live);
            pane.set_source(Some(source.clone()));
            assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
            pane.handle_key(&keystroke("1", Modifiers::default()), true, false, None);
            // On a British keyboard 2 comes up as a double quote.
            pane.handle_key(&keystroke("2", Modifiers::default()), true, false, Some(3));
            pane.handle_modifiers(&Modifiers { shift: true, ..Default::default() });
            pane.handle_key(&keystroke("!", Modifiers::default()), false, false, None);
            pane.handle_key(&keystroke("\"", Modifiers::default()), false, false, Some(3));
            let sent: Vec<_> = source.log.lock().unwrap().inputs.iter().flatten().filter_map(|e| if let SyntheticEvent::Key { key, pressed } = e { Some((*key, *pressed)) } else { None }).collect();
            assert_eq!(sent, [(2, true), (3, true), (42, true), (2, false), (3, false)]);
        }
    }

    /// The kit repeats a held key with the modifiers of its press. Shift let
    /// go of or pressed since stays so on the agent's screen: Shift was left
    /// down on another computer's.
    #[test]
    fn a_held_keys_repeats_leave_shift_as_it_is_now() {
        let shift = |shift| Modifiers { shift, ..Default::default() };
        for source in [MockSource::local_running("agent"), MockSource::remote_running("h1", "build-box", "web", true, None)] {
            for (key, types) in [("a", "a"), ("[", "ü")] {
                for at_press in [false, true] {
                    let mut pane = PaneState::new(Tab::Live);
                    pane.set_source(Some(source.clone()));
                    assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
                    let held = Keystroke { key_char: Some(types.into()), ..keystroke(key, shift(at_press)) };
                    pane.handle_modifiers(&shift(at_press));
                    pane.handle_key(&held, true, false, None);
                    for now in [!at_press, at_press] {
                        source.log.lock().unwrap().inputs.clear();
                        pane.handle_modifiers(&shift(now));
                        pane.handle_key(&held, true, true, None);
                        let sent: Vec<_> =
                            source.log.lock().unwrap().inputs.iter().flatten().filter_map(|e| if let SyntheticEvent::Key { key, pressed } = e { Some((*key, *pressed)) } else { None }).collect();
                        assert_eq!(sent, [(42, now)], "{types} pressed with Shift {at_press}, and Shift {now} since");
                    }
                }
            }
        }
    }

    /// A key held on a screen that takes the person's repeats repeats there
    /// when their own desktop repeats it, as the key its press sent, and
    /// stops with their release. A screen that repeats held keys itself is
    /// sent none. (Faults: the screen repeated a held key from when the
    /// press reached it, so a release that came late typed the key again;
    /// and a repeat sent to an older screen was refused with the release
    /// beside it.)
    #[test]
    fn a_held_key_repeats_on_the_screen_when_the_persons_desktop_repeats_it() {
        let key = |pressed| SyntheticEvent::Key { key: 30, pressed };
        for repeats in [false, true] {
            let mut source = MockSource::local_running("agent");
            Arc::get_mut(&mut source).unwrap().repeats = repeats;
            let mut pane = PaneState::new(Tab::Live);
            pane.set_source(Some(source.clone()));
            assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
            let a = keystroke("a", Modifiers::default());
            for held in [false, true, true] {
                pane.handle_key(&a, true, held, Some(30));
            }
            pane.handle_key(&a, false, false, Some(30));
            let sent: Vec<SyntheticEvent> = source.log.lock().unwrap().inputs.iter().flatten().cloned().collect();
            let repeat = SyntheticEvent::Repeat { key: 30 };
            let expected = if repeats { vec![key(true), repeat.clone(), repeat, key(false)] } else { vec![key(true), key(false)] };
            assert_eq!(sent, expected, "the screen takes the person's repeats: {repeats}");
        }
    }

    /// The keyboard leaving the picture of a screen being controlled, for
    /// another part of its window or with the window, lets go of the key and
    /// the Shift the picture pressed on the screen, once: the person's
    /// releases may go elsewhere then. The pane is in another app's window,
    /// as in Armada and the Screen viewer, whose own view alone is told
    /// that the window lost the keyboard. (Fault: a key held as the person
    /// clicked the viewer's sidebar or another window stayed down on the
    /// screen, repeating, and Shift stayed down there, so a click on the
    /// screen became a Shift-click.)
    #[test]
    fn the_keyboard_leaving_the_picture_lets_go_of_what_it_held() {
        struct Host {
            pane: Child<ScreenPane>,
        }
        impl View for Host {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div().size_full().child(&self.pane).into_any_element()
            }
        }
        fn in_pane(window: &olo_kit::WindowHandle<Host>, change: impl FnOnce(&mut ScreenPane, &mut Cx<ScreenPane>) + Send + 'static) {
            olo_kit::lint::drawn(window, move |cx| cx.update_main_view(|host: &mut Host, cx| host.pane.update(cx, change)).unwrap());
        }
        let test = concat!(module_path!(), "::the_keyboard_leaving_the_picture_lets_go_of_what_it_held");
        if crate::private_test_process(test, "pane-leave-") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let (told, inputs) = mpsc::channel();
        let mut source = MockSource::local_running("work");
        Arc::get_mut(&mut source).unwrap().inputs_told = Some(told);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Control", 800.0, 540.0), |cx| Host { pane: cx.new_view(|cx| ScreenPane::new(Tab::Live, cx)) });
        in_pane(&window, move |pane, cx| {
            pane.set_source(Some(source), cx);
            pane.live.update(cx, |live, cx| live.set_shot(Arc::new(Shot { size: [1, 1], rgba: vec![255; 4] }), cx));
            pane.take_control(cx);
        });
        let mods = |shift| Modifiers { shift, ..Default::default() };
        let shift = move |held| ModifiersChangedEvent { modifiers: mods(held), capslock: Default::default() };
        let press = move |name: &str, held| KeyDownEvent { keystroke: keystroke(name, mods(held)), is_held: false };
        let release = move |name: &str, held| KeyUpEvent { keystroke: keystroke(name, mods(held)) };
        let key = |key, pressed| SyntheticEvent::Key { key, pressed };
        let next = || inputs.recv_timeout(olo_kit::lint::HANG_GUARD).expect("input for the screen");
        for with_window in [false, true] {
            olo_kit::lint::drawn(&window, move |cx| {
                cx.headless_key_event(shift(true));
                cx.headless_key_event(press("a", true))
            });
            assert_eq!(next(), [key(42, true)]);
            assert_eq!(next(), [key(30, true)]);
            // (The keyboard given to the viewer's sidebar, or to another
            // window.)
            olo_kit::lint::drawn(&window, move |cx| if with_window { cx.headless_active(false) } else { cx.blur() });
            assert_eq!(next(), [key(30, false), key(42, false)], "the keyboard left with the window: {with_window}");
            // Back, with the person's releases of A and Shift after it: the
            // next key goes on its own.
            if with_window {
                olo_kit::lint::drawn(&window, |cx| cx.headless_active(true));
            } else {
                in_pane(&window, |pane, cx| pane.live_focus.focus(cx));
            }
            olo_kit::lint::drawn(&window, move |cx| {
                cx.headless_key_event(release("a", true));
                cx.headless_key_event(shift(false));
                cx.headless_key_event(press("b", false));
                cx.headless_key_event(release("b", false))
            });
            assert_eq!(next(), [key(48, true)], "a key or Shift was let go of twice (the keyboard left with the window: {with_window})");
            assert_eq!(next(), [key(48, false)]);
        }
        in_pane(&window, |pane, cx| pane.stop_controlling(cx));
        window.close();
    }

    /// Take Control's keys changed to ⌘[, which no key types on a BÉPO
    /// keyboard: ⌘K, which it has as it comes, is the agent's screen's then.
    #[test]
    fn a_control_shortcut_no_key_types_takes_no_other_key() {
        use olo_protocol::letters::{Letters, set_current};
        if crate::private_test_process(concat!(module_path!(), "::a_control_shortcut_no_key_types_takes_no_other_key"), "control-key-") {
            return;
        }
        let takes = |key: &str| is_control_shortcut(&keystroke(key, Modifiers { control: true, shift: true, ..Default::default() }), true);
        assert!(takes("k"));
        let mut profile = olo_protocol::KeyboardProfile::default();
        profile.shortcuts.insert("screen.control".into(), vec!["Cmd+BracketLeft".into()]);
        olo_kit_base::keys::set(&profile);
        assert!(takes("[") && !takes("k"));
        set_current(Letters::of(olo_kit::keyboard_layout("fr", "bepo").expect("this computer has no layout fr bepo")));
        assert!(!takes("k"), "⌘K was taken from the screen");
    }

    #[test]
    fn stopped_screen_falls_back_to_history_preserving_tab_preference() {
        let src = MockSource::local_running("agent");
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(src.clone()));
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));

        let mut stopped = src.info();
        stopped.state = ScreenState::Stopped;
        assert!(pane.update_info(stopped));
        assert!(!pane.controlling());
        assert_eq!(pane.tab(), Tab::Live);
        assert_eq!(pane.shown_tab(), Tab::History);
        assert_eq!(pane.tabs(), vec![Tab::History, Tab::Stats, Tab::Passwords]);
        assert_eq!(pane.should_watch_live(), None);
        let ms = pane.menu_state(true, true, false, false, true, false);
        assert!(!ms.running && ms.can_clear && !ms.can_control && ms.can_export && ms.can_screenshot);
    }

    #[test]
    fn an_agents_screen_says_whose_it_is() {
        // (Olo Agent Armada's narrow window drops its list of screens, which said whose
        // each is: the header named only the host, which its heading names too.)
        let source = MockSource::remote_running("h1", "build-box", "web", true, None);
        let mut info = source.info();
        info.owner = Some("lead".into());
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(source));
        pane.update_info(info);
        assert_eq!(pane.header_subtitle(3, None, None, 10_000), "Running on host build-box · lead’s screen · up 9 s · 3 actions · 1280 × 800");
    }

    #[test]
    fn remote_screen_version_skew_disables_control_and_never_joins_clipboard() {
        let skewed = MockSource::remote_running("h1", "build-box", "qa", false, Some("Update Olo on this host to take control."));
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(skewed.clone()));

        assert_eq!(pane.take_control(), Ok(ControlAcquire::Noop));
        assert!(!pane.controlling());
        assert!(skewed.log.lock().unwrap().controlled_calls.is_empty());
        assert_eq!(skewed.log.lock().unwrap().clipboard_joins, 0);

        let (status, primary) = pane.live_status_line(None);
        assert_eq!(status, "Update Olo on this host to take control.");
        assert!(!primary);
        let ms = pane.menu_state(true, false, false, false, false, false);
        assert!(ms.running && !ms.can_control && !ms.can_move_windows && !ms.can_airplay);

        let remote_sub = pane.header_subtitle(3, None, None, 10_000);
        assert_eq!(remote_sub, "Running on host build-box · up 9 s · 3 actions · 1280 × 800");
        // A screen started again since its history was read (its history's start an older
        // one: 400 ms, the host's 1 s) is up since the later start, not the earlier.
        assert_eq!(pane.header_subtitle(3, None, Some(400), 10_000), "Running on host build-box · up 9 s · 3 actions · 1280 × 800");

        // Remote screen with known action count (lazy history unopened) leaves footer quiet
        // instead of showing "Watching." or contradicting "3 actions" with "No actions yet".
        let mut with_acts = MockSource::remote_running("h1", "build-box", "qa-acts", true, None).info();
        with_acts.actions = Some(3);
        let mut pane_acts = PaneState::new(Tab::Live);
        pane_acts.set_source(Some(MockSource::remote_running("h1", "build-box", "qa-acts", true, None)));
        pane_acts.update_info(with_acts);
        assert_eq!(pane_acts.live_status_line(None).0, "");

        // Zero-action screen shows "No actions yet" uniformly on local and remote.
        let mut pane_empty = PaneState::new(Tab::Live);
        pane_empty.set_source(Some(MockSource::remote_running("h1", "build-box", "qa-empty", true, None)));
        assert_eq!(pane_empty.live_status_line(None).0, "No actions yet");

        // Finding 24: local screen allows Take Control from History before Live opens,
        // while remote screen still gates on first live frame.
        let mut local_hist = PaneState::new(Tab::History);
        local_hist.set_source(Some(MockSource::local_running("agent")));
        assert!(local_hist.menu_state(true, false, false, false, false, false).can_control, "local Take Control must stay enabled on History");

        // Take Control stays disabled in menu_state until the first live frame arrives on remote.
        let ok_remote = MockSource::remote_running("h1", "build-box", "qa-2", true, None);
        pane.set_source(Some(ok_remote.clone()));
        assert!(!pane.menu_state(false, false, false, false, false, false).can_control, "Take Control disabled while loading");
        assert!(pane.menu_state(false, false, false, false, false, true).can_control, "Take Control enabled once picture arrives");

        // Finding 30: explicit non-empty LiveStatus::Message is NOT swallowed into generic loading overlay.
        pane.on_live_status(LiveStatus::Message("Waiting for host display".into()));
        assert!(!pane.is_live_loading(false));

        // Disconnected host screen reports "Last seen running on … <ago>" with NO dot inside the sentence.
        let mut disc = ok_remote.info();
        disc.capabilities.host_disconnected = true;
        let now = history::now_ms();
        disc.disconnected_at_ms = Some(now.saturating_sub(25 * 60_000));
        pane.update_info(disc);
        let disc_sub = pane.header_subtitle(0, None, None, now);
        assert_eq!(disc_sub, "Last seen running on host build-box 25 min ago · 1280 × 800");
        assert!(!pane.menu_state(false, false, false, false, false, true).can_control);

        // Reconnect and verify Take Control acquires and releases cleanly without touching clipboard.
        let ok_remote2 = MockSource::remote_running("h1", "build-box", "qa-2", true, None);
        pane.set_source(Some(ok_remote2.clone()));
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert_eq!(ok_remote2.log.lock().unwrap().clipboard_joins, 0);
        drop(pane);
        assert_eq!(ok_remote2.log.lock().unwrap().controlled_calls, vec![true, false]);
    }

    #[test]
    fn local_header_omits_host_and_rename_normalizes() {
        let src = MockSource::local_running("agent");
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(src.clone()));
        // Final pass A.2: no-hosts local screens share the unified order
        // ("Running · up T · N actions · W × H"), dropping resolution first and
        // omitting "last …" (which lives in the Live footer).
        assert_eq!(pane.header_subtitle(0, None, None, 10_000), "Running · 1440 × 900");
        assert_eq!(pane.header_subtitle(1, None, Some(1_000), 10_000), "Running · up 9 s · 1 action · 1440 × 900");
        // Once any remote host is listed (`show_location = true`), adds "on this computer".
        let mut with_loc = src.info();
        with_loc.capabilities.show_location = true;
        pane.update_info(with_loc);
        assert_eq!(pane.header_subtitle(2, None, Some(1_000), 10_000), "Running on this computer · up 9 s · 2 actions · 1440 × 900");
        assert_eq!(pane.normalize_rename("  Browser QA  "), Some("Browser QA".into()));
        assert_eq!(pane.normalize_rename("   "), None);
        assert_eq!(pane.normalize_rename("agent"), None);
    }

    #[test]
    fn remote_control_refusal_shows_host_words_and_visibility_pauses_live() {
        let remote = MockSource::remote_running("h1", "build-box", "qa", true, None);
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(remote.clone()));
        assert_eq!(pane.should_watch_live(), Some(remote.id().clone()));
        assert_eq!(pane.running_screen_id(), Some(remote.id().clone()));

        // Hiding the pane pauses live without dropping the running screen identity.
        assert!(!pane.set_visible(false));
        assert_eq!(pane.should_watch_live(), None);
        assert_eq!(pane.running_screen_id(), Some(remote.id().clone()));
        assert!(!pane.set_visible(true));
        assert_eq!(pane.should_watch_live(), Some(remote.id().clone()));

        // Take Control, then host refuses with a Status message: pane drops out
        // of controlling without sending redundant `set_controlled(false)` and
        // shows the host's words where control unavailability is explained.
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());
        assert_eq!(pane.on_remote_control(false, Some("Someone else is controlling this screen.".into())), Some(false));
        assert!(!pane.controlling());
        assert_eq!(remote.log.lock().unwrap().controlled_calls, vec![true]);
        let (status, primary) = pane.live_status_line(None);
        assert_eq!(status, "Someone else is controlling this screen.");
        assert!(!primary);
    }

    #[test]
    fn astra_f13_screen_id_ignores_host_label_and_replaced_source_releases_old() {
        // Host label is display metadata, not identity.
        let id_a = ScreenId::host("h1", "Workstation A", "qa");
        let id_b = ScreenId::host("h1", "Workstation B", "qa");
        assert_eq!(id_a, id_b, "ScreenId equality must depend on host_id + name, not host_label");

        // Replacing source with a new Arc of the same ScreenId while controlling
        // must tear down control on the old source and report `changed == true`.
        let s1 = MockSource::local_running("agent");
        let s2 = MockSource::local_running("agent");
        let mut pane = PaneState::new(Tab::Live);
        assert!(pane.set_source(Some(s1.clone())));
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());

        assert!(pane.set_source(Some(s2.clone())), "new source instance with same ID must count as changed");
        assert!(!pane.controlling(), "replacing source must release old control binding");
        assert_eq!(s1.log.lock().unwrap().controlled_calls, vec![true, false]);
        assert!(s2.log.lock().unwrap().controlled_calls.is_empty());
    }

    #[test]
    fn astra_f14_remote_default_disables_control_until_host_verified() {
        let caps = PaneCapabilities::remote_default();
        assert!(!caps.can_control, "unknown host version must default to can_control = false");
        assert!(caps.control_disabled_reason.is_some());
    }

    #[test]
    fn astra_f15_failed_take_control_keeps_history_tab() {
        struct RefusingSource(MockSource);
        impl ScreenSource for RefusingSource {
            fn id(&self) -> &ScreenId {
                self.0.id()
            }
            fn info(&self) -> ScreenInfo {
                self.0.info()
            }
            fn watch_live(&self, m: Vec<u64>, cb: Box<dyn Fn(LiveEvent) + Send + Sync>) -> Box<dyn LiveHandle> {
                self.0.watch_live(m, cb)
            }
            fn set_controlled(&self, on: bool) -> Result<(), String> {
                if on { Err("Someone else is controlling this screen.".into()) } else { Ok(()) }
            }
            fn send_input(&self, e: Vec<SyntheticEvent>) {
                self.0.send_input(e)
            }
            fn join_clipboard(&self) -> Option<Box<dyn Send>> {
                None
            }
            fn follow_history(&self, cb: Box<dyn Fn(HistoryEvent) + Send + Sync>) -> Box<dyn HistoryHandle> {
                self.0.follow_history(cb)
            }
            fn frame_at(&self, at: u64) -> Result<Option<(u64, Frame)>, String> {
                self.0.frame_at(at)
            }
            fn export_video(&self, a: Option<&[usize]>, z: usize, p: &Path, cb: &mut dyn FnMut(f32) -> bool) -> Result<export::Made, String> {
                self.0.export_video(a, z, p, cb)
            }
            fn start(&self) -> Result<ScreenInfo, String> {
                self.0.start()
            }
            fn stop(&self) -> Result<(), String> {
                self.0.stop()
            }
            fn clear_history(&self) -> Result<(), String> {
                self.0.clear_history()
            }
            fn rename(&self, t: Option<&str>) -> Result<(), String> {
                self.0.rename(t)
            }
        }
        let inner = MockSource::local_running("agent");
        let refusing = Arc::new(RefusingSource(MockSource {
            id: inner.id.clone(),
            info: Mutex::new(inner.info()),
            log: Arc::default(),
            allow_clipboard: false,
            workspace_queries: None,
            give_queries: None,
            history_callbacks: None,
            live_callbacks: None,
            inputs_told: None,
            repeats: false,
        }));
        let mut pane = PaneState::new(Tab::History);
        pane.set_source(Some(refusing));
        assert_eq!(pane.tab(), Tab::History);
        assert!(pane.take_control().is_err());
        assert_eq!(pane.tab(), Tab::History, "failed take_control from History must not leave Live selected");

        // LiveStatus::Disconnected and LiveFailed must both disarm active control
        // AND explicitly release control on the source.
        let ok_src = MockSource::local_running("agent");
        pane.set_source(Some(ok_src.clone()));
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.on_live_status(LiveStatus::Disconnected("Connection lost.".into())));
        assert!(!pane.controlling());
        let (status, primary) = pane.live_status_line(None);
        assert_eq!(status, "Connection lost.");
        assert!(!primary);

        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.on_live_failed("Stream closed: bad tile".into()));
        assert!(!pane.controlling());
        let (status, _) = pane.live_status_line(None);
        assert_eq!(status, "Stream closed: bad tile");
        assert_eq!(ok_src.log.lock().unwrap().controlled_calls, vec![true, false, true, false]);
    }

    #[test]
    fn astra_f1_neon_r2_f1_control_shortcut_matches_normal_and_raw_terminal_mode() {
        let plain_a = keystroke("a", Modifiers::default());
        assert!(!is_control_shortcut(&plain_a, false));
        assert!(!is_control_shortcut(&plain_a, true));
        let ctrl_k = keystroke("k", Modifiers { control: true, ..Default::default() });
        let shift_ctrl_k = keystroke("k", Modifiers { control: true, shift: true, ..Default::default() });
        // Normal window (Agent Screens): ⌘K arrives as Ctrl+K (no Shift).
        assert!(is_control_shortcut(&ctrl_k, false));
        assert!(!is_control_shortcut(&shift_ctrl_k, false));
        // Terminal window (Rex, `raw = true`) on Mac/BeOS profile: ⌘K arrives with Shift added,
        // while ordinary left Ctrl+K (`shift: false`) MUST pass through to the controlled screen!
        let p = keys::profile();
        if p.command_key != olo_protocol::CommandKey::Control {
            assert!(is_control_shortcut(&shift_ctrl_k, true), "⌘K (Ctrl+Shift+K in raw mode) must toggle Take Control");
            assert!(!is_control_shortcut(&ctrl_k, true), "plain Ctrl+K must pass through in raw mode");
        }
    }

    #[test]
    fn astra_f10_and_f17_exports_survive_switch_and_late_lifecycle_replies_are_guarded() {
        let a = MockSource::local_running("screen-a");
        let b = MockSource::local_running("screen-b");
        let mut pane = PaneState::new(Tab::History);
        pane.set_source(Some(a.clone()));

        // Start export on A -> duplicate export blocked -> switch to B -> switch back to A -> progress & cancel intact.
        let cancel_a = pane.begin_export(a.id().clone(), PathBuf::from("/var/tmp/a.mp4")).expect("first export");
        assert!(pane.begin_export(a.id().clone(), PathBuf::from("/var/tmp/a.mp4")).is_none(), "duplicate export on A blocked");
        assert!(pane.update_export_progress(a.id(), 0.45));
        pane.set_source(Some(b.clone()));
        assert!(!pane.is_exporting_current());
        assert!(!pane.update_export_progress(a.id(), 0.70));
        pane.set_source(Some(a.clone()));
        let (done, reconnected_cancel) = pane.export_for_current().expect("export reconnected on return to A");
        assert!((done - 0.70).abs() < 1e-6);
        assert!(Arc::ptr_eq(&cancel_a.flag(), &reconnected_cancel.flag()));
        assert!(pane.finish_export(a.id()));
        assert!(!pane.is_exporting_current());

        // Late Started(A) arriving while viewing B's History must NOT switch B to Live.
        pane.set_source(Some(b.clone()));
        pane.set_tab(Tab::History);
        assert!(!pane.on_started_reply(a.id(), Some(a.info())));
        assert_eq!(pane.tab(), Tab::History);

        // Late Stopped(B) arriving for matching source releases B's control cleanly,
        // while a delayed Stopped(B) from an OLD source instance MUST NOT stop/release
        // a replacement session under the same ScreenId (Astra #14).
        let b_dyn: Arc<dyn ScreenSource> = b.clone();
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());
        let old_b: Arc<dyn ScreenSource> = MockSource::local_running("screen-b");
        assert!(!pane.on_stopped_reply(b.id(), &old_b, None), "delayed stop reply from replaced source must be ignored");
        assert!(pane.controlling(), "replacement session must keep control");
        assert_eq!(pane.info().unwrap().state, ScreenState::Running);
        assert!(pane.on_stopped_reply(b.id(), &b_dyn, None));
        assert!(!pane.controlling());
        assert_eq!(pane.info().unwrap().state, ScreenState::Stopped);
    }

    #[test]
    fn review2_f7_f37_f47_f56_async_control_reconnect_release_geometry_and_live_shot() {
        struct AsyncRemote(MockSource);
        impl ScreenSource for AsyncRemote {
            fn id(&self) -> &ScreenId {
                self.0.id()
            }
            fn info(&self) -> ScreenInfo {
                self.0.info()
            }
            fn watch_live(&self, m: Vec<u64>, cb: Box<dyn Fn(LiveEvent) + Send + Sync>) -> Box<dyn LiveHandle> {
                self.0.watch_live(m, cb)
            }
            fn async_control(&self) -> bool {
                true
            }
            fn set_controlled(&self, on: bool) -> Result<(), String> {
                self.0.set_controlled(on)
            }
            fn send_input(&self, e: Vec<SyntheticEvent>) {
                self.0.send_input(e)
            }
            fn join_clipboard(&self) -> Option<Box<dyn Send>> {
                None
            }
            fn follow_history(&self, cb: Box<dyn Fn(HistoryEvent) + Send + Sync>) -> Box<dyn HistoryHandle> {
                self.0.follow_history(cb)
            }
            fn frame_at(&self, at: u64) -> Result<Option<(u64, Frame)>, String> {
                self.0.frame_at(at)
            }
            fn export_video(&self, a: Option<&[usize]>, z: usize, p: &Path, cb: &mut dyn FnMut(f32) -> bool) -> Result<export::Made, String> {
                self.0.export_video(a, z, p, cb)
            }
            fn start(&self) -> Result<ScreenInfo, String> {
                self.0.start()
            }
            fn stop(&self) -> Result<(), String> {
                self.0.stop()
            }
            fn clear_history(&self) -> Result<(), String> {
                self.0.clear_history()
            }
            fn rename(&self, t: Option<&str>) -> Result<(), String> {
                self.0.rename(t)
            }
        }
        let inner = MockSource::remote_running("h1", "box", "qa", true, None);
        let log = inner.log.clone();
        let remote = Arc::new(AsyncRemote(MockSource {
            id: inner.id.clone(),
            info: Mutex::new(inner.info()),
            log: log.clone(),
            allow_clipboard: false,
            workspace_queries: None,
            give_queries: None,
            history_callbacks: None,
            live_callbacks: None,
            inputs_told: None,
            repeats: false,
        }));
        let mut pane = PaneState::new(Tab::History);
        pane.set_source(Some(remote));

        // Finding #37: async Take Control stays pending on History and ignores input until host grants.
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Pending));
        assert!(!pane.controlling());
        assert_eq!(pane.tab(), Tab::History);
        assert!(!pane.handle_key(&keystroke("a", Modifiers::default()), true, false, None));
        assert!(log.lock().unwrap().inputs.is_empty());

        // Host grants control -> pane commits Tab::Live & controlling.
        assert_eq!(pane.on_remote_control(true, None), Some(true));
        assert!(pane.controlling());
        assert_eq!(pane.tab(), Tab::Live);

        // Finding #7: Reconnecting status MUST explicitly release control on source!
        assert!(pane.on_live_status(LiveStatus::Reconnecting));
        assert!(!pane.controlling());
        assert_eq!(log.lock().unwrap().controlled_calls, vec![true, false]);

        // Finding #47: live frame resize updates logical pointer coordinates immediately.
        assert_eq!(pane.live_logical_size(), (1280.0, 800.0));
        pane.on_live_frame_size(1920, 1080);
        assert_eq!(pane.live_logical_size(), (1920.0, 1080.0));
        assert_eq!(pane.info().unwrap().size, Some((1920, 1080)));

        // Finding #56: on Tab::Live, Take Screenshot is available as soon as a live shot arrives
        // even when Replay has not loaded any history yet.
        let ms_before = pane.menu_state(false, false, false, false, false, false);
        assert!(!ms_before.can_screenshot);
        let ms_live = pane.menu_state(false, false, false, false, false, true);
        assert!(ms_live.can_screenshot, "Live screenshot must be enabled once live picture arrives");
        pane.set_tab(Tab::History);
        let ms_hist = pane.menu_state(false, false, false, false, false, true);
        assert!(!ms_hist.can_screenshot, "History screenshot must require loaded history frames");

        // Finding #17 & #32: dropping PaneState fires cancel hooks for exports and screenshots.
        let exp_cancel = pane.begin_export(ScreenId::host("h1", "box", "qa"), PathBuf::from("/var/tmp/x.mp4")).unwrap();
        let (_, shot_cancel) = pane.register_shot();
        let exp_hook = Arc::new(AtomicBool::new(false));
        let shot_hook = Arc::new(AtomicBool::new(false));
        let eh = exp_hook.clone();
        let sh = shot_hook.clone();
        exp_cancel.register_hook(move || eh.store(true, Ordering::SeqCst));
        shot_cancel.register_hook(move || sh.store(true, Ordering::SeqCst));
        drop(pane);
        assert!(exp_hook.load(Ordering::Acquire), "dropping PaneState must fire export cancel hook");
        assert!(shot_hook.load(Ordering::Acquire), "dropping PaneState must fire screenshot cancel hook");
    }

    #[test]
    fn lazy_remote_history_only_follows_on_history_stats_or_export() {
        struct LazyRemote(MockSource);
        impl ScreenSource for LazyRemote {
            fn id(&self) -> &ScreenId {
                self.0.id()
            }
            fn info(&self) -> ScreenInfo {
                self.0.info()
            }
            fn watch_live(&self, m: Vec<u64>, cb: Box<dyn Fn(LiveEvent) + Send + Sync>) -> Box<dyn LiveHandle> {
                self.0.watch_live(m, cb)
            }
            fn set_controlled(&self, on: bool) -> Result<(), String> {
                self.0.set_controlled(on)
            }
            fn send_input(&self, e: Vec<SyntheticEvent>) {
                self.0.send_input(e)
            }
            fn join_clipboard(&self) -> Option<Box<dyn Send>> {
                None
            }
            fn lazy_history(&self) -> bool {
                true
            }
            fn follow_history(&self, cb: Box<dyn Fn(HistoryEvent) + Send + Sync>) -> Box<dyn HistoryHandle> {
                self.0.follow_history(cb)
            }
            fn frame_at(&self, at: u64) -> Result<Option<(u64, Frame)>, String> {
                self.0.frame_at(at)
            }
            fn export_video(&self, a: Option<&[usize]>, z: usize, p: &Path, cb: &mut dyn FnMut(f32) -> bool) -> Result<export::Made, String> {
                self.0.export_video(a, z, p, cb)
            }
            fn start(&self) -> Result<ScreenInfo, String> {
                self.0.start()
            }
            fn stop(&self) -> Result<(), String> {
                self.0.stop()
            }
            fn clear_history(&self) -> Result<(), String> {
                self.0.clear_history()
            }
            fn rename(&self, t: Option<&str>) -> Result<(), String> {
                self.0.rename(t)
            }
        }
        let inner = MockSource::remote_running("h1", "box", "qa", true, None);
        let remote = Arc::new(LazyRemote(MockSource {
            id: inner.id.clone(),
            info: Mutex::new(inner.info()),
            log: Arc::default(),
            allow_clipboard: false,
            workspace_queries: None,
            give_queries: None,
            history_callbacks: None,
            live_callbacks: None,
            inputs_told: None,
            repeats: false,
        }));
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(remote.clone()));
        assert!(!pane.should_follow_history(), "Live tab must not open remote history");
        pane.set_tab(Tab::Passwords);
        assert!(!pane.should_follow_history(), "Passwords tab must not open remote history");
        pane.set_tab(Tab::History);
        assert!(pane.should_follow_history(), "History tab must open remote history");
        pane.set_tab(Tab::Stats);
        assert!(pane.should_follow_history(), "Stats tab must open remote history");
        pane.set_visible(false);
        assert!(!pane.should_follow_history(), "hidden pane must close remote history when not exporting");
        pane.begin_export(remote.id().clone(), PathBuf::from("/var/tmp/qa.mp4")).unwrap();
        assert!(pane.should_follow_history(), "active export keeps remote history active");
        pane.finish_export(remote.id());
        assert!(!pane.should_follow_history());
    }

    #[test]
    fn warning_status_shows_without_dropping_control_and_discontiguous_export_gated() {
        let remote = MockSource::remote_running("h1", "box", "qa", true, None);
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(remote.clone()));

        // Warning while watching shows message and never revokes control.
        assert!(!pane.on_live_status(LiveStatus::Warning("Couldn't capture the screen: busy".into())));
        let (status, primary) = pane.live_status_line(None);
        assert_eq!(status, "Couldn't capture the screen: busy");
        assert!(!primary);
        assert_eq!(pane.live_placeholder(), "Couldn't capture the screen: busy");

        // Warning while controlling stays in control AND keeps warning visible.
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());
        assert!(!pane.on_live_status(LiveStatus::Warning("Screen picture exceeds limit.".into())));
        assert!(pane.controlling(), "Warning must never drop control");
        let (status, primary) = pane.live_status_line(None);
        assert_eq!(status, "You have control — Screen picture exceeds limit.");
        assert!(primary);

        // Wheel notches forward as SyntheticEvent::Wheel { dx, dy }.
        assert!(pane.handle_scroll(100.0, 200.0, ScrollDelta::Lines(Point { x: 1.0, y: -3.0 })));
        let last_in = remote.log.lock().unwrap().inputs.last().cloned().unwrap();
        assert_eq!(last_in, vec![SyntheticEvent::Move { x: 100.0, y: 200.0 }, SyntheticEvent::Wheel { dx: -1, dy: 1 }]);

        // Older host lacking `can_export_discontiguous`: contiguous export offered, discontiguous NOT offered.
        assert!(pane.can_export_selection(false));
        assert!(!pane.can_export_selection(true), "discontiguous export must not be offered when host lacks capability");

        // Modern host with `can_export_discontiguous`: discontiguous export IS offered.
        let mut modern_info = remote.info();
        modern_info.capabilities = PaneCapabilities::remote_with_control();
        assert!(pane.update_info(modern_info));
        assert!(pane.can_export_selection(true));
    }

    #[test]
    fn round3_f5_f6_f10_f24_f28_disconnect_visibility_and_frame_gate() {
        // Finding 6: set_visible(false) releases control, drops clipboard, and pauses live.
        let local = MockSource::local_running("local-a");
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(local.clone()));
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());
        assert!(pane.set_visible(false), "hiding while controlling must report change");
        assert!(!pane.controlling(), "hiding pane must release control");
        assert_eq!(pane.should_watch_live(), None, "hiding pane must stop live watching");
        assert_eq!(local.log.lock().unwrap().controlled_calls, vec![true, false]);

        // Finding 10 & 28: host_disconnected stops live watching and prevents history follow;
        // reconnecting restores should_watch_live().
        let remote = MockSource::remote_running("h1", "build-farm", "qa", true, None);
        let mut rpane = PaneState::new(Tab::Live);
        rpane.set_source(Some(remote.clone()));
        assert_eq!(rpane.should_watch_live(), Some(remote.id().clone()));
        let mut disc = remote.info();
        disc.capabilities.host_disconnected = true;
        rpane.update_info(disc);
        assert_eq!(rpane.should_watch_live(), None, "disconnected host must not watch live");
        assert!(!rpane.should_follow_history(), "disconnected host must not follow history");
        // Reconnect resumes watch_live cleanly.
        rpane.update_info(remote.info());
        assert_eq!(rpane.should_watch_live(), Some(remote.id().clone()));

        // Finding 28: stopped remote screen while offline defaults to History and reports host_disconnected.
        let mut stopped_disc = remote.info();
        stopped_disc.state = ScreenState::Stopped;
        stopped_disc.capabilities.host_disconnected = true;
        rpane.update_info(stopped_disc);
        assert_eq!(rpane.shown_tab(), Tab::History);
        assert!(rpane.info().unwrap().capabilities.host_disconnected);
        assert!(!rpane.should_follow_history());
    }

    #[test]
    fn final_pass_a4_b9_loading_disconnected_footer_and_stale_replay_latest() {
        let now = history::now_ms();
        let act_at = now.saturating_sub(60_050);
        let act_end = act_at + 50;
        let remote = MockSource::remote_running("h1", "dev-box", "qa", true, None);
        let mut info = remote.info();
        info.actions = Some(3);
        info.last_used_ms = Some(act_end);
        let mut pane = PaneState::new(Tab::Live);
        pane.set_source(Some(remote.clone()));
        pane.update_info(info.clone());

        let act3 = history::Action { at: act_at, ms: 50, kind: "click".into(), args: vec!["810".into(), "420".into()], result: None, error: None, ..Default::default() };

        // A.4: While loading (`LiveStatus::Connecting`), shows `Latest: ACTION · TIME` as soon as known.
        assert_eq!(pane.live_status, LiveStatus::Connecting);
        assert!(pane.latest_action_is_current(&act3, 3));
        let (cmd, suf) = pane.live_latest_runs(Some(&act3), now).expect("loading footer must show known latest");
        assert_eq!(cmd, "click 810 420");
        assert_eq!(suf, "  ·  1 min ago");

        // Agy-review R1 #7: `header_subtitle` uptime & `live_latest_runs` / `"Last seen"` relative times
        // format through `olo_kit::ago::age` (scheduling `holds_until` wakeups while keeping `now_ms` deterministic).
        let syn_act = history::Action { at: 4_000, ms: 50, kind: "click".into(), args: vec!["10".into(), "20".into()], result: None, error: None, ..Default::default() };
        assert_eq!(pane.live_latest_runs(Some(&syn_act), 10_000).unwrap().1, "  ·  just now");
        assert_eq!(pane.live_latest_runs(Some(&syn_act), 70_050).unwrap().1, "  ·  1 min ago");
        let up_fmt = |a: Duration| format!("up {}", stats::span(a.as_millis() as u64));
        assert_eq!(olo_kit::ago::until_change(Duration::from_secs(9), &up_fmt, &up_fmt(Duration::from_secs(9))), Duration::from_secs(1));
        assert_eq!(olo_kit::ago::until_change(Duration::from_secs(61), &up_fmt, &up_fmt(Duration::from_secs(61))), Duration::from_secs(59));
        assert_eq!(olo_kit::ago::until_change(Duration::from_secs(3), &stats::ago_words, &stats::ago_words(Duration::from_secs(3))), Duration::from_secs(7));

        // A.4: While disconnected (`host_disconnected = true`), still shows last known `Latest:`
        // (painted in secondary ink by `live_tab`), and returns None only when nothing is known.
        let mut disc = info.clone();
        disc.capabilities.host_disconnected = true;
        pane.update_info(disc);
        let (cmd_d, suf_d) = pane.live_latest_runs(Some(&act3), now).expect("disconnected footer must show last known action");
        assert_eq!(cmd_d, "click 810 420");
        assert_eq!(suf_d, "  ·  1 min ago");
        assert_eq!(pane.live_latest_runs(None, now), None);

        // B.9 (#30): once host metadata advances (`last_used_ms` OR `actions` count) beyond the
        // suspended replay's action 3, `latest_action_is_current` returns false so action 3 is
        // NEVER labelled "Latest", and header subtitle uses the newer count `4 actions`.
        let mut newer_ts = info.clone();
        newer_ts.last_used_ms = Some(act_end + 10_000);
        pane.update_info(newer_ts);
        assert!(!pane.latest_action_is_current(&act3, 3), "stale replay timestamp must not be labelled Latest");

        let mut newer_count = info.clone();
        newer_count.actions = Some(4);
        pane.update_info(newer_count);
        assert!(!pane.latest_action_is_current(&act3, 3), "stale replay count must not be labelled Latest");
        let sub = pane.header_subtitle(3, Some(act_end), None, now);
        assert!(sub.contains("4 actions"), "header must show newest action count, got: {sub}");
    }

    #[test]
    fn final_pass_b1_b2_b3_live_gen_race_hidden_control_stop_binding_and_capture() {
        // B.1 (#5, #10): `Reconnecting` for retired gen 1 arriving AFTER `pending_live`
        // already holds gen 2's first keyframe MUST preserve gen 2 and reject stale gen 1.
        let pending: PendingLiveFrame = Arc::new(olo_sync::Mutex::new(None));
        let mut tracker = LiveGenTracker::default();
        let shot2 = Arc::new(Shot { size: [16, 16], rgba: vec![2; 16 * 16 * 4] });

        assert!(tracker.accept_frame(7, 1));
        // Delivery worker queued Reconnecting(gen=1), then new conn put (watch=7, gen=2, shot2) in pending_live.
        *pending.lock().unwrap() = Some(QueuedPicture { watch: 7, conn_gen: 2, capture: None, shot: shot2.clone() });
        let (clear_displayed, newer_shown) = tracker.retire(&pending, 7, 1);
        assert!(clear_displayed, "old gen-1 displayed picture must be cleared");
        assert!(!newer_shown);
        // Gen-2 keyframe in pending_live MUST still be present!
        let taken = pending.lock().unwrap().take().expect("gen-2 keyframe must survive gen-1 Reconnecting");
        assert_eq!((taken.watch, taken.conn_gen), (7, 2));
        assert!(tracker.accept_frame(taken.watch, taken.conn_gen), "gen-2 keyframe must be accepted");
        assert!(!tracker.accept_frame(7, 1), "stale gen-1 frame must be rejected after gen-1 retired");

        // If gen-2 was ALREADY shown before a late gen-1 status arrives, do not clear displayed or revert status!
        let (clear_again, newer_already) = tracker.retire(&pending, 7, 1);
        assert!(!clear_again);
        assert!(newer_already);

        // B.2 (#6): hidden local pane disables Control menu item AND refuses `take_control()`
        // without calling source.set_controlled(true); unhiding restores immediate local control from History.
        let local = MockSource::local_running("local-hidden");
        let mut pane = PaneState::new(Tab::History);
        pane.set_source(Some(local.clone()));
        pane.set_visible(false);
        assert!(!pane.menu_state(false, false, false, false, false, false).can_control, "hidden pane must disable Control menu");
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Noop));
        assert!(!pane.controlling());
        assert!(local.log.lock().unwrap().controlled_calls.is_empty(), "hidden pane must not acquire local control");

        pane.set_visible(true);
        assert!(pane.menu_state(false, false, false, false, false, false).can_control, "visible local History keeps Control enabled");
        assert_eq!(pane.take_control(), Ok(ControlAcquire::Acquired));
        assert!(pane.controlling());

        // B.2 (#5/#24): Stop confirmation verifies exact captured source + generation before releasing control.
        let captured: Arc<dyn ScreenSource> = local.clone();
        assert!(pane.matches_captured_stop(local.id(), &captured, local.session_started(), None));
        let replacement = MockSource::local_running("local-hidden");
        pane.set_source(Some(replacement.clone()));
        assert!(!pane.matches_captured_stop(local.id(), &captured, local.session_started(), None), "stale Stop dialog must not match replacement source under same ScreenId");

        // B.3 (#4) & Astra #10: shared `capture_stop_expectations` sends Some(0)
        // for verified-empty screens (`Some(0)`), fails closed on local unknown
        // history (`None` with no timestamp) and remote running screens without `started`.
        assert_eq!(capture_stop_expectations(false, Some(1000), None, None, Some(0)).unwrap(), (Some(1000), Some(0)));
        assert_eq!(capture_stop_expectations(true, Some(1000), None, None, Some(0)).unwrap(), (Some(1000), Some(0)));
        assert!(capture_stop_expectations(true, Some(1000), None, None, None).is_err(), "local Stop with unknown history count must fail closed (Astra #10)");
        assert_eq!(capture_stop_expectations(false, Some(1000), Some(5000), Some(9000), Some(3)).unwrap(), (Some(1000), Some(9000)));
        assert!(capture_stop_expectations(false, None, None, None, Some(0)).is_err(), "remote Stop without started must fail closed");

        // B.8 (#26): `PaneState::info_rev` advances on every `update_info` / `set_source`
        // so a delayed `PaneMsg::Renamed` reply carrying an older revision cannot overwrite
        // newer Follow metadata or a replacement source.
        let rev_before = pane.info_rev;
        let mut updated = replacement.info();
        updated.title = Some("Follow Title".into());
        pane.update_info(updated);
        assert!(pane.info_rev > rev_before, "update_info must advance info_rev to guard delayed Rename replies");
        let rev_after_info = pane.info_rev;
        let replacement2 = MockSource::local_running("local-hidden");
        pane.set_source(Some(replacement2));
        assert!(pane.info_rev > rev_after_info, "set_source must advance info_rev to guard delayed Rename replies");
    }

    #[test]
    fn agy_r2_f3_disconnected_history_and_stats_show_disconnected_panel_until_loaded_with_cache() {
        // Online never shows disconnected_panel.
        assert!(!should_show_disconnected_for_history(false, None));
        assert!(!should_show_disconnected_for_history(false, Some((false, true, false))));
        assert!(!should_show_disconnected_for_history(false, Some((true, true, true))));

        // Offline with no replay, unloaded replay, or empty+unavailable replay shows disconnected_panel.
        assert!(should_show_disconnected_for_history(true, None));
        assert!(should_show_disconnected_for_history(true, Some((false, true, false))));
        assert!(should_show_disconnected_for_history(true, Some((true, true, true))));

        // Offline with already-loaded cached actions (or genuinely empty loaded history) stays readable!
        assert!(!should_show_disconnected_for_history(true, Some((true, false, false))));
        assert!(!should_show_disconnected_for_history(true, Some((true, true, false))));
    }

    #[test]
    fn opus_r2_short_narrow_chrome_plan_analytical_zoom_and_strict_stop() {
        // Short horizontal third (`tile-h-third`: 1240 x 210 pt pane): merges title/status/controls
        // onto TabView's top strip with uniform 6 pt well margins (Opus #7).
        let h_third = plan_pane_chrome(1240.0, 210.0, true, false);
        assert!(h_third.hide_subtitle);
        assert!(h_third.hide_footer_caption);
        assert!(h_third.compact_inline_tabs);
        assert!(!h_third.wrap_buttons);
        let well_h_third = 210.0 - 4.0 - 6.0 - 4.0 - olo_kit::widgets::TAB_HEIGHT - 4.0 - 2.0 * COMPACT_WELL_PAD;
        assert!(well_h_third >= 130.0, "tile-h-third Live well should be >= 130 pt, got {well_h_third}");

        // Horizontal half (`tile-h-half`: 1000 x 275 pt pane): keeps full header & footer.
        let h_half = plan_pane_chrome(1000.0, 275.0, true, false);
        assert!(!h_half.hide_subtitle);
        assert!(!h_half.hide_footer_caption);
        assert!(!h_half.compact_inline_tabs);
        assert!(!h_half.wrap_buttons);

        // Quarter tile (`640 x 400`): single header row (`[Take Screenshot…] [Screen ▾]`), no wrap.
        let quarter = plan_pane_chrome(640.0, 400.0, true, false);
        assert!(!quarter.wrap_buttons);

        // Narrow vertical third (`tile-v-third`: 426 x 700 pt pane): wraps buttons unless host hides them.
        let v_third = plan_pane_chrome(426.0, 700.0, true, false);
        assert!(!v_third.hide_subtitle);
        assert!(!v_third.hide_footer_caption);
        assert!(v_third.wrap_buttons);

        // Opus #1 / Neon-look #1: analytical zoom scale tracks tile dimensions immediately.
        let s_full = analytical_live_fit_scale(960.0, 620.0, false, false, false, 1440.0, 900.0).unwrap();
        let s_vhalf = analytical_live_fit_scale(640.0, 620.0, false, false, false, 1440.0, 900.0).unwrap();
        let s_vthird = analytical_live_fit_scale(426.0, 620.0, true, false, false, 1440.0, 900.0).unwrap();
        let s_hhalf = analytical_live_fit_scale(1000.0, 275.0, false, false, false, 1440.0, 900.0).unwrap();
        assert!(s_full > s_vhalf && s_vhalf > s_vthird, "narrower tiles must decrease zoom scale: full={s_full} vhalf={s_vhalf} vthird={s_vthird}");
        assert!(s_hhalf < s_full, "shorter h-half tile must shrink zoom scale: hhalf={s_hhalf} full={s_full}");
        // A pane too short for its header and tabs (110 pt, under a sheet of its host's in a
        // short window) draws the screen nearly its whole height: with them, a strip.
        let short = fit_scale_in(500.0, 110.0, true, 1280.0, 800.0).unwrap();
        assert!(short * 800.0 >= 90.0, "a short pane drew its screen {} pt high", short * 800.0);
        // And one too narrow for its tabs and header (234 pt, beside that sheet) shows the
        // screen alone: with them, its four tabs were cut to "…" and its header ran over.
        assert!(plan_pane_chrome(234.0, 200.0, true, true).live_only, "a pane too narrow for its tabs kept them");
        assert!(!plan_pane_chrome(234.0, 200.0, false, true).live_only, "a pane showing no running screen lost its tabs");
        assert!(!plan_pane_chrome(LIVE_ONLY_W, 200.0, true, true).live_only, "a pane wide enough for its tabs lost them");
        // Only where its host asks: a short wide pane (Armada's horizontal third) keeps Take
        // Control and its tabs on the tabs' strip, and a narrow one its tabs.
        let short_wide = plan_pane_chrome(1000.0, 140.0, true, false);
        assert!(!short_wide.live_only && short_wide.compact_inline_tabs, "a short wide pane lost Take Control and its tabs to a host that didn't ask");
        assert!(!plan_pane_chrome(234.0, 400.0, true, false).live_only, "a narrow pane lost its tabs to a host that didn't ask");

        // Astra #6 / Neon #2: strict Stop expectations fail closed when local history is unreadable/unverified.
        let refusal = capture_stop_expectations_strict(true, Some(1000), None, None, None, false).unwrap_err();
        assert!(refusal.ends_with("Try again once its history can be read."));
        assert!(capture_stop_expectations_strict(true, Some(1000), None, None, Some(1), false).is_err());
        assert_eq!(capture_stop_expectations_strict(true, Some(1000), None, None, Some(0), true).unwrap(), (Some(1000), Some(0)));
        assert_eq!(capture_stop_expectations_strict(true, Some(1000), None, Some(5000), Some(2), false).unwrap(), (Some(1000), Some(5000)));
    }

    #[test]
    fn r3_polish_astra_f25_neon_f2_control_shortcut_raw_mode_and_custom_bindings() {
        use olo_protocol::{Chord, CommandKey};

        // 1. Mac/BeOS raw mode translates `Command+K` to `Ctrl+Shift+K` (`requires_physical_command = true`):
        //    physical Left `Ctrl+Shift+K` (`physical_command_held = false`) MUST pass through,
        //    while physical `⌘K` (`physical_command_held = true`) MUST toggle control!
        let mac_cmd_k = Chord { key: keys::evdev("k"), ctrl: false, cmd: true, alt: false, shift: false };
        let resolved_mac = chord_app_side_detailed(&mac_cmd_k, CommandKey::Command, true).expect("resolve Mac raw Cmd+K");
        assert!(resolved_mac.requires_physical_command);
        assert!(resolved_mac.shortcut.shift && resolved_mac.shortcut.command);

        let k_ctrl_shift = Keystroke { key: "k".into(), key_char: None, names: None, composing: false, modifiers: Modifiers { control: true, shift: true, ..Modifiers::default() } };
        assert!(!match_resolved_control_shortcuts(std::slice::from_ref(&resolved_mac), &k_ctrl_shift, false), "Left Ctrl+Shift+K on Mac/BeOS raw mode must NOT be swallowed");
        assert!(match_resolved_control_shortcuts(std::slice::from_ref(&resolved_mac), &k_ctrl_shift, true), "Physical Command+K on Mac/BeOS raw mode MUST match");

        // 2. Custom non-command binding (e.g. `Alt+K` or `F9`) does NOT require physical Command
        //    and MUST match even when `physical_command_held = false`!
        let alt_k = Chord { key: keys::evdev("k"), ctrl: false, cmd: false, alt: true, shift: false };
        let resolved_alt = chord_app_side_detailed(&alt_k, CommandKey::Command, true).expect("resolve custom Alt+K");
        assert!(!resolved_alt.requires_physical_command);
        let k_alt = Keystroke { key: "k".into(), key_char: None, names: None, composing: false, modifiers: Modifiers { alt: true, ..Modifiers::default() } };
        assert!(match_resolved_control_shortcuts(&[resolved_alt], &k_alt, false), "custom non-command Alt+K binding must match without physical Command");

        // 3. Linux/Control-primary profile (`Ctrl+K`): does NOT set `requires_physical_command`.
        let linux_ctrl_k = Chord { key: keys::evdev("k"), ctrl: true, cmd: false, alt: false, shift: false };
        let resolved_linux = chord_app_side_detailed(&linux_ctrl_k, CommandKey::Control, true).expect("resolve Linux Ctrl+K");
        assert!(!resolved_linux.requires_physical_command);
        let k_ctrl = Keystroke { key: "k".into(), key_char: None, names: None, composing: false, modifiers: Modifiers { control: true, ..Modifiers::default() } };
        assert!(match_resolved_control_shortcuts(&[resolved_linux], &k_ctrl, false), "Linux Ctrl+K must match");
    }

    #[test]
    fn hidden_pane_pauses_immediately_tears_down_after_grace_and_cancels_on_show() {
        let _lint = olo_kit::lint::Lint::new();
        let events: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        struct RecordingLive(Arc<Mutex<Vec<&'static str>>>);
        impl LiveHandle for RecordingLive {
            fn set_paused(&mut self, paused: bool) {
                self.0.lock().unwrap().push(if paused { "pause" } else { "resume" });
            }
            fn stop(&mut self) {
                self.0.lock().unwrap().push("stop");
            }
        }
        impl Drop for RecordingLive {
            fn drop(&mut self) {
                self.0.lock().unwrap().push("drop");
            }
        }
        struct RecordingSource {
            inner: Arc<MockSource>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }
        impl ScreenSource for RecordingSource {
            fn id(&self) -> &ScreenId {
                self.inner.id()
            }
            fn info(&self) -> ScreenInfo {
                self.inner.info()
            }
            fn watch_live(&self, _: Vec<u64>, _: Box<dyn Fn(LiveEvent) + Send + Sync>) -> Box<dyn LiveHandle> {
                self.events.lock().unwrap().push("watch");
                Box::new(RecordingLive(self.events.clone()))
            }
            fn set_controlled(&self, on: bool) -> Result<(), String> {
                self.inner.set_controlled(on)
            }
            fn send_input(&self, evs: Vec<SyntheticEvent>) {
                self.inner.send_input(evs)
            }
            fn join_clipboard(&self) -> Option<Box<dyn Send>> {
                self.inner.join_clipboard()
            }
            fn follow_history(&self, cb: Box<dyn Fn(HistoryEvent) + Send + Sync>) -> Box<dyn HistoryHandle> {
                self.inner.follow_history(cb)
            }
            fn frame_at(&self, at_ms: u64) -> Result<Option<(u64, Frame)>, String> {
                self.inner.frame_at(at_ms)
            }
            fn export_video(&self, actions: Option<&[usize]>, zoom: usize, out: &Path, progress: &mut dyn FnMut(f32) -> bool) -> Result<export::Made, String> {
                self.inner.export_video(actions, zoom, out, progress)
            }
            fn start(&self) -> Result<ScreenInfo, String> {
                self.inner.start()
            }
            fn stop(&self) -> Result<(), String> {
                self.inner.stop()
            }
            fn clear_history(&self) -> Result<(), String> {
                self.inner.clear_history()
            }
            fn rename(&self, title: Option<&str>) -> Result<(), String> {
                self.inner.rename(title)
            }
        }
        let source = Arc::new(RecordingSource {
            inner: MockSource::remote_running("h1", "Host", "qa", true, None),
            events: events.clone(),
        });
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Visibility test", 640.0, 480.0), |cx| ScreenPane::new(Tab::Live, cx));
        // 1. Setting source while hidden must NOT open a live stream.
        change_pane(&window, {
            let source = source.clone();
            move |pane, cx| {
                pane.set_hide_close_delay(Duration::from_millis(30));
                pane.set_visible(false, cx);
                pane.set_source(Some(source), cx);
            }
        });
        assert_eq!(*events.lock().unwrap(), Vec::<&str>::new(), "hidden pane must not start watch_live");

        // 2. Showing opens the live stream; hiding pauses immediately; quick show cancels grace without dropping.
        change_pane(&window, |pane, cx| {
            pane.set_visible(true, cx);
            assert!(pane.watching.is_some());
            pane.set_visible(false, cx);
            assert!(pane.watching.is_some(), "grace period keeps stream paused briefly");
            assert!(pane.hide_close_timer.is_some(), "grace timer must be armed");
            pane.set_visible(true, cx);
            assert!(pane.hide_close_timer.is_none(), "showing cancels grace timer");
            assert!(pane.watching.is_some());
        });
        assert_eq!(*events.lock().unwrap(), vec!["watch", "pause", "resume"]);

        // 3. Hiding past the injected 30 ms grace drops the live stream while keeping active exports alive.
        let export_cancel = ExportCancel::new();
        change_pane(&window, {
            let cancel = export_cancel.clone();
            let id = source.id().clone();
            move |pane, cx| {
                pane.state.exports.insert(id, ActiveExport { _path: PathBuf::from("out.mp4"), done: 0.25, cancel });
                pane.set_visible(false, cx);
            }
        });
        olo_kit::lint::until_drawn(&window, "live stream released after short hide grace", |pane, _| pane.watching.is_none());
        let recorded = events.lock().unwrap().clone();
        assert!(recorded.ends_with(&["pause", "stop", "drop"]) || recorded.ends_with(&["pause", "drop"]), "expected pause then teardown, got {recorded:?}");
        assert!(!export_cancel.is_cancelled(), "active export must survive live stream hide teardown");
        window.close();
    }
}
