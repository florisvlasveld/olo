//! Open in which window? (Ben, 2026-11-17: "when something is opening
//! with the default app, e.g. a url opening in chrome, and that app has >
//! 1 windows open and the url would normally open as a tab in that app,
//! then i want olo to show me a dialog where i can choose which window to
//! open it in -- each window should have a live thumbnail in it to pick
//! from (as well as the window title or some subpart of it) and it should
//! also have a kb shortcut for each one so i can just hit a letter to
//! choose if i want (or click it if i'd rather)".)
//!
//! A link handed to a Chrome running with two browser windows or more
//! (app_server's windows of its browser process: not Slack's or another
//! app's, not DevTools or a picture in picture) asks first: the windows as
//! live thumbnails (`olo_capture::thumbnails`, as Share Screen's) with
//! their titles (" - Google Chrome" left off) and a letter each, A, B, …
//! (a key cap on each, as keyboard hints and Twitcher letter what they
//! offer). Its letter or a click opens the link there; Return, in the one
//! chosen (the one used last, first); New Window, in a new one; Escape or
//! Cancel, nowhere. The window chosen is brought forward
//! (`Request::Activate`). Olo's extension opens a tab in the focused
//! window once app_server confirms the pick is in front. In a Chrome
//! without the extension (the one installed on the computer), the link is
//! handed to Chrome instead, which opens it in the window in front. If the
//! pick fails, the picker says so, refreshes the list in the order it had
//! and asks again.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use olo_capture::{
    Source,
    thumbnails::{self, Live},
};
use olo_kit::{
    ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, RenderImage, SharedString, Styled as _, View, WindowOptions, div, metrics as m, px,
    widgets::{
        AlertFrame, Button, Thumbnail, ThumbnailPicker,
        alert::{alert_title, button_row, paragraph},
        thumbs,
    },
};
use olo_protocol::{Client, Reply, Request, WindowInfo};
use olo_sync::Mutex;

/// What was chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Opened,
    NewWindow,
    Cancel,
}

/// The browser that owned the windows shown in the picker.
/// A failed choice must never start another copy of Chrome.
#[derive(Clone)]
struct Browser {
    pid: u32,
    dir: std::path::PathBuf,
    argv: Vec<std::ffi::OsString>,
}

/// The app ids Chrome's browser windows have (its channels', Chromium's).
const BROWSERS: &[&str] = &["google-chrome", "google-chrome-beta", "google-chrome-unstable", "chromium", "chromium-browser"];

/// A window's picture (16:10, as Share Screen's windows: whole device
/// pixels at every quarter scale), and how many go side by side.
const PICTURE: (f32, f32) = (160.0, 100.0);
const COLUMNS: usize = 3;

/// The web link `args` ask to open, if they ask only that: Chrome's own
/// options aside, one http or https link, and nothing said of a new
/// window. (A file isn't asked about: the extension can't open one in a
/// tab, so the window chosen couldn't be honoured.)
pub fn link_of(args: &[String]) -> Option<&str> {
    // Only Chrome knows which windows belong to a requested profile.
    if args.iter().any(|a| matches!(a.split('=').next(), Some("--profile-directory" | "--new-window" | "--incognito" | "--guest" | "--app" | "--app-id"))) {
        return None;
    }
    let mut links = args.iter().filter(|a| !a.starts_with('-'));
    let link = links.next()?;
    (is_web_link(link) && links.next().is_none()).then_some(link.as_str())
}

pub(crate) fn is_web_link(link: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| link.get(..scheme.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme)))
}

/// Chrome's browser windows on this display, the one used last first: of
/// its browser process (`pid`, when known), not DevTools or a picture in
/// picture.
pub fn windows(pid: Option<u32>) -> Vec<WindowInfo> {
    let Ok(mut c) = Client::connect() else { return Vec::new() };
    let Ok(Reply::Windows { windows }) = c.request(&Request::ListWindows) else { return Vec::new() };
    browsers(windows, pid)
}

fn browsers(windows: Vec<WindowInfo>, pid: Option<u32>) -> Vec<WindowInfo> {
    let mut w: Vec<WindowInfo> = windows
        .into_iter()
        .filter(|w| BROWSERS.contains(&w.app_id.as_str()) && pid.is_none_or(|p| w.pid == Some(p as i32)) && !w.title.starts_with("DevTools") && w.title != "Picture in picture")
        .collect();
    // (The front one first: it's the one Chrome would have used.)
    w.sort_by_key(|w| (w.minimized, w.stack.unwrap_or(u32::MAX), w.id));
    w
}

/// A window's title without its app's name.
fn short_title(title: &str) -> String {
    for tail in [" - Google Chrome", " – Google Chrome", " - Chromium"] {
        if let Some(t) = title.strip_suffix(tail) {
            return t.to_owned();
        }
    }
    title.to_owned()
}

/// The letter for the `i`th window: A to Z, then none.
fn letter(i: usize) -> Option<String> {
    (i < 26).then(|| char::from(b'A' + i as u8).to_string())
}

