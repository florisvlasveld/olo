//! olo-portal: Olo's xdg-desktop-portal backend (screen sharing first).
//! It serves `org.freedesktop.impl.portal.desktop.olo` on the session bus
//! (`portal.rs`), asks the person what to share in a dialog of Olo's
//! kit (`picker.rs`), and shares screens as PipeWire streams
//! (`stream.rs`) of frames app_server draws into its buffers
//! (`capture.rs`).
//!
//! ```text
//! olo-portal --service            the session's backend (started by olo-session)
//! olo-portal --activated          what D-Bus starts while the session's
//!                                 backend isn't there yet: waits for it
//! olo-portal --bus ADDRESS        serve on another D-Bus (a test's own)
//! olo-portal capture-test OUT.png [OUTPUT]   write a frame of an output
//! olo-portal stream-test [OUTPUT|-] [SECONDS] share one as a PipeWire
//!                                 video source for that long
//! olo-portal share-test OUT.png [--once|--restore] [--bus ADDRESS] [--hold SECS] [--types 1|2|3] [--cursor hidden|embedded|metadata] [--dmabuf|--linear]
//!                                 ask xdg-desktop-portal for a screen (1), a
//!                                 window (2) or either, as an app does (the
//!                                 pointer apart where offered, as Chrome
//!                                 asks, unless --cursor), write the first
//!                                 frame that comes, and keep sharing that
//!                                 long (taking dmabufs, as Chrome does)
//! olo-portal read-test NODE OUT.png [--hold SECS] [--dmabuf|--linear]
//!                                 read a PipeWire node's frames, as an
//!                                 app does
//! olo-portal cursor-test NODE [SECONDS]  read a node's cursor metadata
//!                                 (`stream-test - SECS --cursor metadata`)
//! olo-portal --stop SESSION       end a share (Deskbar's Stop Sharing)
//! ```

use olo_kit::{
    WindowHandle,
    file_panel::{self, FilePanel, PanelResult},
    instance,
};

mod access;
mod account;
mod background;
use olo_capture as capture;
mod chooser;
mod client;
mod dialog;
mod email;
mod files;
mod inhibit;
mod notification;
mod picker;
mod portal;
mod print;
mod remote;
mod session;
#[cfg(test)]
mod session_tests;
mod settings;
mod shortcuts;
mod shot;
mod stream;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;
mod ui;
mod wallpaper;

const APP_ID: &str = "olo.portal";

/// The kit gives the next portal one state, before it connects to
/// app_server. Earlier versions left only the wake locks.
#[derive(serde::Serialize, serde::Deserialize)]
struct Left<W, S> {
    wake_locks: W,
    #[serde(default)]
    shortcuts: S,
}

#[derive(Clone, Default)]
struct Grants {
    holds: inhibit::Holds,
    shortcuts: shortcuts::Sessions,
}

impl Grants {
    fn hand_over(&self, within: std::time::Duration) -> Option<String> {
        let started = std::time::Instant::now();
        let holds = self.holds.hand_over(within);
        let (shortcuts, sending) = self.shortcuts.hand_over();
        let state = serde_json::to_string(&Left { wake_locks: &*holds, shortcuts: &*shortcuts });
        drop((holds, shortcuts));
        // Give the last key releases what remains of the cookie budget.
        // A stalled write to the bus mustn't stop the upgrade.
        let left = within.saturating_sub(started.elapsed());
        if let Some(done) = sending
            && !left.is_zero()
            && !done.is_closed()
        {
            let sent = async { _ = done.recv().await };
            let late = async { _ = async_io::Timer::after(left).await };
            zbus::block_on(futures_lite::future::or(sent, late));
        }
        state.map_err(|e| tracing::warn!("portal: couldn't hand over the grants: {e}")).ok()
    }

    fn carry_on(&self) {
        self.holds.carry_on();
        self.shortcuts.carry_on();
    }

