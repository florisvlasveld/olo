//! The program: its looper, its windows' loopers, and how it ends.
//!
//! BeOS's `BApplication` took over the main thread and gave every
//! window a thread of its own. Here [`run`] does: the main thread runs
//! the app's looper (what happens to the program as a whole: a launch
//! forwarded from another copy, the display's news), each window opened
//! with [`AppCx::open_window`] runs on a looper of its own, so one
//! window working never holds another up, and the display thread
//! (`crate::display`) reads input and draws for them all.

use std::{
    marker::PhantomData,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use olo_app::{Looper, LooperHandle, Messenger};
use olo_sync::{Mutex, MutexGuard};

use crate::{
    Bounds, Cx, Pixels, SharedString, Size, View, WindowBackgroundAppearance, WindowDecorations, WindowId, WindowKind, WindowParams,
    display::{DisplayEvent, display},
    point, px, size,
    window::{WindowCx, with_window},
};

struct Shared {
    app_id: String,
    main: LooperHandle,
    windows: AtomicUsize,
    /// How many windows the program has counted since it started. A
    /// `quit_if_empty` check keeps the number it was queued at.
    opened: AtomicU64,
    /// One more than the `opened` of the newest `quit_if_empty` check
    /// queued (0: none yet), for `is_quitting`.
    checking: AtomicU64,
    /// Stays running with no windows (a service, Deskbar).
    resident: AtomicBool,
    /// `close_all_and_quit` asked every window to close, and the program
    /// was resident before it: one refused, so it stays so.
    was_resident: AtomicBool,
    quitting: AtomicBool,
    /// Every window's looper, to end with the program.
    loopers: Mutex<Vec<LooperHandle>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

type Hook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// What the program does when app_server's connection is lost, and
/// when a display comes or goes.
static LOST: Mutex<Option<Hook>> = Mutex::new(None);
static DISPLAYS_CHANGED: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// What the program does when its connection to app_server is gone (it
/// restarted in place, or the GPU device was lost): `f` runs on the
/// app's looper. Without it, the program ends.
pub fn on_compositor_lost(f: impl Fn() + Send + Sync + 'static) {
    *LOST.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(f));
}

/// The display thread can end before the app's looper takes the notice.
/// Its handler will need the views that the app is still restoring.
#[cfg(target_os = "linux")]
pub(crate) fn reconnects() -> bool {
    !crate::session_ended() && !is_quitting() && LOST.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Has `f` run (on the app's looper) whenever a display comes, goes or
/// changes: [`displays`] lists them then.
pub fn on_displays_changed(f: impl Fn() + Send + Sync + 'static) {
    DISPLAYS_CHANGED.lock().unwrap_or_else(|e| e.into_inner()).push(std::sync::Arc::new(f));
}

/// Whether there's a compositor to show windows on (not a headless
/// run: the layout lint; nor a program that runs no app: a unit test,
/// whose display never connects to one).
pub fn has_compositor() -> bool {
    !crate::display::display().headless
}

/// Every display's bounds, in points, as app_server last said.
pub fn displays() -> Vec<Bounds<Pixels>> {
    crate::display::display().displays()
}

/// Every display's name (its output's: "eDP-1"), in [`displays`]' order:
/// what a layer surface is put on by (`LayerShellOptions::output`).
pub fn display_names() -> Vec<Option<String>> {
    crate::display::display().display_names()
}

/// Every display's name and the number this program gave it as it
/// arrived, in [`displays`]' order. A display unplugged and plugged back
/// in under the same name comes with a new number (0 where none is kept).
pub fn display_arrivals() -> Vec<(Option<String>, u64)> {
    crate::display::display().display_arrivals()
}

/// The modifiers the compositor takes dmabufs of format `fourcc` with
/// (empty: another program's pictures can't be shown from the GPU,
/// `WindowCx::set_external_buffer`). Asked of the display thread once,
/// as a view that shows such pictures starts.
pub fn external_modifiers(fourcc: u32) -> Vec<u64> {
    external_layouts(fourcc).modifiers
}

/// [`external_modifiers`] with the GPU they are for: what a program that
/// draws such pictures itself needs, to draw them on that GPU. The two
/// come in one answer, as they change together.
pub fn external_layouts(fourcc: u32) -> crate::ExternalLayouts {
    use crate::platform::LinuxClient as _;
    crate::display::display().ask(move |on| on.client.wayland().map(|c| c.external_layouts(fourcc)).unwrap_or_default()).unwrap_or_default()
}

/// Who hears of the session lock, on the app's looper.
struct LockHandler(std::rc::Rc<std::cell::RefCell<dyn FnMut(crate::SessionLockEvent, &mut AppCx)>>);

/// Locks the session (ext-session-lock; app_server lets only its lock
/// screen): `on_event` hears, on the app's looper, when it's locked
/// (then a window with `WindowSpec::session_lock_output` is opened on
/// each of [`display_arrivals`]), when outputs change while it is (cover
/// the new ones), and when app_server ends or refuses it.
pub fn lock_session(app: &mut AppCx, on_event: impl FnMut(crate::SessionLockEvent, &mut AppCx) + 'static) -> anyhow::Result<()> {
    app.looper.set_state(LockHandler(std::rc::Rc::new(std::cell::RefCell::new(on_event))));
    display().lock_session()
}

/// Ends the session lock (the lock screen was answered): app_server has
/// been told by the time this returns, so the program may end.
pub fn unlock_session() {
    display().unlock_session()
}

/// Whether the program is ending: it was told to quit, or its last
/// window has gone and nothing has opened since. The second case covers
/// the turn between the count reaching zero and `quit_if_empty` running
/// on the app's looper, so a launch that arrives in that turn is still
/// refused and starts a copy of its own. It holds while the newest
/// check is the one queued for the program as it is now: no window
/// counted since, and still empty.
pub fn is_quitting() -> bool {
    shared().is_some_and(|s| s.quitting.load(Ordering::Acquire) || (s.checking.load(Ordering::Acquire) == s.opened.load(Ordering::Acquire) + 1 && is_empty(s)))
}

/// Whether the program has no window, open or on its way, and nothing
/// else keeping it running.
fn is_empty(shared: &Shared) -> bool {
    shared.windows.load(Ordering::Acquire) == 0 && !shared.resident.load(Ordering::Acquire)
}

fn shared() -> Option<&'static Shared> {
    SHARED.get()
}

/// The program's id (`olo.tracker`).
pub fn app_id() -> &'static str {
    shared().map(|s| s.app_id.as_str()).unwrap_or("")
}

/// Counts a window that opens on a looper already running
/// (`open_window_here`, a tip). `open_window` counts earlier, through
/// [`Asked`].
pub(crate) fn window_opened() {
    if let Some(shared) = shared() {
        let loopers = shared.loopers.lock().unwrap_or_else(|e| e.into_inner());
        count_window(shared, &loopers);
    }
}

/// Counts a window. Every count is made while holding `loopers`, so the
/// check in `quit_if_empty`, which holds it too, sees a window's count
/// and its number together or neither. The count rises before the
/// number: a window that closes relies on that order
/// (`quit_if_empty`).
fn count_window(shared: &Shared, _loopers: &MutexGuard<'_, Vec<LooperHandle>>) {
    shared.windows.fetch_add(1, Ordering::AcqRel);
    shared.opened.fetch_add(1, Ordering::AcqRel);
}

/// Guard for a window requested on its own looper ([`open_window`])
/// before its view is built, counting it as open immediately. Its
/// looper creates the surface and view a few milliseconds later;
/// without this count, a program whose last other window closed in
/// between would quit before the new window appeared (such as an alert
/// opened as the last document closed). Once built, the window takes
/// over the count ([`Asked::taken`]). If this guard is dropped any
/// other way (opening failed, building the view unwound, or the thread
/// never ran), `Drop` calls `window_closed()` so a program with no
/// other open windows still quits.
pub(crate) struct Asked(());

impl Asked {
    /// Counts the window. `open_window` holds `loopers` here (None when
    /// no program runs, and then nothing is counted).
    fn new(loopers: Option<&MutexGuard<'_, Vec<LooperHandle>>>) -> Asked {
        if let (Some(shared), Some(loopers)) = (shared(), loopers) {
            count_window(shared, loopers);
        }
        Asked(())
    }

    /// The window is built and holds the count itself from here.
    pub(crate) fn taken(self) {
        std::mem::forget(self);
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        window_closed();
    }
}

/// A window the program expects and has not asked for yet: one that work
/// on another thread opens when it answers (a file read on a worker,
/// whose document opens afterwards, or the alert that says it couldn't
/// be read). [`open_window`] counts a window from the call, but nothing
/// counts between the request for such work and its answer, so a program
/// whose last window closed in that stretch ended and the answer's
/// window never opened.
///
/// An expected window counts as a window from [`expect_window`] until it
/// is dropped: the program runs on, and a check for the last window
/// queued before it was taken stands down (`quit_if_empty`). Send it
/// with the work and with its answer, and drop it after the window is
/// asked for, or when no window will come. Dropped, it is counted out as
/// a closed window is, on any thread, so a program with nothing else
/// open ends then.
///
/// [`close_all_and_quit`] asks windows to close and has nothing to ask
/// of an expected one: the program runs on until it is dropped.
#[must_use = "the program is kept running only while this is held"]
pub struct ExpectedWindow {
    /// Held for its drop, which gives the count back. None when it was
    /// taken before the program ran.
    _counted: Option<Asked>,
}

/// Counts a window the program expects ([`ExpectedWindow`]). From any
/// thread. Taken before the program runs ([`run`]), it counts nothing,
/// then and when it is dropped.
pub fn expect_window() -> ExpectedWindow {
    let Some(shared) = shared() else { return ExpectedWindow { _counted: None } };
    let loopers = shared.loopers.lock().unwrap_or_else(|e| e.into_inner());
    ExpectedWindow { _counted: Some(Asked::new(Some(&loopers))) }
}

pub(crate) fn window_closed() {
    let Some(shared) = shared() else { return };
    let left = shared.windows.fetch_sub(1, Ordering::AcqRel).saturating_sub(1);
    if left == 0 {
        quit_if_empty(shared);
    }
}

/// The automatic quit: the program's last window has gone. The app's
/// looper decides, because the count can rise again before it gets
/// there. A window that fails while the app's startup is still opening
/// windows brings the count to zero for a moment, and a quit decided on
/// the window's thread ended the windows opened after it (documents
/// restored after an upgrade). The check reads the count and residency
/// again and stops the app's looper in the same turn, so no message
/// queued behind the check runs in a program that has decided to end.
///
/// A check decides only for the empty stretch that queued it. It keeps
/// the number of windows counted so far (`opened`), and does nothing if
/// a window was counted since, even when that window has gone too: its
/// going queued a check of its own, behind any message the app's looper
/// was sent in between. Otherwise the older check would end the program
/// ahead of a message that opens a window.
/// An explicit [`quit`] does not come through here.
fn quit_if_empty(shared: &'static Shared) {
    // The number is read first and the count looked at again after it,
    // because this thread can be paused after its window was counted
    // out. If another window was counted meanwhile and is still open,
    // nothing is queued here: that window's closing queues the check.
    // If it has closed too, what it sent the app's looper before
    // closing is already queued ahead of this check.
    let at = shared.opened.load(Ordering::Acquire);
    if !is_empty(shared) {
        return;
    }
    shared.checking.fetch_max(at + 1, Ordering::AcqRel);
    shared.main.post(move |looper| {
        // Every count is made holding `loopers` (`count_window`), so no
        // window is counted between this reading and the decision.
        let loopers = shared.loopers.lock().unwrap_or_else(|e| e.into_inner());
        if shared.opened.load(Ordering::Acquire) != at || !is_empty(shared) {
            return;
        }
        shared.quitting.store(true, Ordering::Release);
        looper.quit();
        drop(loopers);
    });
}

/// The first refusal restores the residency that Quit suspended.
/// Other windows may still be saving or waiting for an answer.
pub(crate) fn close_refused() {
    if let Some(shared) = shared()
        && shared.was_resident.swap(false, Ordering::AcqRel)
    {
        shared.resident.store(true, Ordering::Release);
        if cfg!(debug_assertions) {
            tracing::warn!("{}: a window declined Quit. The app stays resident.", shared.app_id);
        }
    }
}

/// How many windows the program has: those open, those on their way
/// ([`open_window`] counts from the call) and those it expects
/// ([`expect_window`]).
pub fn window_count() -> usize {
    shared().map(|s| s.windows.load(Ordering::Acquire)).unwrap_or(0)
}

/// Ends the program: every looper finishes what it's taking and stops.
/// From any thread.
pub fn quit() {
    let Some(shared) = shared() else { return };
    if shared.quitting.swap(true, Ordering::AcqRel) {
        return;
    }
    shared.main.quit();
}

/// Has `f` run on every window the program has, each on its looper, one
/// being drawn offscreen too (a look changed, a picture come: it is drawn
/// as it says). From any thread.
pub fn all_windows(f: impl Fn(&mut WindowCx) + Send + Sync + 'static) {
    let Some(shared) = shared() else { return };
    let f = std::sync::Arc::new(f);
    for looper in shared.loopers.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        let f = f.clone();
        looper.post(move |looper| crate::window::each(looper, false, |cx| f(cx)));
    }
}