/// Bring window `id` forward, and wait (a second at most) until app_server
/// has it in front, then a moment for Chrome to have taken it as its
/// active window.
fn bring_forward(id: u64) -> bool {
    let Ok(mut c) = Client::connect() else { return false };
    if !matches!(c.request(&Request::Activate { id }), Ok(Reply::Ok)) {
        return false;
    }
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        if is_front(&mut c, id) {
            std::thread::sleep(CHROME_TAKES);
            return is_front(&mut c, id);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn is_front(client: &mut Client, id: u64) -> bool {
    matches!(client.request(&Request::ListWindows), Ok(Reply::Windows { windows }) if windows.iter().any(|w| w.id == id && w.focused))
}

/// How long Chrome is given to take a window brought forward as the one
/// it has the focus in (only what tells two windows alike apart).
const CHROME_TAKES: Duration = Duration::from_millis(150);

/// Bring `window` forward and have its profile's extension open `link` in
/// it. None if that failed.
fn open_picked(dir: &std::path::Path, pid: u32, link: &str, window: &WindowInfo, extension: bool, hand_over: impl FnOnce() -> bool) -> Option<Choice> {
    if !bring_forward(window.id) {
        return None;
    }
    let (width, height) = window.content.as_ref().map_or((0, 0), |c| (c.width, c.height));
    let exact = serde_json::json!({ "title": short_title(&window.title), "width": width, "height": height, "picked": "match" });
    let focused = serde_json::json!({ "picked": "focused" });
    let hosts = profile_hosts(dir, pid);
    let mut app_server = Client::connect().ok()?;
    for request in [exact, focused] {
        for host in &hosts {
            if !is_front(&mut app_server, window.id) {
                return None;
            }
            let Some(ticket) = ask_host(host, &request, Duration::from_secs(2)).and_then(|a| a["ticket"].as_str().map(str::to_owned)) else { continue };
            if !is_front(&mut app_server, window.id) {
                return None;
            }
            // The ticket belongs to this host and Chrome window. A refused
            // or unconfirmed commit returns to the picker.
            return ask_host(host, &serde_json::json!({ "ticket": ticket, "url": link }), Duration::from_secs(2)).is_some_and(|a| a["ok"] == true).then_some(Choice::Opened);
        }
    }
    // If the host disappeared, refresh the picker first. The person
    // needs to see the Incognito warning before choosing without it.
    (!extension && hosts.is_empty() && bring_forward_again(&mut app_server, window.id) && profile_hosts(dir, pid).is_empty() && hand_over()).then_some(Choice::Opened)
}

/// Bring window `id`, which is in front, forward once more, from behind the
/// picker. After Chrome opened a link in a window that stayed behind, it can
/// miss the next one that comes forward, and it would open the link in the
/// window used before. Recheck focus once more at handoff.
fn bring_forward_again(client: &mut Client, id: u64) -> bool {
    let Ok(Reply::Windows { windows }) = client.request(&Request::ListWindows) else { return false };
    if !windows.iter().any(|w| w.id == id && w.focused) {
        return false;
    }
    let Some(picker) = windows.iter().find(|w| w.pid == i32::try_from(std::process::id()).ok()) else { return false };
    bring_forward(picker.id) && bring_forward(id)
}

/// `now`, in the order the windows had in `before` (new ones last), so the
/// previews stay where they were.
fn in_order(before: &[WindowInfo], mut now: Vec<WindowInfo>) -> Vec<WindowInfo> {
    let positions: HashMap<_, _> = before.iter().enumerate().map(|(i, w)| (w.id, i)).collect();
    now.sort_by_cached_key(|w| positions.get(&w.id).copied().unwrap_or(usize::MAX));
    now
}

/// Have Chrome (its browser process `pid`) open `link` in a new tab of
/// `window`, whichever of its profiles the window is of: each profile's
/// extension is asked, through its host's own socket (`host::hosts_dir`),
/// to open it only if the window is its own and regular. True when an
/// extension says it opened the link.
pub fn open_in_window(pid: u32, link: &str, window: &WindowInfo) -> bool {
    open_in_window_at(&crate::host::hosts_dir(), pid, link, window)
}

fn open_in_window_at(dir: &std::path::Path, pid: u32, link: &str, window: &WindowInfo) -> bool {
    let (width, height) = window.content.as_ref().map_or((0, 0), |c| (c.width, c.height));
    let ask = serde_json::json!({ "url": link, "title": window.title, "width": width, "height": height, "must_match": true, "focused": false });
    profile_hosts(dir, pid).iter().any(|host| ask_host(host, &ask, Duration::from_secs(2)).is_some_and(|a| a["ok"] == true))
}

fn profile_hosts(dir: &std::path::Path, pid: u32) -> Vec<std::path::PathBuf> {
    let prefix = format!("{pid}-");
    let mut hosts: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".sock")))
        .collect();
    hosts.sort();
    hosts
}

