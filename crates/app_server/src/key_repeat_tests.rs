//! Keys held through an Agent Screen's viewer, which makes their repeats
//! itself (`Request::OwnRepeats`, key_repeat.rs): the window gets the
//! repeats the viewer sends on, and none from app_server's timer, however
//! late a release comes. Driven through IPC, as the viewer drives a
//! screen, into a window whose keyboard takes app_server's repeats.

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use olo_protocol::{
    Reply, Request, SyntheticEvent as Input,
    shortcuts::{KeyboardProfile, Platform},
};

use super::touch_input_tests::Window;
use crate::{
    ipc::Conn,
    test_panels::{Rig, isolated},
};

const A: u32 = 30;
const B: u32 = 48;
const LEFTMETA: u32 = 125;
const LEFT: u32 = 105;
const HOME: u32 = 102;

fn send(rig: &mut Rig, conn: &Rc<Conn>, events: Vec<Input>) {
    assert_eq!(rig.state.handle_ipc(Request::Synthetic { events }, conn), Some(Reply::Ok));
}

fn key(key: u32, pressed: bool) -> Input {
    Input::Key { key, pressed }
}

/// A key the viewer holds is never repeated by the timer, which counted
/// from the press and typed the key again when its release was held up
/// past the repeat delay (a viewer stalled 0.6 s typed one press 14
/// times). Each repeat the viewer sends while it holds the key is one
/// repeat; another connection's, or one after the release, types nothing.
/// Another connection's key repeats by the timer, while the viewer is
/// there and after it has gone.
#[test]
fn a_viewers_held_key_repeats_only_when_the_viewer_says() {
    isolated("input_handler::key_repeat_tests::a_viewers_held_key_repeats_only_when_the_viewer_says", || {
        let mut rig = Rig::start();
        let mut window = Window::framed_taking_repeats(&mut rig, 0);
        let element = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&element);
        let (viewer, _viewer_end) = Conn::test_pair();
        for request in [Request::OwnInput, Request::OwnRepeats] {
            assert_eq!(rig.state.handle_ipc(request, &viewer), Some(Reply::Ok));
        }
        let (tool, _tool_end) = Conn::test_pair();

        // A held, its release twice the repeat delay late: typed once.
        let delay = Duration::from_millis(rig.state.settings.keyboard.repeat_delay_ms as u64);
        send(&mut rig, &viewer, vec![key(A, true)]);
        let pressed = Instant::now();
        rig.until("the wait past the repeat delay never ended", |_| pressed.elapsed() > 2 * delay);
        send(&mut rig, &viewer, vec![key(A, false)]);
        assert_eq!(window.take_strokes(&mut rig), [(A, true), (A, false)]);
        assert_eq!(window.take_repeats(&mut rig), Vec::<u32>::new(), "app_server's timer repeated the key the viewer held");

        // Each repeat the viewer sends is one repeat; another connection's,
        // and one after the release, are none.
        send(&mut rig, &viewer, vec![key(A, true)]);
        for _ in 0..3 {
            send(&mut rig, &viewer, vec![Input::Repeat { key: A }]);
            assert_eq!(window.take_repeats(&mut rig), [A], "the viewer's repeat didn't reach the window as one repeat");
        }
        send(&mut rig, &tool, vec![Input::Repeat { key: A }]);
        assert_eq!(window.take_repeats(&mut rig), Vec::<u32>::new(), "another connection repeated the viewer's key");
        send(&mut rig, &viewer, vec![key(A, false), Input::Repeat { key: A }]);
        assert_eq!(window.take_repeats(&mut rig), Vec::<u32>::new(), "a repeat after the release typed the key");

        // A key the keymap sends on as another repeats as that one when
        // the viewer repeats the key it pressed. In the Mac profile a
        // window that isn't one of Olo's apps gets ⌘← as Home (Olo's apps
        // take ⌘ arrows themselves), and a held ⌘← keeps moving there
        // through a viewer too.
        let mut settings = rig.state.settings.clone();
        settings.keyboard.profile = KeyboardProfile::builtin(Platform::Mac);
        rig.state.set_settings(settings);
        window.app_id(&mut rig, "org.example.Editor");
        send(&mut rig, &viewer, vec![key(LEFTMETA, true), key(LEFT, true)]);
        assert!(window.take_strokes(&mut rig).contains(&(HOME, true)), "⌘← didn't reach the window as Home");
        send(&mut rig, &viewer, vec![Input::Repeat { key: LEFT }]);
        assert_eq!(window.take_repeats(&mut rig), [HOME], "the viewer's repeat of ⌘← didn't repeat Home");
        send(&mut rig, &viewer, vec![key(LEFT, false), key(LEFTMETA, false)]);
        window.take_strokes(&mut rig);

        // Another connection's key repeats by the timer, with the viewer
        // there and after it has gone.
        for gone in [false, true] {
            if gone {
                rig.state.ipc_closed(&viewer);
            }
            send(&mut rig, &tool, vec![key(B, true)]);
            rig.until("another connection's held key never repeated", |rig| window.take_repeats(rig).contains(&B));
            send(&mut rig, &tool, vec![key(B, false)]);
            // (Those sent before the release.)
            window.take_repeats(&mut rig);
        }
    });
}