/// Asks every window the program has for something, each on its
/// looper, and waits for them all (those that answer within `wait`:
/// a window whose looper is busy is left out). A view being drawn
/// offscreen is no window of the program's here: nobody sees it.
/// For a worker or a service's thread, never a looper: it blocks.
pub fn ask_windows<T: Send + 'static>(wait: std::time::Duration, f: impl Fn(&mut WindowCx) -> Option<T> + Send + Sync + 'static) -> Vec<T> {
    window_answers(wait, f).0
}

/// Like [`ask_windows`], but returns `None` if any window looper is
/// still busy at the deadline. A window that closes or returns `None`
/// leaves no entry in a complete answer.
pub fn ask_windows_complete<T: Send + 'static>(wait: std::time::Duration, f: impl Fn(&mut WindowCx) -> Option<T> + Send + Sync + 'static) -> Option<Vec<T>> {
    let (answers, complete) = window_answers(wait, f);
    complete.then_some(answers)
}

fn window_answers<T: Send + 'static>(wait: std::time::Duration, f: impl Fn(&mut WindowCx) -> Option<T> + Send + Sync + 'static) -> (Vec<T>, bool) {
    collect_answers(wait, move |cx, reply| {
        if let Some(answer) = f(cx) {
            let _ = reply.send(answer);
        }
    })
}