fn ask_host(host: &std::path::Path, ask: &serde_json::Value, timeout: Duration) -> Option<serde_json::Value> {
    use std::io::{BufRead as _, Write as _};
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(host) else {
        let _ = std::fs::remove_file(host);
        return None;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    writeln!(stream, "{ask}").ok()?;
    let mut answer = String::new();
    std::io::BufReader::new(&stream).read_line(&mut answer).ok()?;
    serde_json::from_str(&answer).ok()
}

/// Bring window `id` forward, without waiting for it.
pub fn activate(id: u64) {
    if let Ok(mut c) = Client::connect() {
        let _ = c.request(&Request::Activate { id });
    }
}

/// Query each running profile's native host for Chrome process `pid` and map
/// each `WindowInfo.id` to its signed-in Google account email (when signed in).
pub fn window_emails(pid: u32, windows: &[WindowInfo]) -> HashMap<u64, String> {
    window_emails_at(&crate::host::hosts_dir(), pid, windows)
}

fn window_emails_at(dir: &std::path::Path, pid: u32, windows: &[WindowInfo]) -> HashMap<u64, String> {
    let hosts = profile_hosts(dir, pid);
    if hosts.is_empty() || windows.is_empty() {
        return HashMap::new();
    }
    let ask = |host: &std::path::Path| -> Option<crate::host::ProfileWindows> { serde_json::from_value(ask_host(host, &serde_json::json!({ "windows": true }), Duration::from_secs(1))?).ok() };
    let profiles: Vec<crate::host::ProfileWindows> = std::thread::scope(|scope| {
        let handles: Vec<_> = hosts.iter().map(|h| scope.spawn(|| ask(h))).collect();
        handles.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
    });
    match_window_emails(windows, &profiles)
}

/// Use a profile email only when both sides have a unique best match.
fn match_window_emails(windows: &[WindowInfo], profiles: &[crate::host::ProfileWindows]) -> HashMap<u64, String> {
    fn consider(best: &mut (u8, Option<usize>), score: u8, index: usize) {
        if score > best.0 {
            *best = (score, Some(index));
        } else if score == best.0 {
            best.1 = None;
        }
    }

    let entries: Vec<_> = profiles.iter().flat_map(|profile| profile.windows.iter().map(|window| (profile.email.trim(), window))).collect();
    let mut window_matches = vec![(0, None); windows.len()];
    let mut profile_matches = vec![(0, None); entries.len()];
    for (wi, window) in windows.iter().enumerate() {
        // Only app_server's window title has the browser suffix. The
        // extension sends the page title exactly as the tab supplied it.
        let title = short_title(&window.title);
        for (pi, &(_, reported)) in entries.iter().enumerate() {
            if title.is_empty() || title != reported.title {
                continue;
            }
            let same_size = window.content.as_ref().is_some_and(|c| c.width == reported.width && c.height == reported.height);
            let score = 1 + u8::from(same_size);
            consider(&mut window_matches[wi], score, pi);
            consider(&mut profile_matches[pi], score, wi);
        }
    }
    window_matches
        .into_iter()
        .enumerate()
        .filter_map(|(wi, (_, pi))| {
            let pi = pi?;
            let (email, _) = entries[pi];
            (profile_matches[pi].1 == Some(wi) && !email.is_empty()).then(|| (windows[wi].id, email.to_owned()))
        })
        .collect()
}

/// Ask which of `windows` to open `link` in, in a dialog that's this
/// program's only window: the answer once it's gone.
pub fn ask(pid: u32, dir: &std::path::Path, argv: Vec<std::ffi::OsString>, link: &str, windows: Vec<WindowInfo>) -> Choice {
    let extension = !profile_hosts(&crate::host::hosts_dir(), pid).is_empty();
    let browser = Browser { pid, dir: dir.into(), argv };
    let out = Arc::new(Mutex::new(Choice::Cancel));
    let (answer, link) = (out.clone(), link.to_owned());
    olo_kit::run(crate::APP_ID, move |_| {
        olo_kit::open_window(WindowOptions::alert("Open Link", picker_width(windows.len()), m::LABEL_ROW), move |cx| {
            cx.activate_window();
            Chooser::new(browser, link, windows, answer, 0, extension, cx)
        });
    });
    out.lock().unwrap().clone()
}

/// The grid's width with `k` pictures side by side.
fn grid_width(k: usize) -> f32 {
    let cell = thumbs::cell_size(PICTURE).0;
    k as f32 * cell + (k.saturating_sub(1)) as f32 * m::SPACING
}

fn picker_width(count: usize) -> f32 {
    let (_, buttons) = olo_kit::words::tr_together(["Cancel", "New Window", "Open"]);
    if count == 0 {
        return olo_kit::widgets::alert_width(&buttons[..2]);
    }
    let grid = olo_kit::widgets::alert::ALERT_TEXT_X + grid_width(count.clamp(1, COLUMNS)) + m::WINDOW_INSET;
    grid.max(olo_kit::widgets::alert_width(&buttons)).ceil()
}

/// Messages arriving asynchronously for [`Chooser`].
pub enum ChooserMsg {
    /// A window's live thumbnail image arrived.
    Thumb { generation: u64, id: u64, image: Arc<RenderImage> },
    /// Signed-in Google account emails resolved for Chrome windows.
    Emails { generation: u64, emails: HashMap<u64, String> },
    /// A failed pick carries the attempted window ID and the refreshed list.
    Picked(Result<Choice, (u64, Vec<WindowInfo>, bool)>),
}

struct Chooser {
    browser: Browser,
    link: String,
    windows: Vec<WindowInfo>,
    pictures: HashMap<u64, Arc<RenderImage>>,
    emails: HashMap<u64, String>,
    selected: Option<usize>,
    answer: Arc<Mutex<Choice>>,
    /// The pictures' size in device pixels, and the worker making them.
    pixels: (u32, u32),
    live: Option<Live>,
    /// Whether its window was the active one when last drawn: its
    /// pictures are live only while it is.
    looking: bool,
    generation: u64,
    opening: bool,
    /// Whether the last pick failed.
    failed: bool,
    /// Whether an extension of Olo's can be asked to open the link.
    extension: bool,
}

impl Chooser {
    fn new(browser: Browser, link: String, windows: Vec<WindowInfo>, answer: Arc<Mutex<Choice>>, generation: u64, extension: bool, cx: &mut Cx<Self>) -> Chooser {
        let pid = browser.pid;
        let s = cx.scale_factor();
        let pixels = ((PICTURE.0 * s).round() as u32, (PICTURE.1 * s).round() as u32);
        let live = (!windows.is_empty()).then(|| {
            let items = windows
                .iter()
                .map(|w| thumbnails::Item { key: w.id.to_string(), source: Source::Window { id: w.id, app_id: w.app_id.clone(), title: w.title.clone() }, every: Duration::from_secs(1), size: pixels })
                .collect();
            let to_ui = cx.messenger();
            let live = Live::start(items, move |p| {
                if let (Ok(id), Some(image)) = (p.key.parse(), olo_kit::pictures::from_bgra(p.width, p.height, p.bgra)) {
                    to_ui.send(ChooserMsg::Thumb { generation, id, image });
                }
            });
            let to_ui = cx.messenger();
            let wins = windows.clone();
            let _ = std::thread::Builder::new().name("chrome-window-emails".into()).spawn(move || {
                let emails = window_emails(pid, &wins);
                if !emails.is_empty() {
                    to_ui.send(ChooserMsg::Emails { generation, emails });
                }
            });
            live
        });
        let selected = (!windows.is_empty()).then_some(0);
        Chooser { browser, link, windows, pictures: HashMap::new(), emails: HashMap::new(), selected, answer, pixels, live, looking: true, generation, opening: false, failed: false, extension }
    }

    /// Answered: the window goes (and with it the program, which then acts
    /// on the answer).
    fn finish(&mut self, choice: Choice, cx: &mut Cx<Self>) {
        if self.opening && choice != Choice::Opened {
            return;
        }
        *self.answer.lock().unwrap() = choice;
        self.live = None;
        cx.close_window();
    }

    fn open_in(&mut self, i: usize, cx: &mut Cx<Self>) {
        if self.opening {
            return;
        }
        let Some(window) = self.windows.get(i).cloned() else { return };
        self.selected = Some(i);
        let browser = self.browser.clone();
        let (pid, link, extension, to_ui) = (browser.pid, self.link.clone(), self.extension, cx.messenger());
        self.opening = std::thread::Builder::new()
            .name("chrome-open-picked".into())
            .spawn(move || {
                let hand_over = || crate::singleton::hand_over_pick(&browser.dir, &browser.argv, pid, || windows(Some(pid)).iter().any(|w| w.id == window.id && w.focused));
                let dir = crate::host::hosts_dir();
                let result = open_picked(&dir, pid, &link, &window, extension, hand_over).ok_or_else(|| (window.id, windows(Some(pid)), !profile_hosts(&dir, pid).is_empty()));
                to_ui.send(ChooserMsg::Picked(result));
            })
            .is_ok();
        cx.invalidate();
    }

    /// What the dialog says of the link: the address shortened (a long one
    /// to its start and its site).
    fn said(&self) -> String {
        if self.failed && !self.windows.is_empty() {
            return olo_kit::tr!("The link couldn’t be opened in that window. Pick a window to try again, or choose New Window.").to_owned();
        }
        let mut shown: String = self.link.chars().take(80).collect();
        if self.link.chars().count() > 80 {
            shown.push('…');
        }
        match self.windows.len() {
            0 => olo_kit::tr!("Chrome has no open windows. “{}” will open in a new one.", shown),
            1 => olo_kit::tr!("Chrome has one window left. To open “{}” there, press A or click the preview.", shown),
            count => olo_kit::tr!("Chrome has {} windows. To open “{}”, click a preview or press its letter.", count, shown),
        }
    }
}

impl View for Chooser {
    type Message = ChooserMsg;

    fn close_requested(&mut self, _cx: &mut Cx<Self>) -> bool {
        !self.opening
    }

    fn message(&mut self, msg: ChooserMsg, cx: &mut Cx<Self>) {
        match msg {
            ChooserMsg::Thumb { generation, id, image } if generation == self.generation => {
                self.pictures.insert(id, image);
            }
            ChooserMsg::Emails { generation, emails } if generation == self.generation => {
                self.emails = emails;
            }
            ChooserMsg::Picked(Ok(choice)) => self.finish(choice, cx),
            ChooserMsg::Picked(Err((picked, windows, extension))) => {
                let windows = in_order(&self.windows, windows);
                let selected = windows.iter().position(|w| w.id == picked);
                let pictures = windows.iter().filter_map(|w| self.pictures.remove(&w.id).map(|image| (w.id, image))).collect();
                let width = picker_width(windows.len());
                *self = Self::new(self.browser.clone(), self.link.clone(), windows, self.answer.clone(), self.generation + 1, extension, cx);
                (self.pictures, self.selected, self.failed) = (pictures, selected, true);
                olo_kit::set_fitted_width(cx, width, None);
                cx.activate_window();
            }
            _ => return,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // (The pictures' device size again, the scale having changed.)
        let s = cx.scale_factor();
        let now = ((PICTURE.0 * s).round() as u32, (PICTURE.1 * s).round() as u32);
        if now != self.pixels {
            self.pixels = now;
            if let Some(live) = &self.live {
                for w in &self.windows {
                    live.set_size(&w.id.to_string(), now);
                }
            }
        }
        // (Behind other windows, nobody is choosing: nothing is asked of
        // the windows it shows until it is looked at again.)
        let looking = cx.is_window_active();
        if looking != self.looking {
            self.looking = looking;
            if let Some(live) = &self.live {
                live.set_live(looking);
            }
        }
        let empty = self.windows.is_empty();
        let cancel = Button::new("Cancel").enabled(!self.opening).on_click(cx.listener(|c: &mut Chooser, _: &ClickEvent, cx| c.finish(Choice::Cancel, cx)));
        let new_window = Button::new("New Window").default(empty && !self.failed).enabled(!self.opening).on_click(cx.listener(|c: &mut Chooser, _: &ClickEvent, cx| c.finish(Choice::NewWindow, cx)));
        let heading = if empty { olo_kit::tr!("Open the Link in a New Window?") } else { olo_kit::tr!("Which Window Should Open the Link?") };
        let mut frame = AlertFrame::new("google-chrome").child(alert_title(heading)).child(div().mt(px(m::TIGHT)).child(paragraph(self.said())));
        if !empty && !self.extension {
            // (Nothing Chrome tells app_server of a window says it's private.)
            frame = frame.child(div().mt(px(m::TIGHT)).child(paragraph(olo_kit::tr!("If you pick an Incognito window, the link opens in a regular one."))));
        }
        let root = div().size_full().on_window_key_down(cx.listener(|c: &mut Chooser, e: &KeyDownEvent, cx| {
            let k = &e.keystroke;
            if c.opening || k.modifiers.modified() {
                return;
            }
            if k.key == "escape" {
                c.finish(Choice::Cancel, cx);
                return;
            }
            if let [b] = k.key.as_bytes()
                && b.is_ascii_lowercase()
            {
                c.open_in(usize::from(b - b'a'), cx);
            }
        }));
        let buttons = button_row().child(cancel).child(new_window);
        if empty {
            return root.child(frame.child(div().h(px(m::WINDOW_INSET)).flex_shrink_0()).child(buttons));
        }
        let items: Vec<Thumbnail> = self
            .windows
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let label = self.emails.get(&w.id).filter(|e| !e.is_empty()).cloned().unwrap_or_else(|| short_title(&w.title));
                Thumbnail { picture: self.pictures.get(&w.id).cloned(), color: None, label: SharedString::from(label), key: letter(i).map(SharedString::from), badge: None }
            })
            .collect();
        let k = self.windows.len().clamp(1, COLUMNS);
        let mut grid = ThumbnailPicker::new("windows", items, self.selected)
            .picture_size(PICTURE.0, PICTURE.1)
            .width(grid_width(k))
            .click_opens()
            .on_select(cx.listener(|c: &mut Chooser, i: &usize, cx| {
                if !c.opening {
                    c.selected = Some(*i);
                    cx.invalidate();
                }
            }))
            .on_open(cx.listener(|c: &mut Chooser, i: &usize, cx| c.open_in(*i, cx)))
            .into_element();
        // When a window closes, Return must never open its neighbor.
        // Give the grid a starting point on the first arrow press.
        let selected = self.selected.is_some();
        if !selected {
            grid = grid.on_key_down(cx.listener(|c: &mut Chooser, e: &KeyDownEvent, cx| {
                if c.opening || c.selected.is_some() || c.windows.is_empty() {
                    return;
                }
                c.selected = Some(match e.keystroke.key.as_str() {
                    "right" | "down" => 0,
                    "left" | "up" => c.windows.len() - 1,
                    _ => return,
                });
                cx.stop_propagation();
                cx.invalidate();
            }));
        }
        let open = Button::new("Open").default(selected).enabled(selected && !self.opening).on_click(cx.listener(|c: &mut Chooser, _: &ClickEvent, cx| {
            if let Some(i) = c.selected {
                c.open_in(i, cx);
            }
        }));
        root.child(frame.child(div().h(px(m::SPACING * 2.0))).child(grid).child(div().h(px(m::SPACING * 2.0))).child(div().flex_1()).child(buttons.child(open)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "two stand-in Chrome windows for the headless picker check"]
    fn picker_fixture_windows() {
        struct Page(&'static str);

        impl View for Page {
            type Message = ();

            fn body(&mut self, _cx: &mut Cx<Self>) -> Element {
                div().size_full().child(paragraph(self.0))
            }
        }

        olo_kit::run("google-chrome", |_| {
            for title in ["Regular example", "Private example"] {
                let window = WindowOptions::new(format!("{title} - Google Chrome"), 480.0, 300.0);
                olo_kit::open_window(window, move |_| Page(title));
            }
        });
    }

    fn window(id: u64, app_id: &str, title: &str, pid: i32, stack: Option<u32>) -> WindowInfo {
        serde_json::from_value(serde_json::json!({"id": id, "app_id": app_id, "title": title, "pid": pid, "workspace": 0, "minimized": false, "focused": false, "stack": stack})).unwrap()
    }

    #[test]
    fn open_link_keeps_the_prompt_in_german_as_windows_close() {
        use olo_kit::lint::{Lint, nodes, own_program_with, settle};
        let mut scratch = None;
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("chrome-picker-")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data")).env("OLO_LANGUAGE", "de");
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        olo_kit::words::start("de");
        for count in [2, 1, 0] {
            let options = WindowOptions::alert("Open Link", picker_width(count), m::LABEL_ROW);
            let picker = olo_kit::open_window(options, move |cx| {
                // Supply the tiles without starting captures or contacting Chrome.
                let mut c = Chooser::new(Browser { pid: 700, dir: Default::default(), argv: vec![] }, "https://example.org/".into(), Vec::new(), Arc::new(Mutex::new(Choice::Cancel)), 0, true, cx);
                c.windows = (0..count).map(|i| window(i as u64, "google-chrome", "Docs - Google Chrome", 700, None)).collect();
                c.selected = (count > 0).then_some(0);
                c
            });
            settle(&picker);
            let ui = nodes(&picker);
            let text = ui.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join(" ");
            assert!(text.contains("Fenster") && text.contains("https://example.org/") && !text.contains("Chrome has"), "{count}: {text}");
            let cancel = ui.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Abbrechen")).unwrap();
            if count == 1 {
                let tile = ui.iter().find(|n| n.role == "RadioButton").unwrap();
                assert!((tile.x - cancel.x).abs() <= 0.5, "{ui:#?}");
            } else if count == 0 {
                let last = ui.iter().filter(|n| n.role == "Label").map(|n| n.y + n.height).fold(0.0f32, f32::max);
                assert!(cancel.y - last >= m::WINDOW_INSET - 1.0, "{ui:#?}");
            }
            picker.close();
        }
    }

    /// Each profile's host is asked in turn until one opens the link.
    /// Hosts for another Chrome are skipped and dead sockets are removed.
    #[test]
    fn each_profiles_host_is_asked_until_one_opens_it() {
        use std::io::{BufRead as _, Write as _};
        let scratch = crate::test_dir::with_limit("hosts-", 107 - "/700-1.sock".len());
        let dir = scratch.path();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        // A host: answers each asking by `opens(focused)`, noting it.
        let host = |name: &str, opens: fn(bool) -> bool| {
            let listener = std::os::unix::net::UnixListener::bind(dir.join(name)).unwrap();
            let (asked, name) = (asked.clone(), name.to_owned());
            std::thread::spawn(move || {
                for s in listener.incoming().flatten() {
                    let mut line = String::new();
                    std::io::BufReader::new(&s).read_line(&mut line).unwrap();
                    let ask: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!((ask["url"].as_str(), ask["title"].as_str(), ask["must_match"].as_bool()), (Some("https://example.org/a"), Some("Inbox - Google Chrome"), Some(true)));
                    let focused = ask["focused"].as_bool().unwrap();
                    asked.lock().unwrap().push(format!("{name} focused={focused}"));
                    let _ = (&s).write_all(format!("{}\n", serde_json::json!({ "ok": opens(focused) })).as_bytes());
                }
            });
        };
        host("700-1.sock", |_| false);
        host("700-2.sock", |focused| !focused);
        host("900-1.sock", |_| true);
        // A host that ended: its socket left, nobody behind it.
        drop(std::os::unix::net::UnixListener::bind(dir.join("700-0.sock")).unwrap());
        let window = window(1, "google-chrome", "Inbox - Google Chrome", 700, None);
        assert!(open_in_window_at(dir, 700, "https://example.org/a", &window));
        assert_eq!(*asked.lock().unwrap(), ["700-1.sock focused=false", "700-2.sock focused=false"]);
        assert!(!dir.join("700-0.sock").exists());
        // No host for that Chrome (an older extension): nothing opened, said so.
        assert!(!open_in_window_at(dir, 701, "https://example.org/a", &window));
        assert!(!open_in_window_at(&dir.join("none"), 700, "https://example.org/a", &window));
    }

    /// A pick without an extension can leave the link to Chrome only
    /// after the picker has shown the warning.
    #[test]
    fn a_pick_with_no_extension_leaves_the_link_to_chrome() {
        use std::io::{BufRead as _, BufReader, Write as _};
        let mut scratch = None;
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::with_limit("pick-", 107 - "/700-1.sock".len())).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_SOCKET", home.join("olo.sock"));
        })
        .is_some()
        {
            return;
        }
        let dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        // Stands in for app_server: window 2 never comes forward. Window 9
        // is the picker's.
        let listener = std::os::unix::net::UnixListener::bind(dir.join("olo.sock")).unwrap();
        let front = Arc::new(Mutex::new(0));
        let raised = Arc::new(Mutex::new(Vec::new()));
        let order = raised.clone();
        std::thread::spawn(move || {
            for peer in listener.incoming().flatten() {
                let (front, raised) = (front.clone(), raised.clone());
                std::thread::spawn(move || {
                    for line in BufReader::new(&peer).lines().map_while(Result::ok) {
                        let reply = match serde_json::from_str::<Request>(&line).unwrap() {
                            Request::Activate { id } => {
                                raised.lock().unwrap().push(id);
                                if id != 2 {
                                    *front.lock().unwrap() = id;
                                }
                                Reply::Ok
                            }
                            Request::ListWindows => {
                                let picker = window(9, crate::APP_ID, "Open Link", std::process::id() as i32, None);
                                let mut windows = vec![window(1, "google-chrome", "Inbox", 700, None), window(2, "google-chrome", "Docs", 700, None), picker];
                                windows.iter_mut().for_each(|w| w.focused = w.id == *front.lock().unwrap());
                                Reply::Windows { windows }
                            }
                            other => panic!("unexpected {other:?}"),
                        };
                        if writeln!(&peer, "{}", serde_json::to_string(&reply).unwrap()).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let pick = |id, extension| open_picked(&dir, 700, "https://example.org/", &window(id, "google-chrome", "Inbox", 700, None), extension, || true);
        assert_eq!(pick(1, false), Some(Choice::Opened));
        assert_eq!(*order.lock().unwrap(), [1, 9, 1], "forward twice, so that Chrome notices");
        assert_eq!(pick(2, false), None, "it stayed behind");
        drop(std::os::unix::net::UnixListener::bind(dir.join("700-0.sock")).unwrap());
        assert_eq!(pick(1, true), None, "the host ended after the picker opened");
        assert!(!dir.join("700-0.sock").exists());
        assert_eq!(pick(1, false), Some(Choice::Opened), "the refreshed picker warned about Incognito");
        let host = std::os::unix::net::UnixListener::bind(dir.join("700-1.sock")).unwrap();
        std::thread::spawn(move || {
            for peer in host.incoming().flatten() {
                let mut ask = String::new();
                BufReader::new(&peer).read_line(&mut ask).unwrap();
                let _ = writeln!(&peer, "{}", serde_json::json!({ "ticket": null }));
            }
        });
        assert_eq!(pick(1, true), None, "a window the extension can't see, such as an Incognito one");
    }

    #[test]
    fn a_failed_pick_keeps_the_same_window_until_it_closes() {
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            os::unix::net::UnixListener,
        };

        use olo_kit::lint::{DRAWN_GUARD, Lint, drawn, nodes, own_program_with, settle, until_drawn};

        let mut scratch = None;
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::with_limit("retry-", 107 - "/olo-chrome-hosts/700-1.sock".len())).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_SOCKET", home.join("olo.sock"));
            child.env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data")).env("OLO_LANGUAGE", "de");
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        let pages = |ids: &[u64]| ids.iter().map(|&id| window(id, "google-chrome", &id.to_string(), 700, None)).collect::<Vec<_>>();
        let listener = UnixListener::bind(std::env::var_os("OLO_SOCKET").unwrap()).unwrap();
        let (send, attempts) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut lists = [pages(&[1, 2, 3, 4]), pages(&[1, 2, 3]), pages(&[2, 3]), pages(&[])].into_iter();
            for peer in listener.incoming().flatten() {
                let Some(Ok(line)) = BufReader::new(&peer).lines().next() else { continue };
                let reply = match serde_json::from_str::<Request>(&line).unwrap() {
                    Request::Activate { id } => {
                        send.send(id).unwrap();
                        Reply::Error { message: "could not activate".into() }
                    }
                    Request::ListWindows => Reply::Windows { windows: lists.next().unwrap() },
                    other => panic!("unexpected {other:?}"),
                };
                writeln!(&peer, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            }
        });

        // The host leaves after the picker first draws.
        let path = crate::host::hosts_dir().join("700-1.sock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let host = UnixListener::bind(&path).unwrap();
        let picker = olo_kit::open_window(WindowOptions::alert("Open Link", picker_width(2), m::LABEL_ROW), move |cx| {
            Chooser::new(Browser { pid: 700, dir: Default::default(), argv: vec![] }, "https://example.org/".into(), pages(&[4, 3]), Arc::new(Mutex::new(Choice::Cancel)), 0, true, cx)
        });
        settle(&picker);
        assert!(!nodes(&picker).iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Inkognitofenster"))));
        std::fs::remove_file(path).unwrap();
        drop(host);
        let key = |k: &'static str| drawn(&picker, move |cx| cx.headless_key(k)).recv_timeout(DRAWN_GUARD).unwrap();
        let refresh = |step: u64, id: u64| {
            assert_eq!(attempts.recv_timeout(DRAWN_GUARD).unwrap(), id);
            until_drawn(&picker, "the refreshed windows", move |c, _| c.generation == step);
            settle(&picker);
            nodes(&picker)
        };
        key("b");
        let ui = refresh(1, 3);
        let text = ui.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>().join(" ");
        assert!(text.contains("Inkognitofenster") && text.contains("Der Link konnte"), "{text}");
        let tiles: Vec<_> = ui.iter().filter(|n| n.role == "RadioButton").collect();
        assert_eq!(tiles.iter().map(|t| t.name.as_deref().unwrap()).collect::<Vec<_>>(), ["4", "3", "1", "2"]);
        assert_eq!(tiles[1].selected, Some(true));
        // The new third column must stay inside the alert after the Frame fits it.
        let (width, scale) = drawn(&picker, |cx| (f32::from(cx.viewport_size().width), cx.scale_factor()));
        let third = tiles[2];
        assert!(tiles[0].width >= PICTURE.0);
        let tolerance = if scale.fract() == 0.0 { 0.0 } else { 1.0 / scale };
        assert!((third.width - tiles[0].width).abs() <= tolerance, "the third preview was clipped");
        assert!(third.x + third.width <= width, "the third preview runs past {width} points");
        let at = olo_kit::point(px(third.x + third.width / 2.0), px(third.y + third.height / 2.0));
        drawn(&picker, move |cx| cx.headless_click(at)).recv_timeout(DRAWN_GUARD).unwrap();
        let ui = refresh(2, 1);
        assert!(ui.iter().any(|n| n.role == "RadioButton" && n.name.as_deref() == Some("1") && n.selected == Some(true)));
        key("enter");
        let ui = refresh(3, 1);
        assert!(drawn(&picker, |cx| f32::from(cx.viewport_size().width)) < width);
        assert!(ui.iter().filter(|n| n.role == "RadioButton").all(|n| n.selected == Some(false)));
        assert!(ui.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Öffnen") && !n.enabled));
        key("enter");
        key("up");
        settle(&picker);
        assert!(nodes(&picker).iter().any(|n| n.role == "RadioButton" && n.name.as_deref() == Some("2") && n.selected == Some(true)));
        key("left");
        settle(&picker);
        key("enter");
        let ui = refresh(4, 3);
        assert!(!ui.iter().any(|n| n.role == "RadioButton"));
        picker.close();
    }

    #[test]
    fn the_link_and_the_windows() {
        assert_eq!(link_of(&["https://example.com".into()]), Some("https://example.com"));
        assert_eq!(link_of(&["--ozone-platform=wayland".into(), "https://example.com".into()]), Some("https://example.com"));
        assert_eq!(link_of(&["--new-window".into(), "https://example.com".into()]), None);
        assert_eq!(link_of(&[]), None);
        for explicit in ["--profile-directory=Work", "--guest", "--incognito"] {
            assert_eq!(link_of(&[explicit.into(), "https://example.com".into()]), None, "{explicit}");
        }
        assert_eq!(link_of(&["file:///tmp/a.html".into()]), None, "a file goes to Chrome as it is");
        assert_eq!(link_of(&["/home/me/a.html".into()]), None);
        assert_eq!(link_of(&["https://a.example".into(), "https://b.example".into()]), None);
        let all = vec![
            window(1, "google-chrome", "Inbox - Google Chrome", 40, Some(3)),
            window(2, "google-chrome", "Docs - Google Chrome", 40, Some(0)),
            window(3, "olo.slack", "Slack", 40, Some(1)),
            window(4, "google-chrome", "DevTools - example.com", 40, Some(2)),
            window(5, "google-chrome", "Other profile - Google Chrome", 41, Some(4)),
        ];
        let got: Vec<u64> = browsers(all, Some(40)).iter().map(|w| w.id).collect();
        assert_eq!(got, [2, 1], "the browser's windows, the front one first");
        assert_eq!(short_title("Docs - Google Chrome"), "Docs");
        assert_eq!((letter(0).as_deref(), letter(25).as_deref(), letter(26)), (Some("A"), Some("Z"), None));
    }

    /// Each Chrome profile's host reports its signed-in Google account email and
    /// open windows; windows in signed-in profiles get their email as label while
    /// unsigned profiles leave the window unmatched (falling back to its title).
    #[test]
    fn window_emails_match_each_profiles_windows() {
        use std::io::{BufRead as _, Write as _};
        let scratch = crate::test_dir::with_limit("emails-", 107 - "/700-1.sock".len());
        let dir = scratch.path();
        let serve = |name: &str, reply: crate::host::ProfileWindows| {
            let listener = std::os::unix::net::UnixListener::bind(dir.join(name)).unwrap();
            let text = serde_json::to_string(&reply).unwrap();
            std::thread::spawn(move || {
                for s in listener.incoming().flatten() {
                    let mut line = String::new();
                    if std::io::BufReader::new(&s).read_line(&mut line).is_ok() {
                        let _ = (&s).write_all(format!("{text}\n").as_bytes());
                    }
                }
            });
        };
        serve(
            "700-1.sock",
            crate::host::ProfileWindows {
                email: "kim@example.org".into(),
                name: "Work".into(),
                windows: vec![crate::host::ProfileWindow { title: "ShiftUp, Inc. - Calendar".into(), width: 1200, height: 800, focused: true }],
            },
        );
        serve(
            "700-2.sock",
            crate::host::ProfileWindows {
                email: "kim.home@example.org".into(),
                name: "Personal".into(),
                windows: vec![crate::host::ProfileWindow { title: "Usage".into(), width: 1000, height: 700, focused: false }],
            },
        );
        // Unsigned / guest-like profile: empty email -> must not receive another profile's email.
        serve(
            "700-3.sock",
            crate::host::ProfileWindows {
                email: String::new(),
                name: "Local".into(),
                windows: vec![crate::host::ProfileWindow { title: "Something went wrong".into(), width: 900, height: 600, focused: false }],
            },
        );
        let wins = vec![
            window(10, "google-chrome", "Something went wrong - Google Chrome", 700, Some(0)),
            window(11, "google-chrome", "Usage - Google Chrome", 700, Some(1)),
            window(12, "google-chrome", "ShiftUp, Inc. - Calendar - Google Chrome", 700, Some(2)),
        ];
        let emails = window_emails_at(dir, 700, &wins);
        assert_eq!(emails.get(&10), None, "unsigned profile falls back to window title");
        assert_eq!(emails.get(&11).map(String::as_str), Some("kim.home@example.org"));
        assert_eq!(emails.get(&12).map(String::as_str), Some("kim@example.org"));
    }

    #[test]
    fn unpaired_and_ambiguous_tiles_keep_their_window_titles() {
        let mut private = window(1, "google-chrome", "Inbox - Google Chrome", 700, Some(0));
        private.content = Some(olo_protocol::Frame { x: 0, y: 0, width: 800, height: 600 });
        let mut regular = private.clone();
        regular.id = 2;
        regular.stack = Some(1);
        let roster = |title: &str| crate::host::ProfileWindow { title: title.into(), width: 800, height: 600, focused: false };
        let mut profile = crate::host::ProfileWindows { email: "profile@example.org".into(), name: "Regular".into(), windows: vec![roster("Inbox")] };

        let tied = match_window_emails(&[private.clone(), regular.clone()], std::slice::from_ref(&profile));
        // The extension sends the tab's own title. Here the last word
        // belongs to the page, even though it names a browser too.
        private.title = "Docs - Google Chrome".into();
        regular.title = "Docs - Chromium - Google Chrome".into();
        profile.windows[0] = roster("Docs - Chromium");
        let paired = match_window_emails(&[private.clone(), regular.clone()], std::slice::from_ref(&profile));
        assert_eq!(paired, HashMap::from([(2, "profile@example.org".into())]));
        private.title = "Private - Google Chrome".into();
        regular.title = "Inbox - Google Chrome".into();
        profile.windows[0] = roster("Inbox");
        profile.windows.push(roster("An unmatched regular title"));
        let unpaired = match_window_emails(&[private, regular], &[profile]);
        assert_eq!((tied, unpaired), (HashMap::new(), HashMap::from([(2, "profile@example.org".into())])));
    }
}
