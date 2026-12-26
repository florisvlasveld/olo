//! Private windows (`WindowInfo::private`): a program lists its window
//! private with the word `private` in the window's xdg-toplevel-tag, and
//! takes it back by leaving the word out. A time tracker and an assistant
//! read the flag from the window list, the focus events and the Overview;
//! the layout saved for the next app_server keeps no private title.
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Instant,
};

use olo_protocol::{Event, EventKind, Reply, Request, WindowInfo};

use super::{Rig, Window, isolated};
use crate::test_panels::HANG_GUARD;

impl Window {
    /// Its program sets the window's tag words to `tag`.
    fn tag(&mut self, rig: &mut Rig, tag: &str) {
        self.client.tags.as_ref().expect("the server's toplevel tags").set_toplevel_tag(&self._toplevel, tag.into());
        self.sync(rig);
    }

    /// Another window of its program, titled `title`: its dialog with
    /// `dialog`, and tagged `tag` as it is made (as the kit tags one), if
    /// given.
    fn another(
        &mut self,
        rig: &mut Rig,
        title: &str,
        dialog: bool,
        tag: Option<&str>,
    ) -> (wayland_client::protocol::wl_surface::WlSurface, super::xdg_surface::XdgSurface, super::xdg_toplevel::XdgToplevel) {
        let qh = self.queue.handle();
        let surface = self.client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = self.client.shell.as_ref().unwrap().get_xdg_surface(&surface, &qh, surface.clone());
        let toplevel = xdg.get_toplevel(&qh, ());
        if let Some(tag) = tag {
            self.client.tags.as_ref().unwrap().set_toplevel_tag(&toplevel, tag.into());
        }
        if dialog {
            toplevel.set_parent(Some(&self._toplevel));
        }
        toplevel.set_title(title.into());
        toplevel.set_app_id("olo.test.touch-0".into());
        surface.commit();
        // (Its configure answered and drawn, then that buffer taken in.)
        self.sync(rig);
        self.sync(rig);
        (surface, xdg, toplevel)
    }
}

/// What a request is answered, as the line a reader is sent: a field a
/// reader from before it would never see is still in it.
fn raw(rig: &mut Rig, request: &Request) -> String {
    let stream = UnixStream::connect(olo_protocol::socket_path().unwrap()).unwrap();
    stream.set_nonblocking(true).unwrap();
    let mut conn = BufReader::new(stream);
    serde_json::to_writer(conn.get_mut(), request).unwrap();
    conn.get_mut().write_all(b"\n").unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    let mut line = String::new();
    loop {
        rig.step();
        match conn.read_line(&mut line) {
            Ok(_) if line.ends_with('\n') => return line,
            Ok(0) => panic!("the IPC connection closed before its reply"),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}"),
        }
        assert!(Instant::now() < deadline, "hit the IPC reply hang guard");
    }
}

fn listed(rig: &mut Rig, title: &str) -> WindowInfo {
    let Reply::Windows { windows } = serde_json::from_str(&raw(rig, &Request::ListWindows)).unwrap() else { panic!("no window list") };
    windows.into_iter().find(|w| w.title == title).unwrap_or_else(|| panic!("{title} isn't listed"))
}

/// The changes a subscriber is sent, up to the first with a window
/// `matches` (the window list's ticks run meanwhile).
fn changes_until(rig: &mut Rig, subscriber: &mut BufReader<UnixStream>, matches: impl Fn(&WindowInfo) -> bool) -> Vec<Vec<WindowInfo>> {
    let deadline = Instant::now() + HANG_GUARD;
    let (mut changes, mut line) = (Vec::new(), String::new());
    loop {
        rig.state.tick();
        rig.step();
        match subscriber.read_line(&mut line) {
            Ok(_) if line.ends_with('\n') => {
                let Reply::Event { event: Event::WindowsChanged { windows } } = serde_json::from_str(&std::mem::take(&mut line)).unwrap() else { continue };
                let done = windows.iter().any(&matches);
                changes.push(windows);
                if done {
                    return changes;
                }
            }
            Ok(0) => panic!("the subscription closed"),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}"),
        }
        assert!(Instant::now() < deadline, "hit the hang guard waiting for a window change: {changes:?}");
    }
}