/// Like [`ask_windows`], but a window can send its answer after a
/// pending draw. A window that closes drops its sender.
pub fn ask_windows_with<T: Send + 'static>(wait: std::time::Duration, f: impl Fn(&mut WindowCx, std::sync::mpsc::Sender<T>) + Send + Sync + 'static) -> Vec<T> {
    collect_answers(wait, f).0
}

fn collect_answers<T: Send + 'static>(wait: std::time::Duration, f: impl Fn(&mut WindowCx, std::sync::mpsc::Sender<T>) + Send + Sync + 'static) -> (Vec<T>, bool) {
    use std::sync::mpsc::RecvTimeoutError;

    let Some(shared) = shared() else { return (Vec::new(), true) };
    debug_assert!(!Looper::on_looper_thread(), "a looper must not wait on the others");
    let f = std::sync::Arc::new(f);
    let (tx, rx) = std::sync::mpsc::channel();
    let loopers: Vec<LooperHandle> = shared.loopers.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|l| !l.is_gone()).cloned().collect();
    for looper in loopers {
        let (f, tx) = (f.clone(), tx.clone());
        looper.post(move |looper| crate::window::each(looper, true, |cx| f(cx, tx.clone())));
    }
    drop(tx);
    let deadline = std::time::Instant::now() + wait;
    let mut all = Vec::new();
    // Each looper holds a sender until it has visited all its windows.
    // A deferred reply keeps its own sender until it finishes or closes.
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok(answer) => all.push(answer),
            Err(RecvTimeoutError::Disconnected) => return (all, true),
            Err(RecvTimeoutError::Timeout) => return (all, false),
        }
    }
}

/// Order a subsequent window query after pointer events the compositor has sent.
/// For the lint and tests. A worker can wait here, but a window looper cannot.
pub fn wait_for_display_input(guard: std::time::Duration) -> bool {
    wait_for_display(None, guard)
}

/// Confirm that a window's latest commit has reached the compositor before a test captures it.
pub fn wait_for_window_picture(id: WindowId, guard: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + guard;
    picture_after_flush(move |cx| cx.window_id() == id, guard).is_some_and(|picture| wait_for_display(Some(picture), deadline.saturating_duration_since(std::time::Instant::now())))
}

/// The layout lint knows the window by the surface app_server gave it.
/// Check that it still owns that surface after drawing.
pub fn wait_for_surface_picture(surface: u32, window_guard: std::time::Duration, display_guard: std::time::Duration) -> bool {
    picture_after_flush(move |cx| cx.surface_id() == Some(surface), window_guard).is_some_and(|picture| wait_for_display(Some(picture), display_guard))
}

fn picture_after_flush(matches: impl Fn(&WindowCx) -> bool + Copy + Send + Sync + 'static, guard: std::time::Duration) -> Option<(WindowId, u64)> {
    ask_windows_with(guard, move |cx, reply| {
        if matches(cx) {
            cx.flush_then(move |cx| {
                if !matches(cx) || cx.commit_is_held() {
                    return;
                }
                // A flush can leave work for the next frame. Only a settled
                // window can confirm that an input changed nothing.
                let core = &cx.core;
                if !core.needs_commit && core.dirty_views.is_empty() && core.paint_queue.is_empty() && core.at_frame.is_empty() {
                    let _ = reply.send((cx.window_id(), core.answered));
                }
            });
        }
    })
    .into_iter()
    .next()
}

fn wait_for_display(picture: Option<(WindowId, u64)>, guard: std::time::Duration) -> bool {
    debug_assert!(!Looper::on_looper_thread());
    let (reply, answer) = std::sync::mpsc::channel();
    crate::display::display().post(move |on| {
        if picture.is_some_and(|(id, answered)| !on.stage(id).is_some_and(|stage| stage.picture_ready(answered))) {
            return;
        }
        if let Some(client) = on.client.wayland() {
            client.after_input(reply);
        } else {
            let _ = reply.send(());
        }
    });
    answer.recv_timeout(guard).is_ok()
}