    fn taken_over(left: Option<String>) -> Self {
        let Some(left) = left else { return Self::default() };
        match serde_json::from_str::<Left<inhibit::Table, shortcuts::Table>>(&left) {
            Ok(left) => Self { holds: left.wake_locks.into(), shortcuts: left.shortcuts.into() },
            Err(e) => {
                tracing::warn!("portal: couldn't take over the grants: {e}");
                Self::default()
            }
        }
    }
}

/// A screen that can be shared, as app_server describes it.
pub struct ScreenInfo {
    pub output: String,
    pub label: String,
    /// In pixels, turned as the screen is.
    pub size: (u32, u32),
    /// Where it is and how big, in the desktop's logical coordinates.
    pub position: (i32, i32),
    pub logical: (i32, i32),
}

/// The screens (not mirrors: they show another's picture), left to right.
pub fn screens() -> Vec<ScreenInfo> {
    use olo_protocol::{Client, Reply, Request};
    let Ok(Reply::Outputs { mut outputs }) = Client::connect().and_then(|mut c| c.request(&Request::Outputs)) else { return Vec::new() };
    outputs.retain(|o| o.in_desktop());
    outputs.sort_by_key(|o| {
        let frame = o.desktop_frame();
        (frame.x, frame.y)
    });
    let names: Vec<String> = outputs.iter().map(|o| o.display_name()).collect();
    outputs
        .iter()
        .zip(&names)
        .map(|(o, name)| {
            let frame = o.desktop_frame();
            // Two of the same monitor: told apart by their connectors.
            let label = if names.iter().filter(|n| *n == name).count() > 1 { format!("{name} ({})", o.name) } else { name.clone() };
            ScreenInfo { output: o.name.clone(), label, size: o.pixel_size(), position: (frame.x, frame.y), logical: (frame.width, frame.height) }
        })
        .collect()
}

/// Something that can be shared: a screen or a window.
pub struct Shareable {
    /// How a choice names it: a screen's connector, `window:ID`.
    pub key: String,
    pub label: String,
    pub window: bool,
    pub source: capture::Source,
    /// Its size, in pixels for a screen (logical for a window: only its
    /// shape counts, for its thumbnail).
    pub size: (u32, u32),
    /// Where it is and how big, in the desktop's logical coordinates.
    pub position: (i32, i32),
    pub logical: (i32, i32),
    /// A private window (`WindowInfo::private`): marked so in the picker,
    /// so nobody shares it by accident.
    pub private: bool,
}

/// The screens, then the windows (not minimized, nor our own), as
/// app_server lists them.
pub fn shareables() -> Vec<Shareable> {
    use olo_protocol::{Client, Reply, Request};
    let mut all: Vec<Shareable> = screens()
        .into_iter()
        .map(|s| Shareable { key: s.output.clone(), label: s.label, window: false, source: capture::Source::Output(Some(s.output)), size: s.size, position: s.position, logical: s.logical, private: false })
        .collect();
    // The agent screens running, on the person's own display: an agent's
    // screen shared into a call, captured from its own app_server.
    if olo_kit::moving::menus_offer() {
        for s in olo_kit::moving::screens() {
            let (w, h) = (s.size.0 as i32, s.size.1 as i32);
            all.push(Shareable {
                key: format!("agent:{}", s.name),
                label: format!("Agent Screen “{}”", s.label),
                window: false,
                source: capture::Source::Display(s.wayland_display),
                size: s.size,
                position: (0, 0),
                logical: (w, h),
                private: false,
            });
        }
    }
    let Ok(Reply::Windows { windows }) = Client::connect().and_then(|mut c| c.request(&Request::ListWindows)) else { return all };
    for w in windows.into_iter().filter(|w| !w.minimized && w.app_id != APP_ID) {
        let (cw, ch) = w.content.as_ref().map_or((0, 0), |r| (r.width.max(0), r.height.max(0)));
        let label = if w.title.is_empty() { app_name(&w.app_id) } else { w.title.clone() };
        let private = w.private;
        all.push(Shareable {
            key: format!("window:{}", w.id),
            label,
            window: true,
            source: capture::Source::Window { id: w.id, app_id: w.app_id, title: w.title },
            size: (cw as u32, ch as u32),
            position: w.content.as_ref().map_or((0, 0), |r| (r.x, r.y)),
            logical: (cw, ch),
            private,
        });
    }
    all
}