/// A window tagged `private` is listed private to every reader from
/// the change that tags it, its dialogs with it, and the focus's
/// followers hear the focused window turn private and back without a
/// change of focus. A tracker that names windows by title gets the new
/// title and the flag in one change, never the title first. Untagged, it
/// is listed as before; `private: false` is written out, so a reader can
/// tell a window that isn't private from an app_server too old to say.
#[test]
fn a_private_tag_reaches_every_reader_of_the_window_list() {
    isolated("input_handler::touch_input_tests::private_tests::a_private_tag_reaches_every_reader_of_the_window_list", || {
        let mut rig = Rig::start();
        let mut tracker = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::Focus] });
        let mut deskbar = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::Windows] });
        let mut notes = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        rig.state.focus_window(&element);
        changes_until(&mut rig, &mut tracker, |w| w.title == "Amber" && w.focused && !w.private);
        assert!(raw(&mut rig, &Request::ListWindows).contains(r#""private":false"#), "a window that isn't private says so");

        // A new title and the tag together: no change carries the title
        // without the flag.
        notes._toplevel.set_title("Bank statement".into());
        notes._surface.commit();
        notes.tag(&mut rig, "private");
        let titled = |w: &WindowInfo| w.title == "Bank statement";
        for subscriber in [&mut tracker, &mut deskbar] {
            let changes = changes_until(&mut rig, subscriber, |w| titled(w) && w.private);
            assert!(changes.iter().flatten().all(|w| !titled(w) || w.private), "the new title came before the flag: {changes:?}");
        }
        assert!(listed(&mut rig, "Bank statement").private);

        // Its words without `private`: the focus's follower hears it
        // turn back, the focus unchanged.
        notes.tag(&mut rig, "olo-test");
        changes_until(&mut rig, &mut tracker, |w| titled(w) && w.focused && !w.private);
        assert!(!listed(&mut rig, "Bank statement").private);

        // Its dialog is private with it.
        notes.tag(&mut rig, "olo-test private");
        let _dialog = notes.another(&mut rig, "Export", true, None);
        assert!(listed(&mut rig, "Export").private, "a private window's dialog isn't private");

        // A window tagged as it is made is private from its first listing.
        let _vault = notes.another(&mut rig, "Vault", false, Some("private"));
        let changes = changes_until(&mut rig, &mut deskbar, |w| w.title == "Vault");
        assert!(changes.iter().flatten().all(|w| w.title != "Vault" || w.private), "a window tagged private as it was made was listed public: {changes:?}");

        // The Overview says so too.
        rig.state.open_overview();
        let Reply::Overview { overview } = serde_json::from_str(&raw(&mut rig, &Request::Overview { show: None, app: None })).unwrap() else { panic!("no overview") };
        assert!(overview.windows.iter().any(|w| w.title == "Bank statement" && w.private), "{:?}", overview.windows);
    });
}

/// The layout saved for the next app_server (at an upgrade, or a restart)
/// keeps no private window's title, where the window list's others are
/// kept by theirs.
#[test]
fn a_private_title_stays_out_of_the_saved_layout() {
    let case = "input_handler::touch_input_tests::private_tests::a_private_title_stays_out_of_the_saved_layout";
    crate::test_panels::isolated_with_env(case, &[("WAYLAND_DISPLAY", "wayland-private")], || {
        let mut rig = Rig::start();
        let mut statement = Window::framed(&mut rig, 0);
        let _other = Window::framed(&mut rig, 2);
        statement.title(&mut rig, "Bank statement");
        statement.tag(&mut rig, "private");
        for window in rig.state.all_windows() {
            window.meta().placed.set(true);
        }
        rig.state.tick();
        rig.state.save_layout();
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").unwrap();
        let saved: String = std::fs::read_dir(runtime).unwrap().filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok()).collect();
        assert!(saved.contains("\"Blue\""), "the layout wasn't saved where it was looked for");
        assert!(!saved.contains("Bank statement"), "a private window's title was saved");
    });
}