/// A window's frames since they were last asked for, and what draws
/// them.
pub struct WindowFrames {
    pub id: WindowId,
    pub stats: crate::FrameStats,
    pub gpu: Option<crate::GpuSpecs>,
}

/// Every window's frames since last asked (`{"frames":true}`): from the
/// display thread, which draws them. Waits for it: not for a looper.
pub fn take_frame_stats() -> Vec<WindowFrames> {
    display()
        .ask(|on| on.stages.values().map(|stage| WindowFrames { id: stage.id(), stats: stage.take_frame_stats(), gpu: stage.with_window(|w| w.gpu_specs()).flatten() }).collect())
        .unwrap_or_default()
}

/// The program's text system (its fonts, shaping and glyphs), for what
/// measures text with no window to hand.
pub fn text_system() -> std::sync::Arc<crate::TextSystem> {
    display().text_system.clone()
}

/// Every window draws everything again (the look changed).
pub fn refresh_all_windows() {
    all_windows(|cx| cx.refresh());
}

/// Whether the program stays running with no windows ([`stay_resident`]).
pub fn is_resident() -> bool {
    shared().is_some_and(|shared| shared.resident.load(Ordering::Acquire))
}

/// Keeps the program running with no windows (a service; something that
/// opens windows when it's asked to).
pub fn stay_resident() {
    if let Some(shared) = shared() {
        shared.resident.store(true, Ordering::Release);
    }
}

/// Quits once no window is left, resident or not, and asks every window
/// it shows to close as its close box does (`View::close_requested`): an
/// application told to quit from outside (Deskbar's Quit) that has
/// nothing of its own to say first. A window that stays open (unsaved
/// work, the person said no) keeps the program running, resident again
/// if it was: the person chose to keep it, so closing that window later
/// doesn't end a program that runs on with none. From any thread.
pub fn close_all_and_quit() {
    let Some(shared) = shared() else { return };
    let was = shared.resident.swap(false, Ordering::AcqRel);
    shared.was_resident.fetch_or(was, Ordering::AcqRel);
    // Read the window count while holding `loopers` so `open_window`
    // updates the count and the looper list together: any window it
    // counted here already has its looper in the list and receives
    // `request_close` once built. (A window the program expects is
    // counted with no looper, and nothing is asked of it:
    // `ExpectedWindow`.)
    let loopers = shared.loopers.lock().unwrap_or_else(|e| e.into_inner());
    if shared.windows.load(Ordering::Acquire) == 0 {
        drop(loopers);
        quit();
        return;
    }
    for looper in loopers.iter() {
        looper.post(|looper| crate::window::each(looper, true, |cx| cx.request_close()));
    }
}

/// Who answers Deskbar's Close All, on the app's looper.
struct CloseAllHandler(std::rc::Rc<std::cell::RefCell<dyn FnMut(&mut AppCx, Vec<WindowId>)>>);

/// Has `f` run on the app's looper when Deskbar's Close All (on the app's
/// row, or on a workspace) asks to close several of the app's windows as
/// one act: `f` is given every window of the act that is still open, at
/// once, in the order the act named them. The app decides what to do with
/// them. It can ask the person once about the ones with unsaved changes
/// and, when the person cancels, keep every one of them open. Without `f`,
/// each window is asked to close as its close box asks it
/// ([`request_close_windows`]).
///
/// A close of one window (its close box, its Close) never comes here, and
/// separate closes are never put together however near in time they
/// come. A workspace's Close All can hold several apps' windows: each app
/// is given its own, and answers for them alone.
pub fn on_close_all_requested(app: &mut AppCx, f: impl FnMut(&mut AppCx, Vec<WindowId>) + 'static) {
    app.looper.set_state(CloseAllHandler(std::rc::Rc::new(std::cell::RefCell::new(f))));
}

/// Who answers the session's end, on the app's looper.
struct SessionEndHandler(std::rc::Rc<std::cell::RefCell<dyn FnMut(&mut AppCx, crate::SessionEndEvent)>>);

/// Has `f` run on the app's looper when Log Out, Restart or Shut Down
/// asks the program before the session ends, and when that act stops.
/// `f` answers [`crate::SessionEndEvent::Ending`] with the act's
/// [`crate::SessionEnding`]: `asking` while it shows the person a
/// question, then `agree` or `refuse`. It keeps every window open either
/// way: once every program agrees, the session ends them all.
///
/// Without `f`, the program agrees at once. A program that takes 10
/// seconds to answer is named on the session's notice as not answering,
/// with a button that ends it.
pub fn on_session_ending(app: &mut AppCx, f: impl FnMut(&mut AppCx, crate::SessionEndEvent) + 'static) {
    app.looper.set_state(SessionEndHandler(std::rc::Rc::new(std::cell::RefCell::new(f))));
}

/// Asks each of the program's windows in `ids` to close as its tab's
/// close box does: its own view is asked first (`View::close_requested`),
/// and one that says no stays open. Deskbar's Close All does this when the
/// app has no handler of its own ([`on_close_all_requested`]). From any
/// thread.
pub fn request_close_windows(ids: &[WindowId]) {
    let Some(shared) = shared() else { return };
    let ids: std::sync::Arc<[WindowId]> = ids.into();
    for looper in shared.loopers.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        let ids = ids.clone();
        looper.post(move |looper| {
            crate::window::each(looper, true, |cx| {
                if ids.contains(&cx.window_id()) {
                    cx.request_close();
                }
            })
        });
    }
}