/// What people call the app `app_id` ("" if unknown).
pub fn app_name(app_id: &str) -> String {
    olo_xdg::desktop_entry::find(app_id).map(|e| e.name).unwrap_or_default()
}

/// The dialogs open, by the request each answers (so the app can cancel
/// it): pickers, permission questions, file and print panels, choosers.
/// Shared with the upgrade's thread, which waits while any is up.
type Open = std::sync::Arc<olo_sync::Mutex<Vec<(String, ui::Shown)>>>;

/// The way from the bus to the app. What comes before the app is up waits
/// for it.
enum ToApp {
    Waiting(Vec<portal::ToUi>),
    Up(olo_kit::Proxy),
}

impl ToApp {
    fn send(&mut self, message: portal::ToUi) {
        match self {
            ToApp::Waiting(messages) => messages.push(message),
            ToApp::Up(proxy) => proxy.send(message),
        }
    }

    fn up(&mut self, proxy: olo_kit::Proxy) {
        if let ToApp::Waiting(messages) = std::mem::replace(self, ToApp::Up(proxy)) {
            messages.into_iter().for_each(|message| self.send(message));
        }
    }
}

/// What the portal keeps, on the app's looper.
#[derive(Default)]
struct Portal {
    open: Open,
    /// Open With choosers, to give the apps offered as they change.
    choosers: Vec<(String, WindowHandle<chooser::Dialog>)>,
    /// The bus, once served (to end sessions from here).
    bus: std::sync::Arc<olo_sync::Mutex<Option<zbus::blocking::Connection>>>,
}

impl Portal {
    /// End a session from our side, off the app's looper (it waits on the bus).
    fn end(&self, session: String, lifetime: Option<session::Lifetime>) {
        let Some(conn) = self.bus.lock().unwrap().clone() else { return };
        let _ = std::thread::Builder::new().name("portal-end".into()).spawn(move || portal::end(&conn, &session, lifetime));
    }

    fn opened<V: olo_kit::View>(&mut self, request: &str, window: WindowHandle<V>) {
        self.open.lock().unwrap().push((request.to_owned(), ui::Shown::of(window)));
    }

    /// Open a file panel for another program (the FileChooser portal).
    /// It opens where it was last for the app that asked (unless the app
    /// named a file to save over: in its folder), else where the app
    /// asks, else Home; where it was left is kept for the app's next.
    fn open_panel(&mut self, ask: files::Ask) {
        let saving = matches!(ask.purpose, files::Purpose::Save | files::Purpose::SaveFiles);
        // (A small file read, as the panel's own folder pop-up reads it.)
        let last = (!ask.at_file).then(|| olo_kit::places::last_for(&ask.app, saving)).flatten();
        let asked = ask.folder.clone().filter(|d| d.is_dir());
        let dir = last.or(asked).unwrap_or_else(|| std::env::var_os("HOME").map_or_else(|| "/".into(), Into::into));
        let (default, mut panel) = match ask.purpose {
            files::Purpose::Open if ask.multiple => ("Open", FilePanel::open(dir).multiple()),
            files::Purpose::Open => ("Open", FilePanel::open(dir)),
            files::Purpose::Folder => ("Choose a Folder", FilePanel::folder(dir)),
            files::Purpose::Save => ("Save", FilePanel::save(dir, ask.name.clone())),
            files::Purpose::SaveFiles => ("Choose Where to Save", FilePanel::folder(dir)),
        };
        // (Sorted as this app's panels were last, and kept for its next.)
        panel = panel.filters(ask.filters.clone(), ask.current).choices(ask.choices.clone()).app(ask.app.clone());
        let title = if ask.title.is_empty() { default.to_owned() } else { ask.title.clone() };
        let options = ui::over(file_panel::window_options(title), &ask.parent);
        let request = ask.request.clone();
        // (Answered once; closed from its tab, it says Cancelled.)
        let mut answer = ui::Answer::new(ask.reply, None);
        let app = ask.app.clone();
        let win = file_panel::show_in(options, panel, move |a| {
            let (app, dir) = (app.clone(), a.dir.clone());
            std::thread::spawn(move || olo_kit::places::left_in(&app, saving, &dir));
            let paths = match a.result {
                PanelResult::Chosen(p) => Some(vec![p]),
                PanelResult::Several(ps) => Some(ps),
                PanelResult::Cancelled => None,
            };
            answer.give(paths.map(|paths| files::Chosen { paths, filter: a.filter, choices: a.choices.iter().map(|ch| (ch.id.clone(), ch.value.clone())).collect() }));
        });
        self.opened(&request, win);
    }

    fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        let message = match message.downcast::<instance::Launch>() {
            // `olo-portal --stop SESSION` (Deskbar's Stop Sharing); any
            // other second start: we are already serving the session.
            Ok(l) => {
                if let [flag, session] = l.args.as_slice()
                    && flag == "--stop"
                {
                    self.end(session.clone(), None);
                }
                return;
            }
            Err(other) => other,
        };
        let Ok(m) = message.downcast::<portal::ToUi>() else { return };
        // (Those closed since go from the list.)
        self.open.lock().unwrap().retain(|(_, w)| w.is_open());
        self.choosers.retain(|(_, c)| c.is_open());
        match *m {
            portal::ToUi::Ended => {}
            portal::ToUi::Lost(session, lifetime) => self.end(session, Some(lifetime)),
            portal::ToUi::Cancel(request) => {
                let mut open = self.open.lock().unwrap();
                for (_, w) in open.iter().filter(|(r, _)| *r == request) {
                    w.close();
                }
                open.retain(|(r, _)| *r != request);
            }
            portal::ToUi::Offers(request, offers) => {
                if let Some((_, ui::Shown::AfterReload(dialog))) = self.open.lock().unwrap().iter().find(|(r, _)| *r == request) {
                    dialog.offers(offers);
                } else if let Some((_, c)) = self.choosers.iter().find(|(r, _)| *r == request) {
                    c.messenger().send(chooser::Offers(offers));
                }
            }
            ask if olo_kit::compositor_lost() => {
                let mut open = self.open.lock().unwrap();
                if open.len() < dialog::MAX_OPEN {
                    match dialog::open(ask) {
                        Ok((request, window)) => open.push((request, ui::Shown::AfterReload(window))),
                        Err(e) => tracing::warn!("portal: couldn't open a dialog after reload: {e}"),
                    }
                }
            }
            portal::ToUi::Pick(ask) => {
                let (mut screens, mut windows) = (Vec::new(), Vec::new());
                for s in shareables() {
                    let item = picker::Item { key: s.key, label: s.label, size: s.size, source: s.source, private: s.private };
                    if s.window { windows.push(item) } else { screens.push(item) }
                }
                let request = ask.request.clone();
                let win = picker::open(ask, screens, windows);
                self.opened(&request, win);
            }
            portal::ToUi::Files(ask) => self.open_panel(ask),
            portal::ToUi::Shortcuts(ask) => {
                let request = ask.request.clone();
                let win = shortcuts::open(ask);
                self.opened(&request, win);
            }
            portal::ToUi::Wallpaper(ask) => {
                let request = ask.request.clone();
                let win = wallpaper::open(ask);
                self.opened(&request, win);
            }
            portal::ToUi::Choose(ask) => {
                let request = ask.request.clone();
                let win = chooser::open(ask);
                self.choosers.push((request.clone(), win.clone()));
                self.opened(&request, win);
            }
            portal::ToUi::Access(ask) => {
                let request = ask.request.clone();
                let win = access::open(ask);
                self.opened(&request, win);
            }
            portal::ToUi::Print(ask) => {
                let title = if ask.title.is_empty() { "Print".to_owned() } else { format!("Print “{}”", ask.title) };
                let options = ui::over(olo_print::panel::kit::window_options(title), &ask.parent);
                let request = ask.request.clone();
                let mut answer = ui::Answer::new(ask.reply, None);
                let win = olo_print::panel::kit::show(options, None, move |choice| answer.give(choice));
                self.opened(&request, win);
            }
        }
    }
}