/// A window the person made private stays private, whatever its app or an
/// agent says, until they take the mark away; an app on their Always
/// private list is private from its first listing, and the list's change
/// reaches the window at once. The mark is kept when app_server is
/// replaced (an upgrade, a restart).
#[test]
fn a_window_the_person_made_private_stays_private_whatever_its_app_says() {
    isolated("input_handler::touch_input_tests::private_tests::a_window_the_person_made_private_stays_private_whatever_its_app_says", || {
        let mut rig = Rig::start();
        let mut tracker = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::Focus] });
        let mut notes = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        let id = element.id();
        rig.state.focus_window(&element);
        changes_until(&mut rig, &mut tracker, |w| w.title == "Amber" && w.focused && !w.private);
        let (palette, _) = crate::ipc::Conn::test_pair();
        palette.test_peer(Some(1), true);
        let (app, _) = crate::ipc::Conn::test_pair();
        app.test_peer(Some(2), false);
        let ask = |rig: &mut Rig, conn: &std::rc::Rc<crate::ipc::Conn>, private: bool| rig.state.handle_ipc(Request::MarkWindowPrivate { id, private }, conn);

        // Its app tags it, the person marks it (the focus's follower
        // hears it at once), and the app's own word goes: still private.
        notes.tag(&mut rig, "private");
        assert!(matches!(ask(&mut rig, &palette, true), Some(Reply::Ok)));
        changes_until(&mut rig, &mut tracker, |w| w.id == id && w.private && w.marked_private);
        notes.tag(&mut rig, "");
        assert!(listed(&mut rig, "Amber").private, "the app's tag taken away made the person's private window public");

        // Neither the app nor an agent takes the person's mark away.
        assert!(matches!(ask(&mut rig, &app, false), Some(Reply::Error { .. })));
        assert!(listed(&mut rig, "Amber").private, "a program other than the window menu took the person's mark away");

        // Kept over a new app_server, as the window comes back.
        element.meta().placed.set(true);
        let saved = rig.state.placement_of(&element, None).unwrap();
        drop((notes, tracker, element, ask));
        drop(rig);
        let mut rig = Rig::start();
        let mut tracker = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::Focus] });
        rig.state.layout = vec![crate::layout::Placement { client: None, ..saved }];
        let _notes = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        let id = element.id();
        assert!(listed(&mut rig, "Amber").private, "the person's mark was lost with the app_server it was made in");

        // The window menu takes it away: the focus's follower hears it.
        rig.state.focus_window(&element);
        assert!(matches!(rig.state.handle_ipc(Request::MarkWindowPrivate { id, private: false }, &palette), Some(Reply::Ok)));
        changes_until(&mut rig, &mut tracker, |w| w.id == id && w.focused && !w.private);

        // Its app put on the Always private list: private at once, and
        // an older Preferences' save, which has no list, keeps it.
        let mut settings = rig.state.settings.clone();
        settings.always_private = Some(vec!["olo.test.touch-0".into()]);
        rig.state.set_settings(settings);
        changes_until(&mut rig, &mut tracker, |w| w.id == id && w.private && !w.marked_private);
        let mut older = serde_json::to_value(&rig.state.settings).unwrap();
        older.as_object_mut().unwrap().remove("always_private");
        rig.state.set_settings(serde_json::from_value(older).unwrap());
        assert!(listed(&mut rig, "Amber").private, "a save from a Preferences built before the list emptied it");

        // Taken off the list: public again.
        let mut settings = rig.state.settings.clone();
        settings.always_private = Some(Vec::new());
        rig.state.set_settings(settings);
        changes_until(&mut rig, &mut tracker, |w| w.id == id && !w.private);
    });
}