/// How a new window should be, as the display thread takes it. (Olo's
/// kit has its own options over this: `olo_kit::WindowOptions`.)
#[derive(Clone, Debug)]
pub struct WindowSpec {
    pub title: SharedString,
    /// Its content's size, in points (what frames it is app_server's).
    pub size: (f32, f32),
    pub min_size: Option<(f32, f32)>,
    pub max_size: Option<(f32, f32)>,
    pub kind: WindowKind,
    pub layer_shell: Option<crate::LayerShellOptions>,
    pub dialog: Option<crate::Dialog>,
    /// The xdg-toplevel-tag words app_server reads (`floating`…).
    pub toplevel_tag: Option<String>,
    pub foreign_parent: Option<String>,
    /// Arrival number of the display to cover, from [`display_arrivals`].
    pub session_lock_output: Option<u64>,
    pub background: WindowBackgroundAppearance,
    pub fullscreen: bool,
    /// The display it opens full screen on, by name ([`display_names`]):
    /// a talk's slides on the projector. One that isn't there is passed
    /// over, as None: the display the person is at.
    pub fullscreen_on: Option<String>,
    /// The person can size it.
    pub resizable: bool,
    /// It takes the keyboard as it opens.
    pub focus: bool,
    /// Its place in a group of windows raised as one act
    /// ([`crate::RaiseGroup`]): at every place it opens behind, without
    /// the keyboard, and the act gives the keyboard to the window at its
    /// first place as it comes up.
    pub raise_group: Option<crate::RaisePlace>,
    /// It names no parent, not even the window with the keyboard.
    pub no_parent: bool,
    /// It closes when the window it names as its parent then closes (the
    /// display thread knows which: `OnDisplay::follows`), its surface
    /// taken away in the same display-thread task as the parent's, right
    /// after it, and can be
    /// given another (`RaiseGroup::add_chain_over`). Opened over a window
    /// (`WindowCx::open_window_here`), it doesn't belong to that window;
    /// opened over one that has gone, it names none. Opened on its own,
    /// it names the window with the keyboard, if one of the program's.
    pub closes_with_parent: bool,
}

impl WindowSpec {
    pub fn new(title: impl Into<SharedString>, width: f32, height: f32) -> Self {
        WindowSpec {
            title: title.into(),
            size: (width, height),
            min_size: None,
            max_size: None,
            kind: WindowKind::Normal,
            layer_shell: None,
            dialog: None,
            toplevel_tag: None,
            foreign_parent: None,
            session_lock_output: None,
            background: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            fullscreen_on: None,
            resizable: true,
            focus: true,
            raise_group: None,
            no_parent: false,
            closes_with_parent: false,
        }
    }

    pub fn min_size(mut self, width: f32, height: f32) -> Self {
        self.min_size = Some((width, height));
        self
    }

    pub fn max_size(mut self, width: f32, height: f32) -> Self {
        self.max_size = Some((width, height));
        self
    }

    pub(crate) fn params(&self) -> WindowParams {
        let to_size = |(w, h): (f32, f32)| size(px(w), px(h));
        WindowParams {
            bounds: Bounds { origin: point(px(0.), px(0.)), size: to_size(self.size) },
            titlebar: Some(crate::TitlebarOptions { title: Some(self.title.clone()), appears_transparent: false, traffic_light_position: None }),
            kind: self.kind.clone(),
            is_resizable: self.resizable,
            toplevel_tag: self.toplevel_tag.clone(),
            app_id: Some(app_id().to_owned()).filter(|id| !id.is_empty()),
            layer_shell: self.layer_shell.clone(),
            dialog: self.dialog,
            fullscreen: self.fullscreen,
            fullscreen_on: self.fullscreen_on.clone(),
            foreign_parent: self.foreign_parent.clone(),
            opener: None,
            independent: false,
            session_lock_output: self.session_lock_output,
            background: self.background,
            decorations: WindowDecorations::Server,
            window_min_size: self.min_size.map(to_size),
            window_max_size: self.max_size.map(to_size),
            raise_group: self.raise_group.clone(),
            no_parent: self.no_parent,
            closes_with_parent: self.closes_with_parent,
        }
    }
}

/// A window opened by the program, as any thread may know it: somewhere
/// to send its own view messages.
pub struct WindowHandle<V> {
    id: WindowId,
    looper: LooperHandle,
    target: Option<crate::tree::ViewId>,
    _view: PhantomData<fn() -> V>,
}

impl<V> Clone for WindowHandle<V> {
    fn clone(&self) -> Self {
        WindowHandle { id: self.id, looper: self.looper.clone(), target: self.target, _view: PhantomData }
    }
}

impl<V: View> WindowHandle<V> {
    pub fn id(&self) -> WindowId {
        self.id
    }

    /// Run `f` on the addressed view while it still belongs to the window.
    pub fn update(&self, f: impl FnOnce(&mut V, &mut Cx<V>) + Send + 'static) {
        let (id, target) = (self.id, self.target);
        self.looper.post(move |looper| {
            with_window(looper, id, |cx| {
                if let Some(view) = target.or(cx.core.main_view).or(cx.core.root_view) {
                    cx.update_view(view, f);
                }
            });
        });
    }

    /// A messenger to the same view as [`Self::update`].
    pub fn messenger(&self) -> Messenger<V::Message>
    where
        V::Message: Send,
    {
        let (id, target) = (self.id, self.target);
        Messenger::new(self.looper.clone(), move |looper, message| {
            with_window(looper, id, |cx| {
                if let Some(view) = target.or(cx.core.main_view).or(cx.core.root_view) {
                    cx.update_view::<V, _>(view, |v, cx| v.message(message, cx));
                }
            });
        })
    }

    /// Does something with the window on its looper.
    pub fn with(&self, f: impl FnOnce(&mut WindowCx) + Send + 'static) {
        let id = self.id;
        self.looper.post(move |looper| {
            with_window(looper, id, f);
        });
    }

    pub fn close(&self) {
        self.with(|cx| cx.close_window());
    }

    /// Whether its looper still runs.
    pub fn is_open(&self) -> bool {
        !self.looper.is_gone()
    }

    /// The same window, its own view taken to be a `T` (what
    /// `WindowCx::set_main_view` named: a window whose first view is a
    /// frame round the view the program knows it by).
    pub fn retyped<T: View>(self) -> WindowHandle<T> {
        WindowHandle::on(self.id, self.looper)
    }

    /// The looper the window is on.
    pub fn looper(&self) -> &LooperHandle {
        &self.looper
    }

    /// Window `id` on `looper`.
    pub(crate) fn on(id: WindowId, looper: LooperHandle) -> WindowHandle<V> {
        WindowHandle { id, looper, target: None, _view: PhantomData }
    }