/// Bound the whole D-Bus activation, even when the session still lists
/// a running backend but no longer answers the service watch.
fn wait_for_portal() -> bool {
    use std::os::unix::fs::MetadataExt as _;
    use std::time::Duration;

    // xdg-desktop-portal can activate us separately for each interface.
    // After a timeout, let those calls check for a recovered owner without
    // waiting another 20 seconds apiece. A new login has a different mark.
    const LIMIT: Duration = Duration::from_secs(20);
    let timeout = std::fs::symlink_metadata(olo_xdg::session::real_session_file())
        .ok()
        .filter(|m| m.is_file())
        .map(|m| olo_xdg::runtime_dir().join(format!("olo-portal-timeout-{}-{}-{}", m.ino(), m.ctime(), m.ctime_nsec())));
    let recent = timeout.as_ref().is_some_and(|path| std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age < LIMIT));
    // This helper exits with its answer. The desktop backend and the
    // keyring prompt run in separate processes and keep their own waits.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = tx.send(olo_system::activated::wait_for(portal::NAME, "olo-portal"));
    });
    match rx.recv_timeout(if recent { Duration::from_millis(100) } else { LIMIT }) {
        Ok(ready) => ready,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !recent => {
            if let Some(path) = timeout {
                let _ = olo_xdg::replace_file(&path, b"");
            }
            eprintln!("olo-portal: the session's portal did not connect in time");
            false
        }
        Err(_) => false,
    }
}

fn usage() -> std::process::ExitCode {
    eprintln!(
        "usage: olo-portal --service | --activated | --bus ADDRESS | capture-test OUT.png [OUTPUT] | stream-test [OUTPUT|-] [SECONDS] | share-test OUT.png [--once|--restore] [--bus ADDRESS] [--hold SECS] [--types 1|2|3] [--dmabuf|--linear] | read-test NODE OUT.png [--hold SECS] [--dmabuf|--linear] | --stop SESSION"
    );
    std::process::ExitCode::FAILURE
}