    pub(crate) fn for_view(id: WindowId, looper: LooperHandle, view: crate::tree::ViewId) -> Self {
        WindowHandle { id, looper, target: Some(view), _view: PhantomData }
    }
}

/// The program, as its own looper's code is handed it.
pub struct AppCx<'a> {
    pub(crate) looper: &'a mut Looper,
}

impl<'a> AppCx<'a> {
    /// The program, on its own looper (from a message taken there).
    pub fn on(looper: &'a mut Looper) -> AppCx<'a> {
        AppCx { looper }
    }
}

impl AppCx<'_> {
    /// Opens a window on a looper of its own, around the view `build`
    /// makes there. Returns at once: the window is opened by its looper.
    pub fn open_window<V: View>(&mut self, options: WindowSpec, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
        open_window(options, build)
    }

    /// The app's looper.
    pub fn looper(&mut self) -> &mut Looper {
        self.looper
    }

    pub fn quit(&mut self) {
        quit()
    }
}

/// A window's thread's realtime priority, while its program has the
/// keyboard (below app_server's, 10, and its input thread's, 12).
pub const WINDOW_RT_PRIORITY: u32 = 8;
/// The display thread's.
pub const DISPLAY_RT_PRIORITY: u32 = 9;

/// Opens a window on a looper of its own (see [`AppCx::open_window`]).
/// From any thread of a running program.
pub fn open_window<V: View>(options: WindowSpec, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    open_on_looper(None, options, build)
}

/// Open a dialog on its own looper over a particular window. If the
/// parent has closed, the dialog opens on its own unless it closes with
/// its parent, in which case it never opens.
pub fn open_window_over<V: View>(parent: WindowId, options: WindowSpec, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    open_on_looper(Some(parent), options, build)
}

fn open_on_looper<V: View>(parent: Option<WindowId>, options: WindowSpec, build: impl FnOnce(&mut Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    let id = display().next_window_id();
    // (BeOS named a window's thread "w>" and its title.)
    let name = format!("w>{}", options.title);
    // Hold `loopers` across both counting the window and registering its
    // looper so `close_all_and_quit` sees both or neither, ensuring every
    // counted window can be asked to close. The lock is held only while
    // the looper thread starts and returns its handle; the display
    // surface is created later on that thread.
    let mut loopers = shared().map(|shared| shared.loopers.lock().unwrap_or_else(|e| e.into_inner()));
    let asked = Asked::new(loopers.as_ref());
    let looper = Looper::spawn(name, move |looper| {
        // Its frames' work is done here: on a fast core.
        crate::util_floor();
        // ...and realtime while it has the keyboard (app_server makes it
        // so, `realtime::focus`, guarded here: never put back for
        // running long; its program ended only stuck, 30 s).
        crate::guard_ui_thread(WINDOW_RT_PRIORITY);
        let title = options.title.clone();
        let mut params = options.params();
        if let Some(parent) = parent
            && !params.no_parent
            && params.foreign_parent.is_none()
        {
            params.opener = Some(parent);
            params.independent = true;
            if params.kind == WindowKind::Normal && params.dialog.is_none() {
                params.kind = WindowKind::Floating;
            }
        }
        // (A window that can't be opened gives its count back: `Asked`.)
        if let Err(e) = crate::window::open(looper, id, params, title, build, Some(asked)) {
            if !e.is::<crate::display::ParentClosed>() {
                tracing::error!("a window couldn't be opened: {e:#}");
            }
            looper.quit();
            return;
        }
        // The looper is the window's: it ends when its last window has.
        looper.on_idle(|looper| {
            if crate::window::count(looper) == 0 {
                looper.quit();
            }
        });
    });
    if let Some(loopers) = loopers.as_mut() {
        loopers.retain(|l| !l.is_gone());
        loopers.push(looper.clone());
    }
    drop(loopers);
    WindowHandle::on(id, looper)
}

/// Runs the program: `build` opens its windows; this returns when the
/// program quits (its last window closed, unless it's
/// [`stay_resident`]).
#[cfg(target_os = "macos")]
pub fn run(app_id: &str, build: impl FnOnce(&mut AppCx) + Send + 'static) {
    let app_id = app_id.to_owned();
    crate::platform::run_on_main_thread(move || run_inner(&app_id, build));
}

#[cfg(not(target_os = "macos"))]
pub fn run(app_id: &str, build: impl FnOnce(&mut AppCx)) {
    run_inner(app_id, build);
}

fn run_inner(app_id: &str, build: impl FnOnce(&mut AppCx)) {
    crate::display::runs_an_app();
    let mut looper = Looper::new("app");
    let state = Shared {
        app_id: app_id.to_owned(),
        main: looper.handle(),
        windows: AtomicUsize::new(0),
        opened: AtomicU64::new(0),
        checking: AtomicU64::new(0),
        resident: AtomicBool::new(false),
        was_resident: AtomicBool::new(false),
        quitting: AtomicBool::new(false),
        loopers: Mutex::new(Vec::new()),
    };
    if SHARED.set(state).is_err() {
        panic!("a program runs once");
    }
    let display = crate::display::app_display();
    let handle = looper.handle();
    display.set_events(Some(Messenger::new(handle, |_looper, event: DisplayEvent| match event {
        DisplayEvent::CompositorLost => {
            // (Every program agreed to end the session, and app_server
            // said so before it went: nothing to reconnect to.)
            if crate::session_ended() {
                tracing::info!("the session has ended: ending with it");
                return quit();
            }
            let lost = LOST.lock().unwrap_or_else(|e| e.into_inner()).clone();
            match lost {
                Some(lost) => lost(),
                None => {
                    tracing::warn!("the display is gone");
                    quit();
                }
            }
        }
        // What may be pasted changed: every window's own view says what
        // it shows again (its menus' Paste).
        DisplayEvent::ClipboardChanged => all_windows(|cx| cx.invalidate_main_view()),
        DisplayEvent::DisplaysChanged => {
            let hooks: Vec<Hook> = DISPLAYS_CHANGED.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for hook in hooks {
                hook();
            }
            all_windows(|cx| cx.displays_changed());
        }
        // (Shortcuts are on other keys: every window says them again.)
        DisplayEvent::KeyboardLayoutChanged => crate::refresh_all_windows(),
        DisplayEvent::SessionLock(event) => {
            let handler = _looper.state::<LockHandler>().map(|h| h.0.clone());
            if let Some(handler) = handler {
                (handler.borrow_mut())(event, &mut AppCx { looper: _looper });
            }
        }
        DisplayEvent::CloseAll(ids) => {
            let handler = _looper.state::<CloseAllHandler>().map(|h| h.0.clone());
            match handler {
                Some(handler) => (handler.borrow_mut())(&mut AppCx { looper: _looper }, ids),
                None => request_close_windows(&ids),
            }
        }
        DisplayEvent::SessionEnd(event) => {
            let handler = _looper.state::<SessionEndHandler>().map(|h| h.0.clone());
            match (handler, event) {
                (Some(handler), event) => (handler.borrow_mut())(&mut AppCx { looper: _looper }, event),
                // (A program with nothing of its own to ask agrees at once.)
                (None, crate::SessionEndEvent::Ending { serial, why }) => crate::SessionEnding::new(serial, why).agree(),
                (None, crate::SessionEndEvent::Cancelled { .. }) => {}
            }
        }
    })));
    build(&mut AppCx { looper: &mut looper });
    looper.run();
    // Every window's looper ends, then the display thread.
    if let Some(shared) = shared() {
        for looper in shared.loopers.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            looper.quit();
        }
    }
    // (From here the program holds up no log out: nothing is left in it to
    // ask the person about.)
    display.quit();
    // The program's looper has ended (its windows couldn't have refused
    // to close: then it kept running): what is listed for it is withdrawn
    // before any wait to linger for the clipboard.
    for f in LOOPER_EXITED.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        f();
    }
    // The windows go while the display thread still turns (a window's
    // going is finished by a task of its, and sent as it next flushes),
    // then it stops, and is waited for: a program that carries on with
    // no windows (holding the clipboard after a screenshot) has none on
    // the screen. (Upstream's went as the app was dropped; here the
    // region picker's overlays stayed over the screen until the
    // clipboard changed.)
    display.post(|on| on.close_all());
    // With what it copied still on the clipboard it runs on, windowless
    // and asleep, until that's gone (something else copied, or taken
    // off): what was copied can be pasted after the program quit, as it
    // could while it ran.
    let (said, lingers) = std::sync::mpsc::channel();
    display.post(move |_| {
        crate::display::display().post(move |_| {
            crate::display::display().post(move |on| {
                let _ = said.send(on.stop_or_linger());
            })
        })
    });
    // The clipboard reply can arrive while Quit would be waiting for
    // the display to stop. Listen for it through both waits, keeping
    // the same deadline if the display hangs.
    let limit = quit_limit();
    let budget = limit.saturating_mul(2);
    let start = std::time::Instant::now();
    if lingers.recv_timeout(budget).unwrap_or(false) {
        let hook = BEFORE_LINGERING.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(hook) = hook {
            hook();
        }
        TEST_LINGERING.store(true, Ordering::Release);
        display.wait_until_ended(None);
    } else {
        display.wait_until_ended(Some(limit.min(budget.saturating_sub(start.elapsed()))));
    }
}

/// How long a program that quits waits for app_server at each step: one
/// that hangs keeps no program.
pub(crate) fn quit_limit() -> std::time::Duration {
    std::time::Duration::from_millis(QUIT_LIMIT_MS.load(Ordering::Relaxed))
}

static QUIT_LIMIT_MS: AtomicU64 = AtomicU64::new(2000);

/// For tests only: another limit, so that what a program does as it quits
/// can be tested on a computer too busy to answer it in 2 seconds.
#[doc(hidden)]
pub fn quit_limit_for_tests(limit: std::time::Duration) {
    QUIT_LIMIT_MS.store(limit.as_millis() as u64, Ordering::Relaxed);
}

/// What to do once the program has quit, if it then runs on for what it
/// copied (no windows, nothing of it running but the clipboard's
/// answers): what it would do as it ends (let go of the name it takes
/// launches by, write what it keeps).
static BEFORE_LINGERING: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

/// Has `f` run when the program has quit but runs on for what it copied
/// (`run` returns only once that's gone).
pub fn before_lingering(f: impl FnOnce() + Send + 'static) {
    *BEFORE_LINGERING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

/// What to do as soon as the program's looper has ended, whether it
/// lingers for the clipboard after or not (an app's roster announcement
/// goes then, so it is not listed while nothing answers it).
static LOOPER_EXITED: Mutex<Vec<Box<dyn FnOnce() + Send>>> = Mutex::new(Vec::new());

/// Has `f` run when the program's looper exits (not when a window
/// refused to close: then it still runs).
pub fn on_looper_exit(f: impl FnOnce() + Send + 'static) {
    LOOPER_EXITED.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(f));
}

/// For the kit's tests only: a headless app runs on as if it held the
/// clipboard after its looper exited (`stop_or_linger`), so the wait
/// before `run` returns can be tested.
#[doc(hidden)]
pub fn linger_for_tests() {
    TEST_LINGER.store(true, Ordering::Release);
}

/// For the kit's tests only: ends a test's lingering run.
#[doc(hidden)]
pub fn end_linger_for_tests() {
    display().post(|on| on.stop());
}

/// For the kit's tests only: whether a test's forced linger has begun.
#[doc(hidden)]
pub fn lingering_for_tests() -> bool {
    TEST_LINGERING.load(Ordering::Acquire)
}

static TEST_LINGER: AtomicBool = AtomicBool::new(false);
static TEST_LINGERING: AtomicBool = AtomicBool::new(false);

pub(crate) fn test_linger() -> bool {
    TEST_LINGER.load(Ordering::Acquire)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(all(test, target_os = "linux"))]