fn main() -> std::process::ExitCode {
    olo_crash::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fail = |e: String| {
        eprintln!("olo-portal: {e}");
        std::process::ExitCode::FAILURE
    };
    // The tests' logs (the service's are the kit's).
    let logs = || {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
    };
    if args.first().is_some_and(|a| a.ends_with("-test")) {
        logs();
    }
    let address = match args.first().map(String::as_str) {
        Some(dialog::ARG) => return dialog::run().map_or_else(|e| fail(e.to_string()), |()| std::process::ExitCode::SUCCESS),
        Some("capture-test") => return capture_test(args.get(1).map(String::as_str), args.get(2).map(String::as_str)).map_or_else(fail, |()| std::process::ExitCode::SUCCESS),
        Some("stream-test") => {
            let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
            // (`window:ID` for a window, as capture-test.)
            let source = match args.get(1).and_then(|o| o.strip_prefix("window:")).and_then(|id| id.parse().ok()) {
                Some(id) => capture::Source::Window { id, app_id: String::new(), title: String::new() },
                None => capture::Source::Output(args.get(1).cloned().filter(|o| o != "-")),
            };
            // (`--cursor metadata`: the pointer apart, as an app asks for it.)
            let cursor = match args.iter().position(|a| a == "--cursor").and_then(|i| args.get(i + 1)).map(String::as_str) {
                Some("metadata") => stream::Cursor::Metadata,
                Some("hidden") => stream::Cursor::Hidden,
                _ => stream::Cursor::Embedded,
            };
            return match stream::run(source, cursor, || {}) {
                Ok(share) => {
                    println!("node {} ({}×{})", share.node, share.size.0, share.size.1);
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                    share.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    std::process::ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            };
        }
        Some("share-test") => {
            let Some(out) = args.get(1) else { return usage() };
            let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str);
            let hold = value("--hold").and_then(|s| s.parse().ok()).unwrap_or(0);
            // What it asks for: 1 screens, 2 windows, 3 either.
            let types = value("--types").and_then(|s| s.parse().ok()).unwrap_or(1);
            let modifiers = match read_modifiers(&args) {
                Ok(m) => m,
                Err(e) => return fail(e),
            };
            // How the pointer goes; unsaid, as Chrome asks (apart, where offered).
            let cursor = match value("--cursor") {
                Some("hidden") => Some(1),
                Some("embedded") => Some(2),
                Some("metadata") => Some(4),
                Some(_) => return usage(),
                None => None,
            };
            let mode = match (args.iter().any(|arg| arg == "--once"), args.iter().any(|arg| arg == "--restore")) {
                (false, false) => client::ShareMode::Remember,
                (true, false) => client::ShareMode::Once,
                (false, true) => client::ShareMode::Restore,
                (true, true) => return usage(),
            };
            return client::share_test(out, value("--bus"), hold, types, cursor, modifiers, mode).map_or_else(fail, |()| std::process::ExitCode::SUCCESS);
        }
        Some("cursor-test") => {
            let Some(node) = args.get(1).and_then(|n| n.parse().ok()) else { return usage() };
            let secs = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
            return client::cursor_test(node, secs).map_or_else(fail, |()| std::process::ExitCode::SUCCESS);
        }
        Some("read-test") => {
            let (Some(node), Some(out)) = (args.get(1).and_then(|n| n.parse().ok()), args.get(2)) else { return usage() };
            let hold = args.iter().position(|a| a == "--hold").and_then(|i| args.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(0);
            let modifiers = match read_modifiers(&args) {
                Ok(m) => m,
                Err(e) => return fail(e),
            };
            return client::read_test(node, out, modifiers, hold).map_or_else(fail, |()| std::process::ExitCode::SUCCESS);
        }
        Some("--service") => None,
        // What D-Bus starts while the session's backend doesn't have its
        // name. (It may be started before there is a display.)
        Some("--activated") if args.len() == 1 => {
            return if wait_for_portal() { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE };
        }
        // Deskbar's Stop Sharing, to the running service.
        Some("--stop") if args.len() == 2 => {
            return if instance::forward(APP_ID, &args) {
                std::process::ExitCode::SUCCESS
            } else {
                eprintln!("olo-portal: not running");
                std::process::ExitCode::FAILURE
            };
        }
        Some("--bus") => match args.get(1) {
            Some(a) => Some(a.clone()),
            None => return usage(),
        },
        _ => return usage(),
    };
    // Only the real session's backend answers the session's apps: a test
    // or nested session must never take the user's portal over.
    if address.is_none() && !olo_xdg::session::real() {
        eprintln!("olo-portal: not in a real Olo session (use --bus ADDRESS to try it)");
        return std::process::ExitCode::FAILURE;
    }
    if address.is_none() && instance::forward(APP_ID, &args) {
        return std::process::ExitCode::SUCCESS;
    }
    let to_app = std::sync::Arc::new(olo_sync::Mutex::new(ToApp::Waiting(Vec::new())));
    let bus = std::sync::Arc::new(olo_sync::Mutex::new(None));
    let (to_ui, slot) = (to_app.clone(), bus.clone());
    // On the bus before the app is up: the kit waits for app_server first,
    // for seconds while it restarts, and callers can't let go of anything
    // meanwhile.
    olo_kit::before_connecting(move || {
        let grants = Grants::taken_over(olo_kit::restored_state());
        let (left, stayed) = (grants.clone(), grants.clone());
        olo_kit::on_upgrade(move |_| left.hand_over(inhibit::COOKIES_OUT));
        olo_kit::on_upgrade_failed(move || stayed.carry_on());
        std::thread::Builder::new()
            .name("portal-bus".into())
            .spawn(move || {
                match portal::start(address.as_deref(), move |m| to_ui.lock().unwrap().send(m), grants) {
                    Ok(backend) => {
                        *slot.lock().unwrap() = Some(backend.connection.clone());
                        backend.wait();
                        eprintln!("olo-portal: the session bus connection closed");
                    }
                    Err(e) => eprintln!("olo-portal: can't serve {}: {e}", portal::NAME),
                }
                // olo-session can now start a backend on the replacement bus.
                std::process::exit(1);
            })
            .expect("thread");
    });
    olo_kit::run(APP_ID, move |app| {
        olo_kit::background_app();
        // (`--stop` comes this way, in a test's session too.)
        let proxy = olo_kit::proxy();
        instance::listen(APP_ID, proxy.clone());
        let open: Open = Default::default();
        let mut portal = Portal { open: open.clone(), choosers: Vec::new(), bus };
        olo_kit::message_handler(app, move |message, _| portal.message(message));
        to_app.lock().unwrap().up(proxy);
        // The old windows cannot take input after reload. Close them so
        // their callers get Cancel. New questions have a display of their own.
        olo_kit::upgrade_waits_while(move || {
            let mut open = open.lock().unwrap();
            if olo_kit::compositor_lost() {
                open.retain(|(_, w)| match w {
                    ui::Shown::Here { .. } => {
                        w.close();
                        false
                    }
                    ui::Shown::AfterReload(_) => w.is_open(),
                });
            }
            stream::live() > 0 || open.iter().any(|(_, w)| w.is_open())
        });
    });
    std::process::ExitCode::SUCCESS
}

/// The modifiers a test reader asks for dmabufs with: `--dmabuf` those
/// app_server draws (as an app on this GPU takes), `--linear` linear
/// only; else none (memory).
fn read_modifiers(args: &[String]) -> Result<Option<Vec<u64>>, String> {
    if args.iter().any(|a| a == "--linear") {
        return Ok(Some(vec![0]));
    }
    if !args.iter().any(|a| a == "--dmabuf") {
        return Ok(None);
    }
    let c = capture::Capture::new(&capture::Source::Output(None), false)?;
    c.dma_modifiers().map(Some).ok_or_else(|| "app_server draws no dmabufs here".to_owned())
}

fn capture_test(out: Option<&str>, output: Option<&str>) -> Result<(), String> {
    let out = out.ok_or("capture-test needs a file to write")?;
    // (`window:ID` for a window.)
    let source = match output.and_then(|o| o.strip_prefix("window:")).and_then(|id| id.parse().ok()) {
        Some(id) => capture::Source::Window { id, app_id: String::new(), title: String::new() },
        None => capture::Source::Output(output.map(str::to_owned)),
    };
    let mut c = capture::Capture::new(&source, true)?;
    let started = std::time::Instant::now();
    let p = c.frame()?;
    let first = started.elapsed();
    client::write_png(out, p.width, p.height, p.stride as usize, &p.data)?;
    // A second, as a stream would: it comes once the picture changes.
    let again = std::time::Instant::now();
    c.request()?;
    let next = loop {
        if let Some(done) = c.poll()? {
            done?;
            break format!("the next in {:?}", again.elapsed());
        }
        if c.stopped() {
            return Err("app_server stopped the capture".into());
        }
        if again.elapsed() > std::time::Duration::from_secs(3) {
            break "no change in 3 s".to_owned();
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    eprintln!("{}×{} {:?} ({}): first frame in {first:?}, {next}", p.width, p.height, p.format, if c.on_gpu() { "dmabuf" } else { "shared memory" });
    Ok(())
}