mod quit_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn in_own_process() -> bool {
        // Each app gets one display for the lifetime of its process.
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_DISPLAY_QUIT", test, args: &["--exact", test] };
        if invocation.is_child() {
            return true;
        }
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut child = invocation
            .prepare(std::process::Command::new(std::env::current_exe().unwrap()).env_clear())
            .env("OLO_HEADLESS", "1")
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("TMPDIR", dir.path())
            .spawn()
            .unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(10)).success());
        false
    }

    #[test]
    fn a_disconnect_during_restore_keeps_each_open_draft() {
        use crate::IntoElement as _;
        use std::sync::mpsc;

        if !in_own_process() {
            return;
        }
        struct Draft(&'static str);
        impl View for Draft {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> crate::Element {
                assert_eq!(self.0, "already open", "the display is gone");
                crate::div().into_element()
            }

            fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
                Some(self.0.to_owned())
            }
        }

        let (send, saved) = mpsc::channel();
        run("olo.test-drafts", move |_| {
            on_compositor_lost(move || {
                let send = send.clone();
                std::thread::spawn(move || {
                    let replies = ask_windows_complete(Duration::from_secs(2), |cx| cx.save_state());
                    send.send(replies).unwrap();
                    quit();
                });
            });
            let open = |text: &'static str| open_window(WindowSpec::new("Untitled", 240., 160.), move |_| Draft(text));
            let first = open("already open");
            let (ready, built) = mpsc::channel();
            first.with(move |_| ready.send(()).unwrap());
            built.recv_timeout(Duration::from_secs(2)).unwrap();

            // Lose the display after the first document opens. The app
            // can only take the notice once it finishes requesting windows.
            display().post(|on| {
                on.client.with_common(|common| common.callbacks.compositor_lost.take().unwrap()());
                on.stop();
            });
            display().wait_until_ended(Some(Duration::from_secs(2)));
            let _second = open("second draft");
            let _third = open("third draft");
            let discarded = open("closed");
            discarded.close();
        });
        let mut drafts = saved.try_recv().unwrap().unwrap();
        drafts.sort();
        assert_eq!(drafts, ["already open", "second draft", "third draft"]);
    }

    #[test]
    fn quit_waits_for_the_display_client_to_release_its_driver() {
        if !in_own_process() {
            return;
        }
        use std::sync::mpsc;

        // A driver can take longer to unload than the compositor gets
        // to answer. The process must still be running when it finishes.
        struct Driver(mpsc::Receiver<()>, mpsc::Sender<bool>);
        impl Drop for Driver {
            fn drop(&mut self) {
                let returned = self.0.recv_timeout(Duration::from_millis(500)).is_ok();
                self.1.send(returned).unwrap();
            }
        }

        let (returned, after_run) = mpsc::channel();
        let (result, released) = mpsc::channel();
        quit_limit_for_tests(Duration::from_millis(50));
        run("olo.slow-display-drop", move |app| {
            // A platform callback belongs to the display client and goes
            // with it, just as the GPU context does on Wayland.
            display().post(move |on| {
                let driver = Driver(after_run, result);
                on.client.with_common(|common| {
                    common.callbacks.keyboard_layout_change = Some(Box::new(move || {
                        let _ = &driver;
                    }));
                });
            });
            app.quit();
        });
        let _ = returned.send(());
        assert_eq!(released.recv_timeout(Duration::from_secs(3)), Ok(false), "run returned while the display was still unloading its driver");
    }

    #[test]
    fn quit_honours_a_late_clipboard_handoff() {
        if !in_own_process() {
            return;
        }
        quit_limit_for_tests(Duration::from_secs(1));
        linger_for_tests();
        before_lingering(end_linger_for_tests);
        on_looper_exit(|| {
            // Hold the display past the first quit timeout but let it
            // answer before the application gives up waiting for exit.
            display().post(|_| std::thread::sleep(Duration::from_millis(1250)));
        });
        run("olo.late-clipboard", |app| app.quit());
        assert!(lingering_for_tests(), "Quit lost the display's clipboard handoff");
    }

    fn after_quit_without_workers<T>(test: impl FnOnce() -> T) -> Option<T> {
        if !in_own_process() {
            return None;
        }
        run("olo.late-clipboard", |app| app.quit());
        assert_eq!(olo_app::pool::threads(), 0);

        // SAFETY: only the supervised child changes its own soft limit.
        // Root is exempt, but can still check ordering and reentry.
        let mut was = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut was) }, 0);
        let set = |limit: &libc::rlimit| assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, limit) }, 0);
        set(&libc::rlimit { rlim_cur: 0, ..was });
        let result = test();
        set(&was);
        Some(result)
    }

    #[test]
    fn after_quit_clipboard_replies_arrive_even_if_no_worker_can_start() {
        use crate::{ClipboardItem, clipboard};

        let Some(replies) = after_quit_without_workers(|| {
            let caller = std::thread::current().id();
            let (tx, rx) = std::sync::mpsc::channel();
            clipboard::write_then(ClipboardItem::new_string("first".into()), move |taken| {
                assert_ne!(std::thread::current().id(), caller);
                tx.send(if taken { "taken" } else { "refused" }).unwrap();
                let copy = tx.clone();
                clipboard::write_then(ClipboardItem::new_string("again".into()), move |taken| {
                    copy.send(if taken { "taken again" } else { "refused again" }).unwrap();
                });
                let paste = tx.clone();
                clipboard::paste_item(move |item| paste.send(if item.is_some() { "pasted" } else { "nothing to paste" }).unwrap());
                tx.send("asked").unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            (0..4).map(|_| rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))).collect::<Result<Vec<_>, _>>()
        }) else {
            return;
        };
        assert_eq!(replies.expect("a clipboard reply was lost after Quit"), ["refused", "asked", "refused again", "nothing to paste"]);
    }

    #[test]
    fn a_clipboard_reply_survives_the_last_looper_and_a_panicking_recipient() {
        let Some(answer) = after_quit_without_workers(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut last = Looper::new("last window");
            last.handle().post(move |looper| {
                crate::clipboard::paste_item(|_| panic!("the first recipient failed"));
                crate::clipboard::paste_item(move |item| tx.send(item.is_none()).unwrap());
                // Quit before the pool can retry on this looper.
                looper.quit();
            });
            last.run();
            rx.recv_timeout(Duration::from_secs(2))
        }) else {
            return;
        };
        assert!(answer.expect("the second paste never got an answer"));
    }
}

/// The size a window is given when nothing says.
pub fn default_window_size() -> Size<Pixels> {
    crate::DEFAULT_WINDOW_SIZE
}
