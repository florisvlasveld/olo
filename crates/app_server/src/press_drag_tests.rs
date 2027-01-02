//! A window dragged from inside with the drag key held (Preferences ▸
//! Windows ▸ Dragging a Window), driven through the same input path as
//! the IPC's synthetic events: where its top may go, where it comes back
//! out of a tile or a zoom, and what happens when it is put away while
//! the press is still down. And the zoom it comes out of: however the
//! glide into or out of it ends, its app is told it's resized no longer,
//! is never given the zoom's size as its own, and is zoomed on the
//! display it was gliding to. And a window's edge taken by a press just
//! outside its frame.
use super::touch_input_tests::{Touch, Window};
use crate::{
    input_thread::{Button, Dev, Ev, Threaded, test_device, test_touch_device},
    shell::{PointerResizeSurfaceGrab, WindowElement},
    test_panels::{HEIGHT, Rig, TestBackend, WIDTH, isolated, isolated_with_env},
    touch_screens::TouchDevice,
};
use olo_protocol::{DragKey, Frame, OutputConfig, Request, SyntheticEvent as Input, Tile, TilingLayout, WindowingMode};
use smithay::{
    backend::input::DeviceCapability,
    input::pointer::{CursorIcon, CursorImageStatus},
    utils::{Logical, Point, Rectangle},
};
use std::time::Duration;
use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;

const ALT: u32 = 56;
const ESC: u32 = 1;
const Q: u32 = 16;
const J: u32 = 36;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const COMMAND: u32 = 125;
const TAB: u32 = 15;

fn input(rig: &mut Rig, event: Input) {
    assert!(rig.state.synthetic_input(event), "the synthetic input was taken");
}

fn to(rig: &mut Rig, x: f64, y: f64) {
    input(rig, Input::Move { x, y });
}

fn button(rig: &mut Rig, button: u32, pressed: bool) {
    input(rig, Input::Button { button, pressed });
}

/// Alt held, and the left button pressed at `from`.
fn press_with_alt(rig: &mut Rig, from: (f64, f64)) {
    input(rig, Input::Key { key: ALT, pressed: true });
    to(rig, from.0, from.1);
    button(rig, BTN_LEFT, true);
}

fn let_go(rig: &mut Rig) {
    button(rig, BTN_LEFT, false);
    input(rig, Input::Key { key: ALT, pressed: false });
}

/// A framed window that draws the size it is asked, placed at `frame`,
/// with Alt as the drag key.
fn framed_at(rig: &mut Rig, frame: Frame) -> (Window, WindowElement) {
    let app = Window::framed(rig, 0);
    placed(rig, app, 0, frame)
}

/// `app`, the `n`th test window, drawing the size it is asked and
/// placed at `frame`, with Alt as the drag key.
fn placed(rig: &mut Rig, mut app: Window, n: i32, frame: Frame) -> (Window, WindowElement) {
    rig.state.settings.keyboard.drag_windows = Some(DragKey::Alt);
    app.follow_sizes(rig);
    let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == format!("olo.test.touch-{n}")).unwrap();
    window.meta().placed.set(true);
    rig.request_ok(Request::Place { id: window.id(), frame });
    settle(rig, &mut app, &window);
    (app, window)
}

/// Its glide landed and the size it was asked drawn.
fn settle(rig: &mut Rig, app: &mut Window, window: &WindowElement) {
    rig.state.glide_finish(window);
    app.sync(rig);
    app.sync(rig);
}

fn frame(rig: &Rig, window: &WindowElement) -> Rectangle<i32, Logical> {
    rig.state.space.element_geometry(window).expect("the window is on screen")
}

fn top(rig: &Rig, window: &WindowElement) -> Point<i32, Logical> {
    rig.state.space.element_location(window).expect("the window is on screen")
}

#[test]
fn a_drag_from_inside_keeps_the_window_top_on_the_display() {
    isolated("input_handler::press_drag_tests::a_drag_from_inside_keeps_the_window_top_on_the_display", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        assert_eq!(top(&rig, &window), (100, 60).into());

        // Already above the display (its app or an agent put it there),
        // it comes down to the top as soon as it moves.
        rig.state.space.map_element(window.clone(), (100, -50), false);
        press_with_alt(&mut rig, (250.0, 100.0));
        to(&mut rig, 250.0, 110.0);
        assert_eq!(top(&rig, &window), (100, 0).into(), "a window above the display comes down to its top");
        to(&mut rig, 250.0, 200.0);
        assert_eq!(top(&rig, &window), (100, 50).into());
        let_go(&mut rig);

        // Dragged up past the top, its tab stops there while the pointer
        // goes on, and the window comes away again only once the pointer
        // is back where it took hold.
        press_with_alt(&mut rig, (250.0, 150.0));
        to(&mut rig, 250.0, 0.0);
        assert_eq!(top(&rig, &window), (100, 0).into(), "its tab stays on the display");
        to(&mut rig, 250.0, 100.0);
        assert_eq!(top(&rig, &window), (100, 0).into(), "the pointer isn't back where it took hold");
        to(&mut rig, 250.0, 160.0);
        assert_eq!(top(&rig, &window), (100, 60).into());
        let_go(&mut rig);

        // With a display directly above the pointer, it may go up onto it.
        // Beside that display, over a panel with nothing above it, its top
        // stays on the panel. (Set above the first panel as Displays sets
        // it, the arrangement moves down, the window with its panel.)
        let above = rig.attach_sized("DP-1", 640, 480);
        rig.request_ok(Request::ConfigureOutput { mode_preview: None, name: "DP-1".into(), config: OutputConfig { position: Some((0, -480)), ..OutputConfig::default() } });
        let geometry = |rig: &Rig, o: &smithay::output::Output| rig.state.space.output_geometry(o).unwrap();
        let (first, second, over) = (geometry(&rig, &rig.panels[0]), geometry(&rig, &rig.panels[1]), geometry(&rig, &above));
        assert!(over.loc.y + over.size.h == first.loc.y && over.loc.x == first.loc.x && second.loc.y == first.loc.y, "DP-1 is above the first panel: {over:?} {first:?} {second:?}");
        let at = top(&rig, &window);
        assert_eq!(at, first.loc + Point::from((100, 60)), "the window went with its panel");
        press_with_alt(&mut rig, (f64::from(at.x + 150), f64::from(at.y + 100)));
        to(&mut rig, f64::from(at.x + 150), f64::from(first.loc.y + 10));
        assert_eq!(top(&rig, &window), (at.x, first.loc.y - 90).into(), "up onto the display above the pointer");
        to(&mut rig, f64::from(second.loc.x + 160), f64::from(first.loc.y + 10));
        assert_eq!(top(&rig, &window), (second.loc.x + 10, second.loc.y).into(), "nothing lies above the pointer on the second panel");
        let_go(&mut rig);
    });
}

#[test]
fn resizing_from_inside_keeps_the_top_in_reach_and_the_bottom_fixed() {
    isolated("input_handler::press_drag_tests::resizing_from_inside_keeps_the_top_in_reach_and_the_bottom_fixed", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let before = frame(&rig, &window);
        rig.state.settings.keyboard.drag_windows = Some(DragKey::Super);
        input(&mut rig, Input::Key { key: COMMAND, pressed: true });
        to(&mut rig, 250.0, 110.0);
        button(&mut rig, BTN_RIGHT, true);
        assert!(resizing_by_pointer(&rig));
        for (y, top) in [(0.0, 0), (50.0, 0), (80.0, 30)] {
            to(&mut rig, 250.0, y);
            drawn(&mut rig, &mut app, &window);
            let now = frame(&rig, &window);
            assert_eq!((now.loc.y, now.loc.y + now.size.h), (top, before.loc.y + before.size.h));
        }
        button(&mut rig, BTN_RIGHT, false);
        input(&mut rig, Input::Key { key: COMMAND, pressed: false });
    });
}

/// The pointer at `at` is as far across and down `frame` as `share` says,
/// to the point.
fn keeps_share(frame: Rectangle<i32, Logical>, at: (f64, f64), share: (f64, f64), what: &str) {
    let across = at.0 - f64::from(frame.loc.x) - share.0 * f64::from(frame.size.w);
    let down = at.1 - f64::from(frame.loc.y) - share.1 * f64::from(frame.size.h);
    assert!(across.abs() <= 1.0 && down.abs() <= 1.0, "{what}: the pointer at {at:?} is off its place on {frame:?} by ({across}, {down})");
}

/// A press at about (½, ¾) of `window` where it is now, and a drag of 10
/// points: where the pointer is, and its share of the frame it was on.
fn drag_from_inside(rig: &mut Rig, window: &WindowElement) -> ((f64, f64), (f64, f64)) {
    let from = frame(rig, window);
    let pressed = (f64::from(from.loc.x + from.size.w / 2), f64::from(from.loc.y + from.size.h * 3 / 4));
    let share = ((pressed.0 - f64::from(from.loc.x)) / f64::from(from.size.w), (pressed.1 - f64::from(from.loc.y)) / f64::from(from.size.h));
    press_with_alt(rig, pressed);
    let at = (pressed.0 + 10.0, pressed.1 + 10.0);
    to(rig, at.0, at.1);
    (at, share)
}

#[test]
fn a_drag_from_inside_out_of_a_tile_or_zoom_keeps_the_pointer_on_the_window() {
    isolated("input_handler::press_drag_tests::a_drag_from_inside_out_of_a_tile_or_zoom_keeps_the_pointer_on_the_window", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = frame(&rig, &window).size;

        rig.state.tile_window(&window, Tile::Left);
        settle(&mut rig, &mut app, &window);
        assert_ne!(frame(&rig, &window).size, own, "tiled into the left half");
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "out of the tile, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a tile");
        let_go(&mut rig);

        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "zoomed");
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "out of the zoom, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a zoom");
        let_go(&mut rig);

        // With the guide off for moves, a drag does the same, the guide
        // just not shown.
        rig.state.settings.tiling.snap = false;
        rig.state.tile_window(&window, Tile::Left);
        settle(&mut rig, &mut app, &window);
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(rig.state.snap_info().window, None, "no guide shown");
        assert_eq!(frame(&rig, &window).size, own, "out of the tile with the guide off, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a tile with the guide off");
        let_go(&mut rig);

        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "zoomed");
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "out of the zoom with the guide off, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a zoom with the guide off");
        let_go(&mut rig);
    });
}

#[test]
fn a_window_put_away_before_its_edge_drag_starts_is_left_alone() {
    isolated("input_handler::press_drag_tests::a_window_put_away_before_its_edge_drag_starts_is_left_alone", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        window.meta().placed.set(true);
        let at = frame(&rig, &window);
        // On its frame's left edge, halfway down: the resize begins once
        // the press has been handled (`start_resize`).
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        // Put away in the same dispatch, before the resize begins, as an
        // agent's request read with the press would.
        let (conn, _peer) = crate::ipc::Conn::test_pair();
        rig.state.handle_ipc(Request::Minimize { id: window.id() }, &conn);
        rig.step();
        assert!(window.meta().minimized.get() && rig.state.space.element_location(&window).is_none(), "the window stays put away");
        let resizing = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false);
        assert!(!resizing, "no resize began on a window that is away");
        button(&mut rig, BTN_LEFT, false);
        assert!(!rig.state.pointer.is_grabbed(), "the release ends the press");

        // Put away and back before the deferred resize, or the move by its
        // tab, begins: neither begins, and the pointer takes nothing along.
        rig.state.restore(&window);
        app.follow_sizes(&mut rig);
        rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 100, y: 60, width: 300, height: 200 } });
        settle(&mut rig, &mut app, &window);
        for what in ["a resize", "a move"] {
            let at = frame(&rig, &window);
            let from = if what == "a resize" {
                (f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2))
            } else {
                let tab = window.decoration().tab_layout(&window.window_label(), window.content_size());
                (f64::from(at.loc.x + tab.x + tab.width / 2), f64::from(at.loc.y + 8))
            };
            to(&mut rig, from.0, from.1);
            button(&mut rig, BTN_LEFT, true);
            // (In the press's own dispatch, as in the first part: the
            // deferred start runs at the next step.)
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            rig.state.handle_ipc(Request::Minimize { id: window.id() }, &conn);
            rig.state.restore(&window);
            rig.step();
            settle(&mut rig, &mut app, &window);
            let back = frame(&rig, &window);
            let held = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>() || g.is::<crate::shell::PointerMoveSurfaceGrab<TestBackend>>()).unwrap_or(false);
            to(&mut rig, from.0 - 40.0, from.1 + 30.0);
            to(&mut rig, from.0 - 60.0, from.1 + 40.0);
            settle(&mut rig, &mut app, &window);
            assert!(!held, "{what} began on a window put away and back");
            assert_eq!(frame(&rig, &window), back, "{what}: the pointer took along a window put away and back");
            button(&mut rig, BTN_LEFT, false);
            assert!(!rig.state.pointer.is_grabbed(), "{what}: the release ends the press");
        }
    });
}

#[test]
fn a_window_put_away_while_it_is_dragged_stays_away() {
    isolated("input_handler::press_drag_tests::a_window_put_away_while_it_is_dragged_stays_away", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        // Another app's window on the second panel, under the pointer
        // when the drag is let go.
        let mut other = Window::framed(&mut rig, 1);
        other.take_buttons(&mut rig);
        press_with_alt(&mut rig, (250.0, 150.0));
        to(&mut rig, 290.0, 170.0);
        assert_eq!(top(&rig, &window), (140, 80).into(), "the drag moves it");
        rig.request_ok(Request::Minimize { id: window.id() });
        to(&mut rig, 800.0, 200.0);
        to(&mut rig, 820.0, 220.0);
        assert!(window.meta().minimized.get(), "minimized");
        assert_eq!(rig.state.space.element_location(&window), None, "the drag doesn't bring it back");
        let_go(&mut rig);
        assert!(!rig.state.pointer.is_grabbed(), "letting go ends the press");
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");
        rig.state.restore(&window);
        assert_eq!(top(&rig, &window), (140, 80).into(), "restored where it was put away");

        // Restored while the press is still down, it stays where it is:
        // the drag was over when it went.
        press_with_alt(&mut rig, (290.0, 170.0));
        to(&mut rig, 300.0, 180.0);
        assert_eq!(top(&rig, &window), (150, 90).into());
        rig.request_ok(Request::Minimize { id: window.id() });
        to(&mut rig, 310.0, 190.0);
        rig.state.restore(&window);
        to(&mut rig, 400.0, 300.0);
        assert_eq!(top(&rig, &window), (150, 90).into(), "the drag doesn't take it up again");
        let_go(&mut rig);
        assert_eq!(top(&rig, &window), (150, 90).into());

        // The right button resizes. Put away, its resize ends there, the
        // release reaches no other window, and once restored it doesn't
        // follow the pointer.
        let at = frame(&rig, &window);
        input(&mut rig, Input::Key { key: ALT, pressed: true });
        to(&mut rig, f64::from(at.loc.x + at.size.w - 20), f64::from(at.loc.y + at.size.h - 20));
        button(&mut rig, BTN_RIGHT, true);
        to(&mut rig, f64::from(at.loc.x + at.size.w + 20), f64::from(at.loc.y + at.size.h + 20));
        rig.request_ok(Request::Minimize { id: window.id() });
        to(&mut rig, 800.0, 200.0);
        assert_eq!(rig.state.space.element_location(&window), None, "still away");
        rig.state.restore(&window);
        let back = frame(&rig, &window);
        to(&mut rig, 820.0, 300.0);
        assert_eq!(frame(&rig, &window), back, "the resize doesn't take it up again");
        button(&mut rig, BTN_RIGHT, false);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        assert!(!rig.state.pointer.is_grabbed(), "letting go ends the press");
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");

        // Put away and back before the pointer moves again: the move and
        // the resize are over all the same.
        settle(&mut rig, &mut app, &window);
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, middle);
        to(&mut rig, middle.0 + 10.0, middle.1 + 10.0);
        let held = top(&rig, &window);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        to(&mut rig, middle.0 + 80.0, middle.1 + 60.0);
        assert_eq!(top(&rig, &window), held, "back before the pointer moved, the drag doesn't take it up again");
        let_go(&mut rig);
        let at = frame(&rig, &window);
        let corner = (f64::from(at.loc.x + at.size.w - 20), f64::from(at.loc.y + at.size.h - 20));
        input(&mut rig, Input::Key { key: ALT, pressed: true });
        to(&mut rig, corner.0, corner.1);
        button(&mut rig, BTN_RIGHT, true);
        to(&mut rig, corner.0 + 20.0, corner.1 + 20.0);
        settle(&mut rig, &mut app, &window);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        settle(&mut rig, &mut app, &window);
        let back = frame(&rig, &window);
        to(&mut rig, corner.0 + 60.0, corner.1 + 50.0);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), back, "back before the pointer moved, the resize doesn't take it up again");
        button(&mut rig, BTN_RIGHT, false);
        input(&mut rig, Input::Key { key: ALT, pressed: false });

        // Escape with the window away, the pointer over the other window:
        // the press stays in hand till it's let go, and neither Escape nor
        // the release reaches the other window.
        let at = frame(&rig, &window);
        press_with_alt(&mut rig, (f64::from(at.loc.x + 40), f64::from(at.loc.y + 40)));
        to(&mut rig, 800.0, 200.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        rig.request_ok(Request::Minimize { id: window.id() });
        other.take_buttons(&mut rig);
        other.take_keys(&mut rig);
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert!(rig.state.pointer.is_grabbed(), "Escape doesn't end a press the person still holds");
        button(&mut rig, BTN_LEFT, false);
        assert!(!rig.state.pointer.is_grabbed(), "letting go ends the press");
        assert!(other.take_buttons(&mut rig).is_empty(), "after Escape, the release reached the window under the pointer");
        assert!(!other.take_keys(&mut rig).contains(&ESC), "Escape reached the other window");
        assert_eq!(rig.state.space.element_location(&window), None, "still away");
    });
}

/// `(x, y)` on the first panel, as its touch screen reports it.
fn on_screen(x: f64, y: f64) -> (f64, f64) {
    (x / f64::from(WIDTH), y / f64::from(HEIGHT))
}

#[test]
fn a_window_is_resized_by_one_device_at_a_time() {
    isolated("input_handler::press_drag_tests::a_window_is_resized_by_one_device_at_a_time", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        let at = frame(&rig, &window);

        // A finger on it asks for a resize, as an app's own edge does. The
        // pointer on its frame's edge then begins no second one.
        let (fx, fy) = on_screen(250.0, 150.0);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_resize(&mut rig, ResizeEdge::BottomRight);
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let second = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false);
        let (fx, fy) = on_screen(270.0, 170.0);
        rig.motion(&screen, Some(0), fx, fy);
        to(&mut rig, f64::from(at.loc.x - 10), f64::from(at.loc.y + at.size.h / 2));

        // Put away with both still down, then both moved and let go.
        rig.request_ok(Request::Minimize { id: window.id() });
        let (fx, fy) = on_screen(290.0, 190.0);
        rig.motion(&screen, Some(0), fx, fy);
        to(&mut rig, f64::from(at.loc.x - 20), f64::from(at.loc.y + at.size.h / 2));
        rig.up(&screen, Some(0));
        button(&mut rig, BTN_LEFT, false);
        assert!(!second, "a second device began a resize of a window already being resized");
        assert_eq!(rig.state.space.element_location(&window), None, "still away");

        // Back, its edge resizes again.
        rig.state.restore(&window);
        settle(&mut rig, &mut app, &window);
        let at = frame(&rig, &window);
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let resizing = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false);
        button(&mut rig, BTN_LEFT, false);
        assert!(resizing, "its edge resizes once the first resize is over");
    });
}

#[test]
fn a_window_put_away_mid_drag_takes_no_place_from_the_guide() {
    isolated("input_handler::press_drag_tests::a_window_put_away_mid_drag_takes_no_place_from_the_guide", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let other_app = Window::framed(&mut rig, 2);
        let (mut other_app, other) = placed(&mut rig, other_app, 2, Frame { x: 320, y: 220, width: 280, height: 200 });
        let theirs = frame(&rig, &other);
        // Taken by the drag key, then held by the button alone, as a drag
        // by the tab is: the guide takes its letters.
        press_with_alt(&mut rig, (190.0, 140.0));
        to(&mut rig, 230.0, 160.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        let pads = rig.state.snap_info().pads;
        assert!(pads.iter().any(|p| p.letter == "J" && p.place == format!("Window {}", other.id())), "the other window to swap with: {pads:?}");
        other_app.take_keys(&mut rig);

        // Put away before the pointer moves again, then J.
        rig.request_ok(Request::Minimize { id: window.id() });
        input(&mut rig, Input::Key { key: J, pressed: true });
        input(&mut rig, Input::Key { key: J, pressed: false });
        assert_eq!(rig.state.snap_info().window, None, "the guide went with the window");
        button(&mut rig, BTN_LEFT, false);
        settle(&mut rig, &mut other_app, &other);
        assert_eq!(frame(&rig, &other), theirs, "the other window stays where it was");
        assert_eq!(rig.state.space.element_location(&window), None, "still away");
        assert!(other_app.take_keys(&mut rig).contains(&J), "J reached the window with the keyboard");

        // Put away and back with no frame between, then J.
        rig.state.restore(&window);
        let at = frame(&rig, &window);
        press_with_alt(&mut rig, (f64::from(at.loc.x + 150), f64::from(at.loc.y + 100)));
        to(&mut rig, f64::from(at.loc.x + 190), f64::from(at.loc.y + 120));
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        let pads = rig.state.snap_info().pads;
        assert!(pads.iter().any(|p| p.letter == "J"), "the other window to swap with: {pads:?}");
        let held = frame(&rig, &window);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        input(&mut rig, Input::Key { key: J, pressed: true });
        input(&mut rig, Input::Key { key: J, pressed: false });
        assert_eq!(rig.state.snap_info().window, None, "the guide went as the window went");
        button(&mut rig, BTN_LEFT, false);
        settle(&mut rig, &mut other_app, &other);
        assert_eq!(frame(&rig, &other), theirs, "back before a frame, the other window stays where it was");
        assert_eq!(frame(&rig, &window), held, "back before a frame, the window stays where it was");
    });
}

#[test]
fn a_window_put_away_while_a_finger_drags_it_hears_no_more() {
    isolated("input_handler::press_drag_tests::a_window_put_away_while_a_finger_drags_it_hears_no_more", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 20, y: 20, width: 300, height: 200 });
        let other_app = Window::framed_touch(&mut rig, 2);
        let (mut other_app, _other) = placed(&mut rig, other_app, 2, Frame { x: 340, y: 240, width: 280, height: 200 });
        for (asked, moved_meanwhile) in [("a move", true), ("a resize", true), ("a move", false), ("a resize", false)] {
            let asked = if moved_meanwhile { asked.to_string() } else { format!("{asked} put away and back before the finger moved") };
            let start = frame(&rig, &window).loc;
            let (fx, fy) = on_screen(f64::from(start.x + 150), f64::from(start.y + 100));
            rig.down(&screen, Some(0), fx, fy);
            if asked.starts_with("a move") {
                app.ask_move(&mut rig);
            } else {
                app.ask_resize(&mut rig, ResizeEdge::BottomRight);
            }
            let (fx, fy) = on_screen(f64::from(start.x + 180), f64::from(start.y + 130));
            rig.motion(&screen, Some(0), fx, fy);
            app.take_touch(&mut rig);
            other_app.take_touch(&mut rig);

            // Put away with the finger still down, which goes on over the
            // other window.
            rig.request_ok(Request::Minimize { id: window.id() });
            if moved_meanwhile {
                for (x, y) in [(480.0, 340.0), (500.0, 360.0)] {
                    let (fx, fy) = on_screen(x, y);
                    rig.motion(&screen, Some(0), fx, fy);
                }
                let heard = app.take_touch(&mut rig);
                assert!(!heard.iter().any(|t| matches!(t, Touch::Motion(_))), "{asked}: the window away heard the finger move: {heard:?}");
                assert!(other_app.take_touch(&mut rig).is_empty(), "{asked}: the window under the finger heard it");
            }

            // Restored with the finger still down, it stays as it is.
            rig.state.restore(&window);
            settle(&mut rig, &mut app, &window);
            let back = frame(&rig, &window);
            let (fx, fy) = on_screen(520.0, 380.0);
            rig.motion(&screen, Some(0), fx, fy);
            settle(&mut rig, &mut app, &window);
            assert_eq!(frame(&rig, &window), back, "{asked}: the finger doesn't take it up again");
            rig.up(&screen, Some(0));
            let heard = app.take_touch(&mut rig);
            assert!(matches!(heard.as_slice(), [Touch::Up(_)]), "{asked}: lifting the finger ends its touch: {heard:?}");
        }
    });
}

#[test]
fn a_bundle_tab_held_while_its_window_is_put_away_opens_nothing() {
    isolated("input_handler::press_drag_tests::a_bundle_tab_held_while_its_window_is_put_away_opens_nothing", || {
        use super::{InputTime, SYNTHETIC_DEVICE, bundle_input_tests::click, wl_pointer::ButtonState};
        let mut rig = Rig::start();
        let (_clients, _) = super::bundle_input_tests::bundle(&mut rig);
        // Its panel open, a row chosen, as the strip's own test does: the
        // panel closes, and the bundle tab is on the frame's tab.
        let front = rig.state.focused_bundle().expect("the bundle's panel is open");
        let at = top(&rig, &front) + crate::shell::deco::content_offset();
        let face = front.decoration().bundle.as_ref().unwrap().face.clone();
        // The fixture's process guard catches a stuck painter.
        while !face.ready() {
            rig.step();
        }
        let (_, row, _) = face.layout().rows[0];
        click(&mut rig, (at + Point::from((row.x + row.w / 2, row.y + row.h / 2))).to_f64());
        rig.state.sync_groups();
        assert_eq!(rig.state.focused_bundle(), None, "the panel closed");
        let window = rig.state.focused_window().unwrap();
        let tab = (top(&rig, &window) + Point::from((12, 8))).to_f64();

        // Pressed, put away and back, and let go where it was pressed.
        rig.state.warp_pointer(tab);
        rig.state.pointer_button(SYNTHETIC_DEVICE, BTN_LEFT, ButtonState::Pressed, InputTime::now());
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        // Its bundle tab back, as the next frame's tick brings it.
        let infos = rig.state.window_infos();
        rig.state.sync_bundles(&infos, false);
        rig.state.pointer_button(SYNTHETIC_DEVICE, BTN_LEFT, ButtonState::Released, InputTime::now());
        rig.step();
        assert_eq!(rig.state.focused_bundle(), None, "a press its window was put away under opened the bundle");
        // A click of its own opens it.
        click(&mut rig, tab);
        assert!(rig.state.focused_bundle().is_some(), "a click on the bundle tab opens it");
    });
}

/// Settled (`settle`), and the size its app drew since taken in.
fn drawn(rig: &mut Rig, app: &mut Window, window: &WindowElement) {
    settle(rig, app, window);
    app.sync(rig);
}

#[test]
fn a_window_put_away_mid_resize_keeps_where_it_is_placed_next() {
    isolated("input_handler::press_drag_tests::a_window_put_away_mid_resize_keeps_where_it_is_placed_next", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 260, y: 100, width: 300, height: 200 });
        for by in ["the pointer", "a finger"] {
            // Widened by its left edge, which keeps its right edge where it
            // was while the app draws each size.
            let at = frame(&rig, &window);
            let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
            if by == "the pointer" {
                to(&mut rig, f64::from(at.loc.x + 2), middle.1);
                button(&mut rig, BTN_LEFT, true);
                rig.step();
                to(&mut rig, f64::from(at.loc.x - 40), middle.1);
            } else {
                let (fx, fy) = on_screen(middle.0, middle.1);
                rig.down(&screen, Some(0), fx, fy);
                app.ask_resize(&mut rig, ResizeEdge::Left);
                let (fx, fy) = on_screen(middle.0 - 40.0, middle.1);
                rig.motion(&screen, Some(0), fx, fy);
            }
            drawn(&mut rig, &mut app, &window);
            assert!(frame(&rig, &window).size.w > at.size.w, "{by}: the resize widens it");

            // Put away and back, then placed further left at the same size.
            rig.request_ok(Request::Minimize { id: window.id() });
            rig.state.restore(&window);
            drawn(&mut rig, &mut app, &window);
            let now = frame(&rig, &window);
            rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 20, y: now.loc.y, width: now.size.w, height: now.size.h } });
            drawn(&mut rig, &mut app, &window);
            let size = window.0.geometry().size;
            app.resize(&mut rig, size.w, size.h);
            assert_eq!(top(&rig, &window).x, 20, "{by}: the app's next drawing took it back to the resize's edge");
            if by == "the pointer" {
                button(&mut rig, BTN_LEFT, false);
            } else {
                rig.up(&screen, Some(0));
            }
            drawn(&mut rig, &mut app, &window);
            assert_eq!(top(&rig, &window).x, 20, "{by}: letting go took it back to the resize's edge");
            rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 260, y: 100, width: 300, height: 200 } });
            drawn(&mut rig, &mut app, &window);
        }
    });
}

#[test]
fn a_move_put_away_leaves_a_newer_move_alone() {
    isolated("input_handler::press_drag_tests::a_move_put_away_leaves_a_newer_move_alone", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        // Another app's window on the second panel.
        let mut other = Window::framed(&mut rig, 1);

        // A finger's move, put away and back with the finger still down,
        // then a move by the pointer: the finger lifting leaves the
        // pointer's move its guide.
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        let (fx, fy) = on_screen(middle.0, middle.1);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_move(&mut rig);
        let (fx, fy) = on_screen(middle.0 + 30.0, middle.1 + 20.0);
        rig.motion(&screen, Some(0), fx, fy);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, middle);
        to(&mut rig, middle.0 + 40.0, middle.1 + 20.0);
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the pointer's move has its guide");
        rig.up(&screen, Some(0));
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the finger lifting took the pointer's move's guide");
        let_go(&mut rig);
        settle(&mut rig, &mut app, &window);

        // The other way round: a move by the pointer, put away and back
        // with the button still down and the pointer then over the other
        // window, and a finger's move whose guide takes a letter. The
        // letter ends the finger's move, not the press still held.
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, middle);
        to(&mut rig, middle.0 + 30.0, middle.1 + 20.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        to(&mut rig, 800.0, 200.0);
        other.take_buttons(&mut rig);
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        let (fx, fy) = on_screen(middle.0, middle.1);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_move(&mut rig);
        let (fx, fy) = on_screen(middle.0 + 30.0, middle.1 + 20.0);
        rig.motion(&screen, Some(0), fx, fy);
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the finger's move has its guide");
        input(&mut rig, Input::Key { key: Q, pressed: true });
        input(&mut rig, Input::Key { key: Q, pressed: false });
        assert!(rig.state.pointer.is_grabbed(), "a letter on the finger's guide let go of the pointer's press");
        button(&mut rig, BTN_LEFT, false);
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");
        rig.up(&screen, Some(0));
    });
}

#[test]
fn a_resize_put_away_leaves_another_windows_split_alone() {
    isolated("input_handler::press_drag_tests::a_resize_put_away_leaves_another_windows_split_alone", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        // Two windows tiled side by side, and a third over them.
        let left = Window::framed(&mut rig, 2);
        let (mut left, b) = placed(&mut rig, left, 2, Frame { x: 0, y: 0, width: 300, height: 200 });
        let right = Window::framed(&mut rig, 4);
        let (mut right, c) = placed(&mut rig, right, 4, Frame { x: 320, y: 0, width: 300, height: 200 });
        rig.state.tile_window(&b, Tile::Left);
        rig.state.tile_window(&c, Tile::Right);
        settle(&mut rig, &mut left, &b);
        settle(&mut rig, &mut right, &c);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 120, y: 120, width: 260, height: 180 });

        // A finger resizes the window over them, which is put away with
        // the finger still down.
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        let (fx, fy) = on_screen(middle.0, middle.1);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_resize(&mut rig, ResizeEdge::Right);
        let (fx, fy) = on_screen(middle.0 + 20.0, middle.1);
        rig.motion(&screen, Some(0), fx, fy);
        assert!(app.resizing(&mut rig), "its app is told it's being resized");
        rig.request_ok(Request::Minimize { id: window.id() });

        // The pointer drags the edge between the tiled two, then the old
        // finger moves.
        let theirs = frame(&rig, &b);
        let edge = (f64::from(theirs.loc.x + theirs.size.w - 2), f64::from(theirs.loc.y + theirs.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        to(&mut rig, edge.0 + 30.0, edge.1);
        assert!(rig.state.drag_in_rounds(), "the edge between the two moves them both");
        let (fx, fy) = on_screen(middle.0 + 40.0, middle.1);
        rig.motion(&screen, Some(0), fx, fy);
        assert!(rig.state.drag_in_rounds(), "the old finger ended the other windows' drag");
        assert!(!app.resizing(&mut rig), "the window put away was never told its resize ended");
        button(&mut rig, BTN_LEFT, false);
        rig.up(&screen, Some(0));
    });
}

/// A step of `window`'s glide, the longest there is, drawn by its app.
fn glide_step(rig: &mut Rig, app: &mut Window) {
    rig.state.glides_later();
    rig.state.glide_tick();
    app.sync(rig);
}

/// `window`'s glide, step by step to its end, each drawn by its app.
fn glide_to_end(rig: &mut Rig, app: &mut Window, window: &WindowElement) {
    for _ in 0..40 {
        if !rig.state.gliding(window) {
            return;
        }
        glide_step(rig, app);
    }
    panic!("still gliding after 40 of its longest steps");
}

#[test]
fn reduce_motion_finishes_a_zoom_and_restores_the_window_in_one_frame() {
    isolated("input_handler::press_drag_tests::reduce_motion_finishes_a_zoom_and_restores_the_window_in_one_frame", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = frame(&rig, &window).size;
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        assert!(app.resizing(&mut rig));

        rig.state.settings.appearance.reduce_motion = Some(true);
        rig.state.glide_tick();
        assert!(!rig.state.gliding(&window));
        app.sync(&mut rig);
        assert!(rig.state.is_zoomed(&window));
        assert!(!app.resizing(&mut rig));

        rig.state.toggle_zoom(&window);
        rig.state.glide_tick();
        assert!(!rig.state.gliding(&window));
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert_eq!(frame(&rig, &window).size, own);
        assert!(!app.resizing(&mut rig));
    });
}

#[test]
fn a_glide_into_or_out_of_a_zoom_ends_with_its_window_resized_no_longer() {
    isolated("input_handler::press_drag_tests::a_glide_into_or_out_of_a_zoom_ends_with_its_window_resized_no_longer", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = frame(&rig, &window).size;

        // Into the zoom, step by step to its end.
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        assert!(app.resizing(&mut rig), "on its way into the zoom, it's told it's being resized");
        glide_to_end(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "zoomed at its glide's end");
        assert!(!app.resizing(&mut rig), "zoomed at its glide's end, it's still told it's being resized");

        // Out of it, landed at once (its workspace put away, an edge
        // taken in hand).
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        assert!(app.resizing(&mut rig), "on its way out of the zoom, it's told it's being resized");
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "landed out of the zoom, its own size");
        assert!(!app.resizing(&mut rig), "landed out of the zoom at once, it's still told it's being resized");

        // Into it, landed at once.
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "landed in the zoom");
        assert!(!app.resizing(&mut rig), "landed in the zoom at once, it's still told it's being resized");

        // Out of it, and zoomed again on its way, as its app's own
        // maximize does (`maximize_request`).
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        rig.state.zoom_window(&window);
        app.sync(&mut rig);
        assert!(rig.state.is_zoomed(&window), "zoomed again on its way out");
        assert!(!app.resizing(&mut rig), "zoomed on its way out of a zoom, it's still told it's being resized");
    });
}

#[test]
fn a_window_glided_into_and_out_of_a_zoom_keeps_its_own_size() {
    isolated("input_handler::press_drag_tests::a_window_glided_into_and_out_of_a_zoom_keeps_its_own_size", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = app.own_size(&mut rig);
        assert!(own.is_some(), "placed, its app was given a size of its own");

        // Into the zoom, to its end, and the sides it's held by told.
        rig.state.toggle_zoom(&window);
        glide_to_end(&mut rig, &mut app, &window);
        rig.state.sync_held_sides();
        assert!(rig.state.is_zoomed(&window), "zoomed");
        assert_eq!(app.own_size(&mut rig), own, "gliding into the zoom, its app was given the zoom's size as its own");

        // Out of it, the sides it was held by told before its first step.
        rig.state.toggle_zoom(&window);
        rig.state.sync_held_sides();
        assert_eq!(app.own_size(&mut rig), own, "leaving the zoom, its app was given the zoom's size as its own");

        // Zoomed again on its way out.
        glide_step(&mut rig, &mut app);
        rig.state.toggle_zoom(&window);
        glide_to_end(&mut rig, &mut app, &window);
        rig.state.sync_held_sides();
        assert!(rig.state.is_zoomed(&window), "zoomed again");
        assert_eq!(app.own_size(&mut rig), own, "zoomed again on its way out, its app was given another size as its own");
    });
}

#[test]
fn a_glide_into_a_zoom_on_the_other_display_zooms_it_there() {
    isolated("input_handler::press_drag_tests::a_glide_into_a_zoom_on_the_other_display_zooms_it_there", || {
        let mut rig = Rig::start();
        let start = Frame { x: 40, y: 40, width: 300, height: 200 };
        let (mut app, window) = framed_at(&mut rig, start);
        let other = rig.state.space.outputs().find(|o| rig.state.space.output_geometry(o).is_some_and(|g| g.loc.x == WIDTH)).cloned().expect("a display right of the first");
        let area = rig.state.tile_area(&other).expect("the other display's tiling area");
        let display = |rig: &Rig| rig.state.window_output(&window).map(|o| o.name());
        // As the guide's Whole on the other display does (`snap_arrange`).
        let zoom_on_other = |rig: &mut Rig| {
            rig.state.glided(|s| s.set_frame(&window, area, false));
            rig.state.glide_then_zoom(&window);
        };

        // Landed at once, before its first step, as when it's put away
        // (`park`).
        zoom_on_other(&mut rig);
        rig.state.glide_finish(&window);
        assert!(rig.state.is_zoomed(&window), "landed in the zoom");
        assert_eq!(display(&rig), Some(other.name()), "landed at once, it was zoomed on the display it came from");

        // Back on the first display, then gliding there again with an app
        // that draws none of the sizes on the way.
        rig.request_ok(Request::Place { id: window.id(), frame: start });
        settle(&mut rig, &mut app, &window);
        assert!(!rig.state.is_zoomed(&window) && display(&rig) != Some(other.name()), "back on the first display");
        zoom_on_other(&mut rig);
        for _ in 0..40 {
            if !rig.state.gliding(&window) {
                break;
            }
            rig.state.glides_later();
            rig.state.glide_tick();
        }
        assert!(rig.state.is_zoomed(&window), "zoomed at its glide's end");
        assert_eq!(display(&rig), Some(other.name()), "its app slow to draw, it was zoomed on the display it came from");
        app.sync(&mut rig);
        assert_eq!(frame(&rig, &window).loc, area.loc, "drawn, it is in the other display's zoom");
    });
}

fn middle(rig: &Rig, window: &WindowElement) -> (f64, f64) {
    let at = frame(rig, window);
    (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2))
}

/// A finger down on the first panel at `at`.
fn finger_down(rig: &mut Rig, screen: &Dev, at: (f64, f64)) {
    let (fx, fy) = on_screen(at.0, at.1);
    rig.down(screen, Some(0), fx, fy);
}

/// The finger moved to `at`.
fn finger_to(rig: &mut Rig, screen: &Dev, at: (f64, f64)) {
    let (fx, fy) = on_screen(at.0, at.1);
    rig.motion(screen, Some(0), fx, fy);
}

fn resizing_by_pointer(rig: &Rig) -> bool {
    rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false)
}

/// Two windows tiled side by side on the first panel: the left one's app
/// takes touch, the right one's the pointer.
fn tiled_pair(rig: &mut Rig) -> ((Window, WindowElement), (Window, WindowElement)) {
    let left = Window::framed_touch(rig, 0);
    let (mut left, a) = placed(rig, left, 0, Frame { x: 0, y: 0, width: 300, height: 200 });
    let right = Window::framed(rig, 2);
    let (mut right, b) = placed(rig, right, 2, Frame { x: 320, y: 0, width: 300, height: 200 });
    rig.state.tile_window(&a, Tile::Left);
    rig.state.tile_window(&b, Tile::Right);
    settle(rig, &mut left, &a);
    settle(rig, &mut right, &b);
    ((left, a), (right, b))
}

/// Whether either tile's app is still told it's being resized, once both
/// have drawn what they were last asked (a drag's last round waits for
/// both).
fn either_resizing(rig: &mut Rig, left: &mut Window, right: &mut Window) -> bool {
    for _ in 0..2 {
        left.sync(rig);
        right.sync(rig);
    }
    left.resizing(rig) || right.resizing(rig)
}

/// A finger drags the left tile's right edge, its neighbour following.
fn finger_resizes_left_tile(rig: &mut Rig, screen: &Dev, left: &mut Window, a: &WindowElement, right: &mut Window) -> (f64, f64) {
    let from = middle(rig, a);
    finger_down(rig, screen, from);
    left.ask_resize(rig, ResizeEdge::Right);
    finger_to(rig, screen, (from.0 + 30.0, from.1));
    assert!(rig.state.drag_in_rounds() && right.resizing(rig), "its neighbour follows the edge");
    from
}

#[test]
fn a_tiled_resize_ends_when_its_touch_screen_goes() {
    isolated("input_handler::press_drag_tests::a_tiled_resize_ends_when_its_touch_screen_goes", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let ((mut left, a), (mut right, _)) = tiled_pair(&mut rig);

        // The touch screen goes with the finger still on the edge.
        finger_resizes_left_tile(&mut rig, &screen, &mut left, &a, &mut right);
        rig.state.touch_screen_removed(screen.touch_id());
        assert!(!rig.state.drag_in_rounds(), "the drag outlived the touch screen");
        assert!(!either_resizing(&mut rig, &mut left, &mut right), "an app is still told it's being resized");

        // The edge between them resizes by the pointer again.
        let at = frame(&rig, &a);
        to(&mut rig, f64::from(at.loc.x + at.size.w - 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let resizing = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(resizing, "the edge the finger held doesn't resize by the pointer");
    });
}

#[test]
fn one_window_is_resized_at_a_time() {
    isolated("input_handler::press_drag_tests::one_window_is_resized_at_a_time", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let ((mut left, a), (mut right, _)) = tiled_pair(&mut rig);
        let third = Window::framed(&mut rig, 1);
        let (mut third, c) = placed(&mut rig, third, 1, Frame { x: 700, y: 60, width: 300, height: 200 });

        // While a finger resizes the left tile, the pointer on the third
        // window's edge begins no second resize.
        let from = finger_resizes_left_tile(&mut rig, &screen, &mut left, &a, &mut right);
        let theirs = frame(&rig, &c);
        let edge = (f64::from(theirs.loc.x + 2), f64::from(theirs.loc.y + theirs.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let second = resizing_by_pointer(&rig);
        to(&mut rig, edge.0 - 30.0, edge.1);
        finger_to(&mut rig, &screen, (from.0 + 50.0, from.1));
        button(&mut rig, BTN_LEFT, false);
        drawn(&mut rig, &mut third, &c);
        assert!(!second, "the pointer began a second resize");
        assert_eq!(frame(&rig, &c), theirs, "the third window was resized");

        // The finger lifts: both tiles' apps are told the drag is over.
        rig.up(&screen, Some(0));
        assert!(!either_resizing(&mut rig, &mut left, &mut right), "an app is still told it's being resized");
        assert!(!rig.state.drag_in_rounds(), "the finger's drag outlived it");

        // Then the third's edge resizes (pressed further along it: the
        // same spot again would be a double click, which zooms it).
        to(&mut rig, edge.0, edge.1 + 30.0);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let resizing = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(resizing, "the third's edge doesn't resize once the finger's resize is over");
    });
}

#[test]
fn one_window_is_moved_at_a_time() {
    isolated("input_handler::press_drag_tests::one_window_is_moved_at_a_time", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 20, y: 60, width: 260, height: 180 });
        let other = Window::framed_touch(&mut rig, 2);
        let (mut other, b) = placed(&mut rig, other, 2, Frame { x: 340, y: 60, width: 260, height: 180 });

        // The pointer moves one window. A finger asking to move the other
        // moves nothing, and the pointer's move goes on.
        let from = middle(&rig, &a);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 20.0, from.1 + 10.0);
        let still = frame(&rig, &b);
        let theirs = middle(&rig, &b);
        finger_down(&mut rig, &screen, theirs);
        other.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (theirs.0 + 40.0, theirs.1 + 30.0));
        assert_eq!(frame(&rig, &b), still, "a finger moved a second window");
        rig.up(&screen, Some(0));
        to(&mut rig, from.0 + 30.0, from.1 + 20.0);
        assert_eq!(rig.state.snap_info().window, Some(a.id()), "the pointer's move lost its guide");

        // A finger asking to move the window the pointer moves, or to
        // resize it, does neither: a letter places it, and the finger then
        // takes it nowhere.
        let size = frame(&rig, &a).size;
        let on = middle(&rig, &a);
        finger_down(&mut rig, &screen, on);
        app.ask_resize(&mut rig, ResizeEdge::Right);
        finger_to(&mut rig, &screen, (on.0 + 30.0, on.1));
        assert!(!app.resizing(&mut rig), "a finger began to resize the window the pointer moves");
        assert_eq!(frame(&rig, &a).size, size, "a finger resized the window the pointer moves");
        rig.up(&screen, Some(0));
        finger_down(&mut rig, &screen, on);
        app.ask_move(&mut rig);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        input(&mut rig, Input::Key { key: Q, pressed: true });
        input(&mut rig, Input::Key { key: Q, pressed: false });
        settle(&mut rig, &mut app, &a);
        let there = frame(&rig, &a);
        finger_to(&mut rig, &screen, (on.0 + 60.0, on.1 + 40.0));
        settle(&mut rig, &mut app, &a);
        assert_eq!(frame(&rig, &a), there, "the finger took the window out of the place its letter chose");
        rig.up(&screen, Some(0));
        button(&mut rig, BTN_LEFT, false);

        // A finger resizes it: the pointer with the drag key held doesn't
        // move it.
        let at = frame(&rig, &a);
        let on = middle(&rig, &a);
        finger_down(&mut rig, &screen, on);
        app.ask_resize(&mut rig, ResizeEdge::Right);
        finger_to(&mut rig, &screen, (on.0 + 20.0, on.1));
        press_with_alt(&mut rig, on);
        to(&mut rig, on.0 - 60.0, on.1 + 50.0);
        assert_eq!(top(&rig, &a), at.loc, "the pointer moved the window a finger resizes");
        let_go(&mut rig);
        rig.up(&screen, Some(0));
    });
}

#[test]
fn a_move_ended_by_a_key_holds_its_press_till_it_is_let_go() {
    isolated("input_handler::press_drag_tests::a_move_ended_by_a_key_holds_its_press_till_it_is_let_go", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        // Another app's window on the second panel, under where the
        // pointer is let go.
        let mut other = Window::framed(&mut rig, 1);
        let home = frame(&rig, &window);
        for key in [ESC, Q] {
            // Moved by the pointer over the other window, then the key.
            let from = middle(&rig, &window);
            press_with_alt(&mut rig, from);
            to(&mut rig, from.0 + 40.0, from.1 + 20.0);
            input(&mut rig, Input::Key { key: ALT, pressed: false });
            to(&mut rig, 760.0, 200.0);
            app.take_keys(&mut rig);
            input(&mut rig, Input::Key { key, pressed: true });
            input(&mut rig, Input::Key { key, pressed: false });
            settle(&mut rig, &mut app, &window);
            if key == ESC {
                assert_eq!(frame(&rig, &window), home, "Escape didn't put the window back");
            }
            assert!(rig.state.snap_info().window.is_none(), "{key}: the guide is still up");

            // Held: an arrow, over no window, its buttons and a second
            // Escape going nowhere.
            assert!(rig.state.pointer.is_grabbed(), "{key}: the press was let go of");
            assert!(matches!(rig.state.cursor_status, CursorImageStatus::Named(CursorIcon::Default)), "{key}: the pointer isn't the arrow: {:?}", rig.state.cursor_status);
            other.take_buttons(&mut rig);
            app.take_buttons(&mut rig);
            to(&mut rig, 800.0, 220.0);
            assert!(rig.state.pointer.current_focus().is_none(), "{key}: a window has the held pointer");
            input(&mut rig, Input::Key { key: ESC, pressed: true });
            input(&mut rig, Input::Key { key: ESC, pressed: false });
            assert!(!app.take_keys(&mut rig).contains(&ESC), "{key}: a second Escape reached the app");
            button(&mut rig, BTN_RIGHT, true);
            button(&mut rig, BTN_RIGHT, false);
            button(&mut rig, BTN_LEFT, false);
            assert!(other.take_buttons(&mut rig).is_empty() && app.take_buttons(&mut rig).is_empty(), "{key}: the held buttons reached a window");

            // Let go, the window under it has the pointer, with no motion.
            rig.step();
            let under = rig.state.surface_under(rig.state.pointer.current_location()).map(|(target, _)| target);
            assert!(under.is_some() && rig.state.pointer.current_focus() == under, "{key}: the window under the pointer doesn't have it");
            rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 100, y: 60, width: 300, height: 200 } });
            settle(&mut rig, &mut app, &window);
        }
    });
}

#[test]
fn escape_ends_a_fingers_move_and_holds_the_finger() {
    isolated("input_handler::press_drag_tests::escape_ends_a_fingers_move_and_holds_the_finger", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        let home = frame(&rig, &window);

        // A finger moves it, and Escape puts it back.
        let from = middle(&rig, &window);
        finger_down(&mut rig, &screen, from);
        app.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 60.0, from.1 + 40.0));
        assert_ne!(frame(&rig, &window), home, "the finger moves it");
        app.take_touch(&mut rig);
        app.take_keys(&mut rig);
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), home, "Escape didn't put it back");
        assert!(app.take_keys(&mut rig).is_empty(), "Escape reached the app");

        // The finger then moves it no more, and its app hears only that it
        // lifted.
        finger_to(&mut rig, &screen, (from.0 + 90.0, from.1 + 60.0));
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), home, "the finger moved it again");
        rig.up(&screen, Some(0));
        assert!(matches!(app.take_touch(&mut rig)[..], [Touch::Up(_)]), "its app heard more than the finger lifting");
    });
}

/// With “Snap at screen edges” on, a finger working the pointer takes a
/// window by its tab to the screen's edge, where the outline shows, and
/// the touch screen calls the finger off: the window goes back where it
/// was, as Escape puts it, and isn't placed at the edge.
#[test]
fn a_finger_called_off_at_an_edge_puts_the_window_back() {
    isolated("input_handler::press_drag_tests::a_finger_called_off_at_an_edge_puts_the_window_back", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.edge_snap = Some(true);
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let (mut app, window) = framed_at(&mut rig, Frame { x: 200, y: 100, width: 300, height: 200 });
        let home = frame(&rig, &window);
        let tab = window.decoration().tab_layout(&window.window_label(), window.content_size());
        let on_tab = (f64::from(home.loc.x + tab.x + tab.width / 2), f64::from(home.loc.y + 8));
        finger_down(&mut rig, &screen, on_tab);
        finger_to(&mut rig, &screen, (on_tab.0 + 10.0, on_tab.1 + 5.0));
        rig.step();
        finger_to(&mut rig, &screen, (on_tab.0 + 30.0, on_tab.1 + 20.0));
        assert_eq!(rig.state.moving_in_hand().as_ref(), Some(&window), "the finger isn't moving the window by its tab");
        finger_to(&mut rig, &screen, (10.0, f64::from(HEIGHT) / 2.0));
        assert_eq!(rig.state.snap_info().zone.as_deref(), Some("Left"), "the finger 10 points from the left edge shows its outline");

        let event = Ev { device: screen.clone(), time: 2000, data: crate::input_thread::TouchOf { slot: smithay::backend::input::TouchSlot::from(Some(0)) } };
        rig.state.on_touch_cancel::<Threaded>(screen.touch_id(), event);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.snap_info().window.is_none(), "the outline outlived the finger");
        assert_eq!(frame(&rig, &window), home, "called off at the edge, the window isn't back where it was");
    });
}

/// A finger working the pointer has its band at the screen's edge (16
/// points) however it takes the window: by its tab, from inside with the
/// drag key held, or by a bundle's tab. The last two begin their move as
/// the button goes down, before the seat has the press.
#[test]
fn a_finger_has_its_band_at_an_edge_however_it_takes_the_window() {
    isolated("input_handler::press_drag_tests::a_finger_has_its_band_at_an_edge_however_it_takes_the_window", || {
        for by in ["the drag key", "a bundle's tab"] {
            let mut rig = Rig::start();
            rig.state.settings.tiling.edge_snap = Some(true);
            let screen = test_touch_device(1, "left", "DSI-1");
            rig.add(&screen);
            let (_apps, at): (Vec<Window>, (f64, f64)) = if by == "the drag key" {
                let (app, window) = framed_at(&mut rig, Frame { x: 200, y: 100, width: 300, height: 200 });
                input(&mut rig, Input::Key { key: ALT, pressed: true });
                (vec![app], middle(&rig, &window))
            } else {
                let (clients, _) = super::bundle_input_tests::bundle(&mut rig);
                let front = rig.state.focused_bundle().expect("the bundle's panel is open");
                rig.state.restore(&front);
                rig.state.sync_groups();
                assert_eq!(rig.state.focused_bundle(), None, "the panel closed");
                rig.state.space.map_element(front.clone(), (200, 100), true);
                (clients.into(), (top(&rig, &front) + Point::from((12, 8))).to_f64().into())
            };
            finger_down(&mut rig, &screen, at);
            finger_to(&mut rig, &screen, (at.0 - 20.0, at.1 + 15.0));
            finger_to(&mut rig, &screen, (at.0 - 40.0, at.1 + 30.0));
            assert!(rig.state.moving_in_hand().is_some(), "{by}: the finger isn't moving the window");
            assert_eq!(rig.state.snap_info().zone, None, "{by}: away from the edges");
            finger_to(&mut rig, &screen, (10.0, f64::from(HEIGHT) / 2.0));
            assert_eq!(rig.state.snap_info().zone.as_deref(), Some("Left"), "{by}: the finger 10 points from the left edge");
            rig.up(&screen, Some(0));
        }
    });
}

/// `count` windows on the first panel, each its own app's, then tiled by
/// Auto-Tiling, each drawn as large as its tile.
fn auto_tiles(rig: &mut Rig, count: i32) -> Vec<(Window, WindowElement)> {
    let mut tiles: Vec<(Window, WindowElement)> = Vec::new();
    // (Even numbers open on the first panel.)
    for n in (0..count).map(|n| n * 2) {
        let app = Window::framed(rig, n);
        tiles.push(placed(rig, app, n, Frame { x: 20 * n, y: 20 * n, width: 200, height: 160 }));
    }
    let output = rig.panels[0].name();
    rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(output) });
    all_drawn(rig, &mut tiles);
    for (_, w) in &tiles {
        assert!(rig.state.auto_tiled(w), "{} isn't a tile", w.app_id());
    }
    tiles
}

/// Every one of `tiles` drawn as it was last asked, and in its place.
fn all_drawn(rig: &mut Rig, tiles: &mut [(Window, WindowElement)]) {
    for _ in 0..3 {
        tiles.iter_mut().for_each(|(app, w)| settle(rig, app, w));
    }
}

/// A tile held at an edge of the screen: each frame then looks whether a
/// tile's least size has changed, and where a window is on screen (a
/// search through them all) is asked once a window at most, however many
/// apps the tiles are.
#[test]
fn a_frame_with_a_tile_held_at_an_edge_looks_for_each_window_once_at_most() {
    isolated("input_handler::press_drag_tests::a_frame_with_a_tile_held_at_an_edge_looks_for_each_window_once_at_most", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.edge_snap = Some(true);
        let tiles = auto_tiles(&mut rig, 6);
        let from = middle(&rig, &tiles[5].1);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 - 30.0, from.1 + 10.0);
        to(&mut rig, 0.0, f64::from(HEIGHT) / 2.0);
        assert_eq!(rig.state.snap_info().zone.as_deref(), Some("Left"));

        crate::desktop::displays_looked_up();
        rig.state.snap_tick();
        let looked = crate::desktop::displays_looked_up();
        assert!(looked <= tiles.len(), "{looked} windows looked for in a frame, of {}", tiles.len());
    });
}

/// The key of the guide's letter for `place`, as the guide is now.
fn letter_for(rig: &Rig, place: &str) -> u32 {
    let pads = rig.state.snap_info().pads;
    let pad = pads.iter().find(|p| p.place == place).unwrap_or_else(|| panic!("no letter for {place}: {pads:?}"));
    let letter = pad.letter.to_ascii_lowercase().chars().next();
    (0..128).find(|k| olo_protocol::letters::current().letter(*k) == letter).expect("its key")
}

/// The guide's letter for a window that has closed, pressed before the
/// guide has left it out: there is nothing to trade places with, and the
/// tile in hand is let go where the pointer is, over another tile, which
/// it does trade places with.
#[test]
fn a_letter_for_a_window_that_has_closed_lets_go_where_the_pointer_is() {
    isolated("input_handler::press_drag_tests::a_letter_for_a_window_that_has_closed_lets_go_where_the_pointer_is", || {
        let mut rig = Rig::start();
        let mut tiles = auto_tiles(&mut rig, 3);
        // The main window on the left, held over one of the two beside it.
        tiles.sort_by_key(|(_, w)| frame(&rig, w).loc.x);
        let (held, under) = (tiles[0].1.clone(), tiles[1].1.clone());
        let (from, over) = (middle(&rig, &held), middle(&rig, &under));
        assert!(from.0 < over.0);
        press_with_alt(&mut rig, from);
        to(&mut rig, over.0, over.1);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        let (mut closing, window) = tiles.pop().unwrap();
        let letter = letter_for(&rig, &format!("Window {}", window.id()));
        closing.accept_close(&mut rig);

        input(&mut rig, Input::Key { key: letter, pressed: true });
        assert_eq!(rig.state.moving_in_hand(), None, "still in hand");
        all_drawn(&mut rig, &mut tiles);
        assert!(frame(&rig, &under).loc.x < frame(&rig, &held).loc.x, "they haven't traded places");
        button(&mut rig, BTN_LEFT, false);
    });
}

/// A letter that is on the guide no more, pressed before a frame has shown
/// that: Auto-Tiling is off now, so there is no slot to unlock. It is
/// typed, and the window stays in hand.
#[test]
fn a_letter_goes_by_the_mode_there_is_before_a_frame_shows_it() {
    isolated("input_handler::press_drag_tests::a_letter_goes_by_the_mode_there_is_before_a_frame_shows_it", || {
        let mut rig = Rig::start();
        let mut tiles = auto_tiles(&mut rig, 2);
        let held = tiles[0].1.clone();
        rig.request_ok(Request::LockSlot { id: held.id(), tile: Some(Tile::Left) });
        all_drawn(&mut rig, &mut tiles);
        let from = middle(&rig, &held);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 40.0, from.1 + 30.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        let letter = letter_for(&rig, "Unlock");
        let output = rig.panels[0].name();
        rig.ask(&Request::SetWindowingMode { mode: WindowingMode::Standard, workspace: None, output: Some(output) });

        assert!(!rig.state.snap_key(letter, true), "the letter was taken");
        assert_eq!(rig.state.moving_in_hand().as_ref(), Some(&held), "the letter ended the move");
        button(&mut rig, BTN_LEFT, false);
    });
}

/// A tile that only moves in a new arrangement waits for its neighbours
/// to draw their new sizes, to land with them. Taken by the pointer
/// meanwhile, it stays in hand as they draw, and isn't moved to where the
/// arrangement had it.
#[test]
fn a_tile_taken_while_its_neighbours_are_still_to_draw_stays_in_hand() {
    isolated("input_handler::press_drag_tests::a_tile_taken_while_its_neighbours_are_still_to_draw_stays_in_hand", || {
        let mut rig = Rig::start();
        rounds_wait(&mut rig);
        let mut tiles = auto_tiles(&mut rig, 3);
        let held = tiles[0].1.clone();
        let lock = |rig: &mut Rig, tile| rig.request_ok(Request::LockSlot { id: held.id(), tile: Some(tile) });
        lock(&mut rig, Tile::TopLeft);
        all_drawn(&mut rig, &mut tiles);
        lock(&mut rig, Tile::TopRight);
        assert!(rig.state.in_round() && rig.state.round_moving(&held), "it doesn't wait for its neighbours to draw");

        let from = middle(&rig, &held);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 40.0, from.1 + 30.0);
        assert_eq!(rig.state.moving_in_hand().as_ref(), Some(&held));
        let in_hand = frame(&rig, &held);
        for _ in 0..3 {
            tiles.iter_mut().for_each(|(app, _)| app.sync(&mut rig));
        }
        assert!(!rig.state.in_round(), "its neighbours haven't drawn");
        assert_eq!(frame(&rig, &held), in_hand, "pulled out of the hand that holds it");
        let_go(&mut rig);
    });
}

/// A tile asked for a few sizes before its app draws the first, the last
/// one as large as it is now: it is moved as its app draws them, not at
/// once as if nothing were on its way (it was drawn at the first size in
/// the last one's place).
#[test]
fn a_tile_goes_to_a_slot_as_large_only_once_its_app_has_drawn() {
    isolated("input_handler::press_drag_tests::a_tile_goes_to_a_slot_as_large_only_once_its_app_has_drawn", || {
        let mut rig = Rig::start();
        rounds_wait(&mut rig);
        let mut tiles = auto_tiles(&mut rig, 1);
        let (app, window) = &mut tiles[0];
        let lock = |rig: &mut Rig, tile| rig.request_ok(Request::LockSlot { id: window.id(), tile: Some(tile) });
        lock(&mut rig, Tile::Left);
        settle(&mut rig, app, window);
        let left = frame(&rig, window);

        // (The last slot twice: laid out again, as when another window
        // opens.)
        for tile in [Tile::BottomLeft, Tile::Right, Tile::Right] {
            lock(&mut rig, tile);
        }
        // The round they wait for runs out of time.
        rig.state.round_shown();
        assert_eq!(frame(&rig, window), left, "moved before its app has drawn");
        for _ in 0..3 {
            app.sync(&mut rig);
        }
        let right = frame(&rig, window);
        assert!(right.loc.x > left.loc.x + left.size.w && right.size == left.size, "{right:?}, from {left:?}");
    });
}

/// Taken out of a half in Standard mode, a window glides back to its own
/// size. Let go meanwhile on the next display, which tiles by itself, it
/// goes where it is let go: into the slot whose outline shows, though at
/// its own size most of it would still be over the display it came from;
/// or among the tiles, though most of it is still there.
#[test]
fn a_window_let_go_on_the_next_display_before_it_has_its_own_size_is_tiled_there() {
    isolated("input_handler::press_drag_tests::a_window_let_go_on_the_next_display_before_it_has_its_own_size_is_tiled_there", || {
        let mut rig = Rig::start();
        rounds_wait(&mut rig);
        rig.state.settings.tiling.edge_snap = Some(true);
        // (Odd numbers open on the second panel.)
        let own = Frame { x: WIDTH + 20, y: 60, width: 500, height: 200 };
        let app = Window::framed(&mut rig, 1);
        let (mut app, window) = placed(&mut rig, app, 1, own);
        let first = rig.panels[0].clone();
        let mode = |rig: &mut Rig, mode| rig.ask(&Request::SetWindowingMode { mode, workspace: None, output: Some(first.name()) });
        // (Where one tile has the whole display.)
        rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Halves, workspace: None, output: Some(first.name()) });
        for (at, zone) in [((f64::from(WIDTH) - 20.0, 0.0), Some("TopRight")), ((300.0, 200.0), None)] {
            mode(&mut rig, WindowingMode::Standard);
            rig.request_ok(Request::Place { id: window.id(), frame: own });
            settle(&mut rig, &mut app, &window);
            rig.state.tile_window(&window, Tile::Left);
            settle(&mut rig, &mut app, &window);
            let half = frame(&rig, &window);
            assert!(half.loc.x >= WIDTH && half.size.w < 400, "in the second panel's left half: {half:?}");
            mode(&mut rig, WindowingMode::AutoTiling);

            // Held near its left side.
            let from = (f64::from(half.loc.x + 30), f64::from(half.loc.y + half.size.h / 2));
            press_with_alt(&mut rig, from);
            to(&mut rig, from.0 + 10.0, from.1 + 10.0);
            to(&mut rig, at.0, at.1);
            let snap = rig.state.snap_info();
            assert_eq!(snap.zone.as_deref(), zone);
            let (going, _) = rig.state.glide_goal(&window).expect("on its way to its own size");
            let on_first = |r: Rectangle<i32, Logical>| r.loc.x + r.size.w / 2 < WIDTH;
            assert!(going.size.w == own.width && on_first(going) == zone.is_none() && !on_first(frame(&rig, &window)), "to {going:?} from {half:?}");
            let_go(&mut rig);
            for _ in 0..3 {
                settle(&mut rig, &mut app, &window);
            }
            let area = rig.state.tile_area(&first).unwrap();
            let there = snap.outline.map_or(area, |o| Rectangle::new((o.x, o.y).into(), (o.width, o.height).into()));
            assert_eq!(frame(&rig, &window), there, "let go at {at:?}");
            assert_eq!((rig.state.auto_tiled(&window), rig.state.locked_slot_of(&window)), (true, zone.map(|_| Tile::TopRight)));
            assert!(!app.resizing(&mut rig), "in its tile, it's still told it's being resized");
        }
    });
}

/// Let go on an auto-tiling panel near the seam, its tile is wider than it
/// is: at that size, where it was let go, its middle would be over the next
/// panel. It is a tile of the panel it was let go on from the start.
#[test]
fn a_window_let_go_near_the_seam_stays_in_the_tiles_of_that_panel() {
    isolated("input_handler::press_drag_tests::a_window_let_go_near_the_seam_stays_in_the_tiles_of_that_panel", || {
        let mut rig = Rig::start();
        rounds_wait(&mut rig);
        // (Odd numbers open on the second panel.)
        let own = Frame { x: WIDTH + 20, y: 60, width: 300, height: 200 };
        let app = Window::framed(&mut rig, 1);
        let (mut app, window) = placed(&mut rig, app, 1, own);
        let first = rig.panels[0].clone();
        rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Halves, workspace: None, output: Some(first.name()) });
        rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(first.name()) });
        let from = (f64::from(own.x + 150), f64::from(own.y + 100));
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 - 10.0, from.1 + 10.0);
        to(&mut rig, f64::from(WIDTH) - 40.0, 200.0);
        let_go(&mut rig);
        assert!(rig.state.auto_tiled(&window), "let go, before its app has drawn");
        settle(&mut rig, &mut app, &window);
        let area = rig.state.tile_area(&first).unwrap();
        assert_eq!((rig.state.auto_tiled(&window), frame(&rig, &window)), (true, area));
    });
}

#[test]
fn arrangement_redo_keeps_the_drop_display_before_the_new_tile_is_drawn() {
    isolated("input_handler::press_drag_tests::arrangement_redo_keeps_the_drop_display_before_the_new_tile_is_drawn", || {
        let mut rig = Rig::start();
        rounds_wait(&mut rig);
        rig.state.settings.tiling.edge_snap = Some(true);
        let first = rig.panels[0].clone();
        let app = Window::framed(&mut rig, 1);
        let (mut app, window) = placed(&mut rig, app, 1, Frame { x: WIDTH + 60, y: 60, width: 180, height: 180 });
        let own = frame(&rig, &window);
        rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Halves, workspace: None, output: Some(first.name()) });
        rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(first.name()) });

        // At the place it was let go, the wider tile's middle would lie
        // over the next display. Undo before the app draws that width.
        let from = middle(&rig, &window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 - 10., from.1 + 10.);
        to(&mut rig, f64::from(WIDTH) - 20., 0.);
        let snap = rig.state.snap_info();
        assert_eq!(snap.zone.as_deref(), Some("TopRight"));
        let outline = snap.outline.unwrap();
        let tile = Rectangle::new((outline.x, outline.y).into(), (outline.width, outline.height).into());
        let_go(&mut rig);
        assert_eq!(rig.state.locked_slot_of(&window), Some(Tile::TopRight));
        let pending = rig.state.heading_frame(&window);
        rig.state.undo_window_arrangement();
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), own);
        rig.state.redo_window_arrangement();
        for _ in 0..3 {
            settle(&mut rig, &mut app, &window);
        }
        assert_eq!((rig.state.window_output(&window), frame(&rig, &window), rig.state.locked_slot_of(&window)), (Some(first), tile, Some(Tile::TopRight)), "Undo with {pending:?} pending");
    });
}

#[test]
fn arrangement_escape_restores_zoom_after_a_move() {
    use crate::shell::tiling::Axis;
    use crate::state::AnvilState;
    isolated("input_handler::press_drag_tests::arrangement_escape_restores_zoom_after_a_move", || {
        for axis in [None, Some(Axis::Vertical), Some(Axis::Horizontal)] {
            let mut rig = Rig::start();
            let (mut app, window) = framed_at(&mut rig, Frame { x: 80, y: 60, width: 300, height: 200 });
            match axis {
                Some(axis) => rig.state.toggle_zoom_along(&window, axis),
                None => rig.state.zoom_to_part(&window, 0.75, None),
            }
            settle(&mut rig, &mut app, &window);
            let before = frame(&rig, &window);
            let from = middle(&rig, &window);
            press_with_alt(&mut rig, from);
            to(&mut rig, from.0 + 70., from.1 + 30.);
            assert_eq!(rig.state.snap_info().window, Some(window.id()));
            input(&mut rig, Input::Key { key: ESC, pressed: true });
            input(&mut rig, Input::Key { key: ESC, pressed: false });
            let_go(&mut rig);
            settle(&mut rig, &mut app, &window);
            assert_eq!(frame(&rig, &window), before);
            assert_eq!((AnvilState::<TestBackend>::zoomed_axis(&window), AnvilState::<TestBackend>::part_zoomed(&window)), (axis, axis.is_none().then_some(0.75)));
        }
    });
}

#[test]
fn arrangement_undo_restores_zoom_after_locking_on_the_next_display() {
    use crate::shell::tiling::Axis;
    use crate::state::AnvilState;
    isolated("input_handler::press_drag_tests::arrangement_undo_restores_zoom_after_locking_on_the_next_display", || {
        let mut failures = Vec::new();
        for (axis, drawn) in [None, Some(Axis::Vertical), Some(Axis::Horizontal)].into_iter().flat_map(|axis| [(axis, true), (axis, false)]) {
            let mut rig = Rig::start();
            let first = rig.panels[0].clone();
            rig.ask(&Request::SetWindowingMode { mode: WindowingMode::Standard, workspace: None, output: Some(first.name()) });
            rounds_wait(&mut rig);
            rig.state.settings.tiling.edge_snap = Some(true);
            let own = Frame { x: WIDTH + 20, y: 60, width: 300, height: 200 };
            let app = Window::framed(&mut rig, 1);
            let (mut app, window) = placed(&mut rig, app, 1, own);
            rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Halves, workspace: None, output: Some(first.name()) });
            rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(first.name()) });
            match axis {
                Some(axis) => rig.state.toggle_zoom_along(&window, axis),
                None => rig.state.zoom_to_part(&window, 0.75, None),
            }
            settle(&mut rig, &mut app, &window);
            let zoom = |rig: &Rig| (frame(rig, &window), AnvilState::<TestBackend>::zoomed_axis(&window), AnvilState::<TestBackend>::part_zoomed(&window));
            let before = zoom(&rig);
            assert_eq!((before.1, before.2), (axis, axis.is_none().then_some(0.75)));
            let from = (f64::from(before.0.loc.x + 30), f64::from(before.0.loc.y + before.0.size.h / 2));
            press_with_alt(&mut rig, from);
            to(&mut rig, from.0 + 10., from.1 + 10.);
            to(&mut rig, f64::from(WIDTH) - 20., 0.);
            assert_eq!(rig.state.snap_info().zone.as_deref(), Some("TopRight"));
            let_go(&mut rig);
            if drawn {
                for _ in 0..3 {
                    settle(&mut rig, &mut app, &window);
                }
                assert_eq!(rig.state.locked_slot_of(&window), Some(Tile::TopRight), "{axis:?} at {:?} after the drop, {:?}", frame(&rig, &window), rig.state.arrangement_names());
            }
            rig.state.undo_window_arrangement();
            for _ in 0..3 {
                settle(&mut rig, &mut app, &window);
            }
            let back = zoom(&rig);
            let badge = window.decoration().locked;
            rig.state.redo_window_arrangement();
            for _ in 0..3 {
                settle(&mut rig, &mut app, &window);
            }
            let redo = (rig.state.window_output(&window), rig.state.locked_slot_of(&window));
            if before != back || badge || redo != (Some(first.clone()), Some(Tile::TopRight)) {
                failures.push((axis, drawn, before, back, badge, redo.0.map(|o| o.name()), redo.1));
            }
        }
        assert!(failures.is_empty(), "zoom before and after Undo, lock badge, then Redo display and slot: {failures:?}");
    });
}

#[test]
fn arrangement_undo_keeps_the_standard_frame_of_a_minimized_window() {
    isolated("input_handler::press_drag_tests::arrangement_undo_keeps_the_standard_frame_of_a_minimized_window", || {
        let mut failures = Vec::new();
        for minimized_at_start in [false, true] {
            let mut rig = Rig::start();
            rounds_wait(&mut rig);
            let (mut app, window) = framed_at(&mut rig, Frame { x: 80, y: 60, width: 300, height: 200 });
            let own = frame(&rig, &window);
            if minimized_at_start {
                rig.request_ok(Request::Minimize { id: window.id() });
            }
            let output = rig.panels[0].name();
            rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(output) });
            if minimized_at_start {
                assert!(window.meta().minimized.get());
                rig.state.restore(&window);
            }
            rig.state.auto_tick();
            for _ in 0..3 {
                settle(&mut rig, &mut app, &window);
            }
            assert!(rig.state.auto_tiled(&window), "window was minimized at start: {minimized_at_start}");
            let tile = frame(&rig, &window);
            assert_ne!(tile, own);
            if !minimized_at_start {
                rig.request_ok(Request::Minimize { id: window.id() });
            }
            rig.state.undo_window_arrangement();
            if !minimized_at_start {
                assert!(window.meta().minimized.get(), "Undo brought a minimized window back");
                rig.state.restore(&window);
            }
            for _ in 0..3 {
                settle(&mut rig, &mut app, &window);
            }
            let back = frame(&rig, &window);
            if own != back {
                failures.push((minimized_at_start, own, tile, back));
            }
        }
        assert!(failures.is_empty(), "minimized when Auto began or ended, own frame, tile and restored frame: {failures:?}");
    });
}

#[test]
fn arrangement_guide_does_not_swap_with_a_window_minimized_while_dragging() {
    isolated("input_handler::press_drag_tests::arrangement_guide_does_not_swap_with_a_window_minimized_while_dragging", || {
        for restored in [true, false] {
            let mut rig = Rig::start();
            let (mut app, held) = framed_at(&mut rig, Frame { x: 20, y: 60, width: 220, height: 160 });
            let neighbor = Window::framed(&mut rig, 2);
            let (_neighbor, target) = placed(&mut rig, neighbor, 2, Frame { x: 340, y: 150, width: 260, height: 200 });
            let theirs = frame(&rig, &target);
            let from = middle(&rig, &held);
            press_with_alt(&mut rig, from);
            to(&mut rig, from.0 + 20., from.1 + 20.);
            input(&mut rig, Input::Key { key: ALT, pressed: false });
            let letter = letter_for(&rig, &format!("Window {}", target.id()));
            rig.request_ok(Request::Minimize { id: target.id() });
            if restored {
                rig.state.restore(&target);
            }
            input(&mut rig, Input::Key { key: letter, pressed: true });
            input(&mut rig, Input::Key { key: letter, pressed: false });
            button(&mut rig, BTN_LEFT, false);
            settle(&mut rig, &mut app, &held);
            assert_eq!(target.meta().minimized.get(), !restored);
            assert_eq!(frame(&rig, &held) == theirs, restored, "the guide can swap with the target only after it returns");
        }
    });
}

#[test]
fn scrolling_columns_stay_off_the_full_screen_next_door() {
    use smithay::{
        backend::{
            allocator::Fourcc,
            renderer::{Bind, Color32F, ExportMem, Offscreen, damage::OutputDamageTracker, pixman::PixmanRenderer},
        },
        utils::Transform,
    };
    use wayland_client::protocol::wl_pointer::ButtonState::{Pressed, Released};

    // Screenshot's Screen choice captures the display under the pointer.
    fn screen(rig: &Rig) -> Vec<u8> {
        let name = rig.state.display_to_capture().unwrap();
        let output = rig.panels.iter().find(|o| o.name() == name).unwrap();
        let mut renderer = PixmanRenderer::new().unwrap();
        let (elements, background, scale) = crate::render::capture_elements(&mut renderer, output, &rig.state.space, Vec::new(), None, Color32F::BLACK, false, None, false);
        let size = (WIDTH, HEIGHT);
        let mut image = renderer.create_buffer(Fourcc::Abgr8888, size.into()).unwrap();
        let mut fb = renderer.bind(&mut image).unwrap();
        let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
        tracker.render_output(&mut renderer, &mut fb, 0, &elements, background).unwrap();
        let copy = renderer.copy_framebuffer(&fb, Rectangle::from_size(size.into()), Fourcc::Abgr8888).unwrap();
        renderer.map_texture(&copy).unwrap().to_vec()
    }

    isolated("input_handler::press_drag_tests::scrolling_columns_stay_off_the_full_screen_next_door", || {
        let mut rig = Rig::start();
        let mut film = Window::on_panel(&mut rig, 1, false);
        film.go_fullscreen(&mut rig);
        film.follow_sizes(&mut rig);
        rig.state.space.refresh();
        let other = rig.panels[1].clone();
        assert!(crate::shell::shown_fullscreen(&rig.state.space, &other).is_some());
        to(&mut rig, f64::from(WIDTH + WIDTH / 2), f64::from(HEIGHT / 2));
        let before = screen(&rig);

        let mut columns = auto_tiles(&mut rig, 4);
        let first = rig.panels[0].name();
        rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Scrolling, workspace: None, output: Some(first) });
        all_drawn(&mut rig, &mut columns);
        let left = columns.iter().min_by_key(|(_, w)| frame(&rig, w).loc.x).unwrap().1.clone();
        rig.state.focus_window(&left);
        rig.state.auto_tick();
        all_drawn(&mut rig, &mut columns);

        let (x, y) = middle(&rig, &left);
        to(&mut rig, x, y);
        assert!(screen(&rig) != before, "the first display should show the columns");
        button(&mut rig, BTN_LEFT, true);
        button(&mut rig, BTN_LEFT, false);
        let (app, _) = columns.iter_mut().find(|(_, w)| *w == left).unwrap();
        assert_eq!(app.take_buttons(&mut rig), [Pressed, Released]);

        // Click through the middle of the largest hidden column on the second display.
        let area = rig.state.space.output_geometry(&other).unwrap();
        let overlap = columns.iter().filter_map(|(_, w)| frame(&rig, w).intersection(area)).max_by_key(|r| r.size.w).expect("no column crossed the display seam");
        let at = overlap.loc + overlap.size.downscale(2).to_point();
        to(&mut rig, f64::from(at.x), f64::from(at.y));
        let after = screen(&rig);
        button(&mut rig, BTN_LEFT, true);
        button(&mut rig, BTN_LEFT, false);
        let changed = before.chunks_exact(4).zip(after.chunks_exact(4)).filter(|(a, b)| a != b).count();
        assert_eq!((changed, film.take_buttons(&mut rig)), (0, vec![Pressed, Released]), "changed pixels and buttons received by the full-screen window");
    });
}

#[test]
fn an_upgrade_keeps_the_main_tile_and_stack_when_the_main_app_disconnects_first() {
    isolated_with_env("input_handler::press_drag_tests::an_upgrade_keeps_the_main_tile_and_stack_when_the_main_app_disconnects_first", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
        let stack = |r: &Rig| r.state.space.elements().map(|w| (w.app_id(), frame(r, w))).collect::<Vec<_>>();
        let before = {
            let mut rig = Rig::start();
            let mut tiles = auto_tiles(&mut rig, 3);
            let main = tiles.iter().position(|(_, w)| rig.state.is_main(w)).unwrap();
            let (app, front) = tiles.remove(main);
            rig.state.focus_window(&front);
            let before = stack(&rig);
            assert_eq!(before.last().unwrap().0, front.app_id());

            // An exec closes the Wayland socket. The other windows take
            // the room and keyboard before app_server is told to reload.
            drop(app);
            rig.until("the main app did not disconnect", |r| r.state.space.element_location(&front).is_none());
            rig.state.auto_tick();
            all_drawn(&mut rig, &mut tiles);
            assert!(tiles.iter().any(|(_, w)| rig.state.is_main(w)));
            rig.state.save_layout();
            before
        };

        let (closed, remaining) = {
            let mut rig = Rig::start();
            let mut back: Vec<_> = [0, 2, 4].into_iter().map(|n| Window::returning(&mut rig, n, None)).collect();
            rig.state.auto_tick();
            all_drawn(&mut rig, &mut back);
            rig.state.check_restored();
            assert_eq!(stack(&rig), before);
            assert_eq!(rig.state.focused_window().unwrap().app_id(), before.last().unwrap().0);

            // Closing the window on a live connection gives up its tile.
            // Only the other two windows should have room after reload.
            let main = back.iter().position(|(_, w)| rig.state.is_main(w)).unwrap();
            back.remove(main).0.accept_close(&mut rig);
            rig.state.auto_tick();
            all_drawn(&mut rig, &mut back);
            rig.state.save_layout();
            (main, stack(&rig))
        };

        let mut rig = Rig::start();
        let mut back: Vec<_> = (0..3).filter(|&i| i != closed).map(|i| Window::returning(&mut rig, 2 * i as i32, None)).collect();
        rig.state.auto_tick();
        all_drawn(&mut rig, &mut back);
        assert_eq!(stack(&rig), remaining);
    });
}

#[test]
fn a_scrolled_out_column_reopens_at_its_width_in_standard_mode() {
    isolated("input_handler::press_drag_tests::a_scrolled_out_column_reopens_at_its_width_in_standard_mode", || {
        for from_left in [true, false] {
            let mut rig = Rig::start();
            let panel = rig.panels[0].clone();
            let mut columns = auto_tiles(&mut rig, 4);
            rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Scrolling, workspace: None, output: Some(panel.name()) });
            all_drawn(&mut rig, &mut columns);
            let mut order: Vec<usize> = (0..columns.len()).collect();
            order.sort_by_key(|&i| frame(&rig, &columns[i].1).loc.x);
            if from_left {
                order.reverse();
            }
            rig.state.focus_window(&columns[order[0]].1);
            rig.state.note_recent();
            rig.state.auto_tick();
            all_drawn(&mut rig, &mut columns);
            let index = *order.last().unwrap();
            let hidden = frame(&rig, &columns[index].1);
            let room = rig.state.tile_area(&panel).unwrap();
            assert!(!hidden.overlaps(room), "column {hidden:?} still visible in {room:?}");
            columns.remove(index).0.accept_close(&mut rig);
            for (mut app, _) in columns {
                app.accept_close(&mut rig);
            }

            rig.ask(&Request::SetWindowingMode { mode: WindowingMode::Standard, workspace: None, output: Some(panel.name()) });
            panel.change_current_state(None, None, Some(smithay::output::Scale::Fractional(1.25)), None);
            let area = rig.state.tile_area(&panel).unwrap();
            let (mut app, window) = Window::returning(&mut rig, index as i32 * 2, None);
            settle(&mut rig, &mut app, &window);
            rig.state.check_restored();
            let back = frame(&rig, &window);
            assert!(area.contains_rect(back), "restored {back:?} outside {area:?}");
            assert_eq!(back.size.w, (hidden.size.w as f32 / room.size.w as f32 * area.size.w as f32).round() as i32);
            assert_eq!(back.size.h, area.size.h);
        }
    });
}

#[test]
fn a_returning_fullscreen_window_gets_the_size_of_the_requested_display() {
    isolated_with_env("input_handler::press_drag_tests::a_returning_fullscreen_window_gets_the_size_of_the_requested_display", &[("WAYLAND_DISPLAY", "wayland-layout")], || {
        {
            let mut rig = Rig::start();
            let first = rig.panels[0].name();
            let (_app, window) = Window::returning(&mut rig, 1, Some(&first));
            rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(first) });
            assert!(rig.state.auto_tiled(&window));
            rig.state.save_layout();
        }

        // The app asks for a different display before it draws. Its old
        // tile on the first display must not pull it back during reload.
        let mut rig = Rig::start();
        let other = rig.panels[1].clone();
        other.change_current_state(None, None, Some(smithay::output::Scale::Fractional(1.25)), None);
        let screen = rig.state.space.output_geometry(&other).unwrap();
        let (mut app, window) = Window::returning(&mut rig, 1, Some(&other.name()));
        assert_eq!(app.told(&mut rig), (Some((screen.size.w, screen.size.h)), true));
        rig.state.auto_tick();
        rig.state.check_restored();
        rig.state.space.refresh();
        assert_eq!(frame(&rig, &window), screen);
        assert!(crate::shell::shown_fullscreen(&rig.state.space, &other).is_some());
    });
}

#[test]
fn arrangement_guide_excludes_columns_clipped_to_the_other_display() {
    isolated("input_handler::press_drag_tests::arrangement_guide_excludes_columns_clipped_to_the_other_display", || {
        let mut rig = Rig::start();
        let other = rig.panels[1].clone();
        let app = Window::framed(&mut rig, 1);
        let (mut app, held) = placed(&mut rig, app, 1, Frame { x: WIDTH + 60, y: 80, width: 240, height: 200 });
        let mut columns = auto_tiles(&mut rig, 4);
        let first = rig.panels[0].name();
        rig.request_ok(Request::SetTilingLayout { layout: TilingLayout::Scrolling, workspace: None, output: Some(first) });
        all_drawn(&mut rig, &mut columns);
        let left = columns.iter().min_by_key(|(_, w)| frame(&rig, w).loc.x).unwrap().1.clone();
        rig.state.focus_window(&left);
        rig.state.auto_tick();
        all_drawn(&mut rig, &mut columns);
        rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(other.name()) });
        settle(&mut rig, &mut app, &held);
        let area = rig.state.tile_area(&other).unwrap();
        assert!(columns.iter().any(|(_, w)| frame(&rig, w).overlaps(area) && w.kept_to().is_some_and(|clip| !clip.overlaps(area))), "no hidden column crosses the display seam");
        rig.request_ok(Request::RunShortcut { id: "show-places".into(), window: Some(held.id()), output: None });
        let guide = rig.state.snap_info();
        assert_eq!(guide.output, Some(other.name()));
        assert!(!guide.pads.iter().any(|pad| pad.place.starts_with("Window ")), "the guide offers a hidden column: {:?}", guide.pads);
    });
}

/// Taken again while Escape glides it back to its slot, a tile let go at
/// the other edge is in that slot, as large, and stays there: its way back
/// is over.
#[test]
fn a_tile_taken_as_it_glides_back_stays_in_the_slot_it_is_let_go_at() {
    isolated("input_handler::press_drag_tests::a_tile_taken_as_it_glides_back_stays_in_the_slot_it_is_let_go_at", || {
        let mut rig = Rig::start();
        rounds_wait(&mut rig);
        rig.state.settings.tiling.edge_snap = Some(true);
        let mut tiles = auto_tiles(&mut rig, 1);
        let (app, window) = &mut tiles[0];
        rig.request_ok(Request::LockSlot { id: window.id(), tile: Some(Tile::Right) });
        for _ in 0..3 {
            settle(&mut rig, app, window);
        }
        let from = middle(&rig, window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 - 60.0, from.1 + 30.0);
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        let_go(&mut rig);
        assert!(rig.state.gliding(window), "it isn't on its way back");

        let from = middle(&rig, window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 - 20.0, from.1);
        to(&mut rig, 0.0, f64::from(HEIGHT) / 2.0);
        let snap = rig.state.snap_info();
        assert_eq!(snap.zone.as_deref(), Some("Left"));
        let_go(&mut rig);
        for _ in 0..3 {
            settle(&mut rig, app, window);
        }
        let at = frame(&rig, window);
        assert_eq!(Some(Frame { x: at.loc.x, y: at.loc.y, width: at.size.w, height: at.size.h }), snap.outline, "let go: where the outline was");
        assert_eq!(rig.state.locked_slot_of(window), Some(Tile::Left));
        assert!(!app.resizing(&mut rig), "in its slot, it's still told it's being resized");
    });
}

#[test]
fn arrangement_guide_removes_the_padlock_when_a_tile_leaves_its_display() {
    isolated("input_handler::press_drag_tests::arrangement_guide_removes_the_padlock_when_a_tile_leaves_its_display", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.edge_snap = Some(true);
        let mut tiles = auto_tiles(&mut rig, 2);
        let window = tiles[0].1.clone();
        rig.request_ok(Request::LockSlot { id: window.id(), tile: Some(Tile::Left) });
        all_drawn(&mut rig, &mut tiles);
        assert!(window.decoration().locked);
        let from = middle(&rig, &window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 20., from.1 + 20.);
        to(&mut rig, f64::from(2 * WIDTH - 1), f64::from(HEIGHT) / 2.);
        assert_eq!(rig.state.snap_info().zone.as_deref(), Some("Right"));
        let_go(&mut rig);
        all_drawn(&mut rig, &mut tiles);
        assert!(!rig.state.auto_tiled(&window));
        assert_eq!(rig.state.locked_slot_of(&window), None);
        assert!(!window.decoration().locked, "the tab still shows a padlock in Standard mode");
    });
}

#[test]
fn arrangement_guide_clears_tab_join_when_the_display_disappears() {
    isolated("input_handler::press_drag_tests::arrangement_guide_clears_tab_join_when_the_display_disappears", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.edge_snap = Some(false);
        let (_under, under) = framed_at(&mut rig, Frame { x: 0, y: 60, width: 300, height: 360 });
        let app = Window::framed(&mut rig, 2);
        let (_app, window) = placed(&mut rig, app, 2, Frame { x: 320, y: 100, width: 280, height: 200 });
        *window.meta().owner.borrow_mut() = under.meta().owner.borrow().clone();
        let home = frame(&rig, &window);
        let tab = window.decoration().tab_layout(&window.window_label(), window.content_size());
        to(&mut rig, f64::from(home.loc.x + tab.x + tab.width / 2), f64::from(home.loc.y + 8));
        button(&mut rig, BTN_LEFT, true);
        to(&mut rig, f64::from(home.loc.x + tab.x + tab.width / 2 - 10), f64::from(home.loc.y + 13));
        rig.step();
        to(&mut rig, 100., 240.);
        rig.step();
        assert!(window.meta().ghost.get(), "the other window should offer to receive the tab");
        rig.detach("DSI-1");
        rig.state.snap_tick();
        assert!(!window.meta().ghost.get(), "the tab still offers to join the window on the missing display");
        button(&mut rig, BTN_LEFT, false);
    });
}

/// A finger drags a window over another of the same app, which could take
/// it as a tab, and on to 10 points from the screen's edge, still over
/// that window: the edge's outline shows and the window is no longer
/// drawn faint, as one about to become a tab is, since letting go puts it
/// at the edge.
#[test]
fn a_finger_at_an_edge_over_the_apps_own_window_places_it_at_the_edge() {
    isolated("input_handler::press_drag_tests::a_finger_at_an_edge_over_the_apps_own_window_places_it_at_the_edge", || {
        let mut rig = Rig::start();
        rig.state.settings.tiling.edge_snap = Some(true);
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let (_under_app, under) = framed_at(&mut rig, Frame { x: 0, y: 60, width: 300, height: 360 });
        let app = Window::framed(&mut rig, 2);
        let (mut app, window) = placed(&mut rig, app, 2, Frame { x: 320, y: 100, width: 280, height: 200 });
        // One app's two windows, as when it opens both on one connection.
        *window.meta().owner.borrow_mut() = under.meta().owner.borrow().clone();
        let home = frame(&rig, &window);
        let tab = window.decoration().tab_layout(&window.window_label(), window.content_size());
        let on_tab = (f64::from(home.loc.x + tab.x + tab.width / 2), f64::from(home.loc.y + 8));
        finger_down(&mut rig, &screen, on_tab);
        finger_to(&mut rig, &screen, (on_tab.0 - 10.0, on_tab.1 + 5.0));
        rig.step();
        finger_to(&mut rig, &screen, (100.0, 240.0));
        assert!(window.meta().ghost.get(), "over its app's other window: it could be a tab there");
        assert_eq!(rig.state.snap_info().zone, None);

        finger_to(&mut rig, &screen, (10.0, 240.0));
        assert_eq!(rig.state.own_window_under(&window, (10.0, 240.0).into()).map(|(w, _)| w), Some(under), "still over that window");
        let snap = rig.state.snap_info();
        assert_eq!(snap.zone.as_deref(), Some("Left"), "10 points from the left edge");
        assert!(!window.meta().ghost.get(), "at the edge it is no tab of the window under it");
        rig.up(&screen, Some(0));
        settle(&mut rig, &mut app, &window);
        let placed = frame(&rig, &window);
        assert_eq!(snap.outline, Some(Frame { x: placed.loc.x, y: placed.loc.y, width: placed.size.w, height: placed.size.h }), "let go: where the outline was");
    });
}

#[test]
fn escape_over_a_resize_put_away_reaches_no_app() {
    isolated("input_handler::press_drag_tests::escape_over_a_resize_put_away_reaches_no_app", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, behind) = placed(&mut rig, other, 1, Frame { x: 700, y: 60, width: 300, height: 200 });
        rig.request_ok(Request::Activate { id: window.id() });

        // Escape over a resize still going on reaches its app.
        let at = frame(&rig, &window);
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        to(&mut rig, f64::from(at.loc.x - 20), f64::from(at.loc.y + at.size.h / 2));
        assert!(resizing_by_pointer(&rig), "its edge resizes it");
        app.take_keys(&mut rig);
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert_eq!(app.take_keys(&mut rig), [ESC, ESC], "Escape over a resize going on didn't reach its app");

        // Put away with the button still down, the keyboard goes to
        // another window, and Escape reaches neither.
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.request_ok(Request::Activate { id: behind.id() });
        other.take_keys(&mut rig);
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert!(other.take_keys(&mut rig).is_empty(), "Escape over a resize put away reached the window behind");
        button(&mut rig, BTN_LEFT, false);
    });
}

#[test]
fn a_window_its_app_takes_from_the_screen_is_moved_no_more() {
    isolated("input_handler::press_drag_tests::a_window_its_app_takes_from_the_screen_is_moved_no_more", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, behind) = placed(&mut rig, other, 1, Frame { x: 700, y: 60, width: 300, height: 200 });

        // Moved with its guide up, then taken from the screen by its app:
        // the guide goes, and its letters are typed into the window that
        // has the keyboard.
        let from = middle(&rig, &window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 40.0, from.1 + 20.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the move has its guide");
        app.unmap(&mut rig);
        rig.request_ok(Request::Activate { id: behind.id() });
        assert!(rig.state.snap_info().window.is_none(), "the guide outlived the window");
        let theirs = frame(&rig, &behind);
        other.take_keys(&mut rig);
        input(&mut rig, Input::Key { key: J, pressed: true });
        input(&mut rig, Input::Key { key: J, pressed: false });
        assert_eq!(other.take_keys(&mut rig), [J, J], "the letter didn't reach the window with the keyboard");
        assert_eq!(frame(&rig, &behind), theirs, "the letter moved the window with the keyboard");
        button(&mut rig, BTN_LEFT, false);
    });
}

#[test]
fn a_window_its_app_takes_from_the_screen_is_resized_no_more() {
    isolated("input_handler::press_drag_tests::a_window_its_app_takes_from_the_screen_is_resized_no_more", || {
        let mut rig = Rig::start();
        rig.add(&test_touch_device(1, "left", "DSI-1"));
        // Two windows tiled side by side, the left one's edge dragged by
        // the pointer, and the left one taken from the screen.
        let ((mut left, a), (mut right, _)) = tiled_pair(&mut rig);
        let at = frame(&rig, &a);
        let edge = (f64::from(at.loc.x + at.size.w - 2), f64::from(at.loc.y + at.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        to(&mut rig, edge.0 + 30.0, edge.1);
        assert!(rig.state.drag_in_rounds() && right.resizing(&mut rig), "its neighbour follows the edge");
        left.unmap(&mut rig);
        assert!(!rig.state.drag_in_rounds(), "the drag outlived the window");
        assert!(!either_resizing(&mut rig, &mut left, &mut right), "an app is still told it's being resized");
        button(&mut rig, BTN_LEFT, false);
    });
}

#[test]
fn a_held_press_or_finger_outlives_its_window() {
    isolated("input_handler::press_drag_tests::a_held_press_or_finger_outlives_its_window", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let mut other = Window::framed(&mut rig, 1);

        // Escape ends a move with the button still down, then the window's
        // app quits: the press is held all the same, and its release
        // reaches the window under the pointer no more than its motion.
        let from = middle(&rig, &window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 40.0, from.1 + 20.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        app.take_keys(&mut rig);
        drop(app);
        rig.step();
        rig.step();
        other.take_buttons(&mut rig);
        to(&mut rig, 800.0, 220.0);
        assert!(rig.state.pointer.is_grabbed() && rig.state.pointer.current_focus().is_none(), "the press was let go of when its window went");
        button(&mut rig, BTN_LEFT, false);
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");

        // The same with a finger: once its window's app has quit, another
        // finger reaches nothing while the first is held.
        let first = Window::framed_touch(&mut rig, 2);
        let (mut first, a) = placed(&mut rig, first, 2, Frame { x: 20, y: 60, width: 260, height: 180 });
        let second = Window::framed_touch(&mut rig, 4);
        let (mut second, b) = placed(&mut rig, second, 4, Frame { x: 340, y: 60, width: 260, height: 180 });
        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        first.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 + 30.0));
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        first.take_keys(&mut rig);
        drop(first);
        rig.step();
        rig.step();
        second.take_touch(&mut rig);
        let (fx, fy) = on_screen(middle(&rig, &b).0, middle(&rig, &b).1);
        rig.down(&screen, Some(1), fx, fy);
        rig.up(&screen, Some(1));
        assert!(second.take_touch(&mut rig).is_empty(), "another finger reached a window while the first was held");
        rig.up(&screen, Some(0));
    });
}

#[test]
fn a_held_finger_lets_the_other_fingers_lift() {
    isolated("input_handler::press_drag_tests::a_held_finger_lets_the_other_fingers_lift", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 20, y: 60, width: 260, height: 180 });
        let other = Window::framed_touch(&mut rig, 2);
        let (mut other, b) = placed(&mut rig, other, 2, Frame { x: 340, y: 60, width: 260, height: 180 });

        // A finger on each window, then the first moves its window and
        // Escape ends the move: the other window's finger still lifts.
        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        let (fx, fy) = on_screen(middle(&rig, &b).0, middle(&rig, &b).1);
        rig.down(&screen, Some(1), fx, fy);
        assert!(matches!(other.take_touch(&mut rig)[..], [Touch::Down(_)]), "the other window has its finger");
        app.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 + 30.0));
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        rig.up(&screen, Some(1));
        assert!(other.take_touch(&mut rig).iter().any(|t| matches!(t, Touch::Up(_))), "the other window's finger never lifted for its app");
        rig.up(&screen, Some(0));
    });
}

#[test]
fn a_spent_touch_moves_and_resizes_nothing() {
    isolated("input_handler::press_drag_tests::a_spent_touch_moves_and_resizes_nothing", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (_other, b) = placed(&mut rig, other, 1, Frame { x: 420, y: 280, width: 180, height: 140 });

        // A finger resizes it and its app takes it off the screen. Asked
        // again with the same finger still down, no resize begins, but the
        // pointer can still resize a window.
        let from = middle(&rig, &window);
        finger_down(&mut rig, &screen, from);
        app.ask_resize(&mut rig, ResizeEdge::Right);
        finger_to(&mut rig, &screen, (from.0 + 30.0, from.1));
        drawn(&mut rig, &mut app, &window);
        app.unmap(&mut rig);
        // (Shown again, it's put back where it was, clear of the other.)
        drawn(&mut rig, &mut app, &window);
        window.meta().placed.set(true);
        rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 100, y: 60, width: 300, height: 200 } });
        drawn(&mut rig, &mut app, &window);
        let size = frame(&rig, &window).size;
        app.ask_resize(&mut rig, ResizeEdge::Right);
        finger_to(&mut rig, &screen, (from.0 + 90.0, from.1));
        drawn(&mut rig, &mut app, &window);
        assert!(!app.resizing(&mut rig), "the spent finger began a resize");
        assert_eq!(frame(&rig, &window).size, size, "the spent finger resized it");
        let at = frame(&rig, &b);
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let resizing = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(resizing, "the pointer can't resize a window while the spent finger is down");
        rig.up(&screen, Some(0));
        drawn(&mut rig, &mut app, &window);

        // A finger moves it and its app takes it off the screen. Asked
        // again with the same finger, no move begins.
        let from = middle(&rig, &window);
        finger_down(&mut rig, &screen, from);
        app.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 30.0, from.1 + 20.0));
        app.unmap(&mut rig);
        drawn(&mut rig, &mut app, &window);
        window.meta().placed.set(true);
        rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 100, y: 60, width: 300, height: 200 } });
        drawn(&mut rig, &mut app, &window);
        let there = top(&rig, &window);
        app.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 80.0, from.1 + 60.0));
        assert_eq!(top(&rig, &window), there, "the spent finger moved it");
        rig.up(&screen, Some(0));
    });
}

#[test]
fn a_held_press_takes_every_button_before_the_switcher() {
    isolated("input_handler::press_drag_tests::a_held_press_takes_every_button_before_the_switcher", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let _other = Window::framed(&mut rig, 1);

        // Escape ends a move with the left button still down, then the
        // switcher opens with the pointer over one of its cells.
        let from = middle(&rig, &window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 40.0, from.1 + 20.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        twitcher_with_the_pointer_on_a_cell(&mut rig);

        // The right button pressed over the cell chooses nothing, and the
        // press is held till both buttons are let go.
        button(&mut rig, BTN_RIGHT, true);
        assert!(rig.state.twitch.is_some(), "a button pressed while held chose a window");
        button(&mut rig, BTN_LEFT, false);
        assert!(rig.state.pointer.is_grabbed(), "the press was let go of with the right button still down");
        button(&mut rig, BTN_RIGHT, false);
        assert!(!rig.state.pointer.is_grabbed(), "the press is still held with both buttons up");
        input(&mut rig, Input::Key { key: COMMAND, pressed: false });
    });
}

#[test]
fn a_window_closed_mid_resize_lets_its_neighbour_go() {
    isolated("input_handler::press_drag_tests::a_window_closed_mid_resize_lets_its_neighbour_go", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        rounds_wait(&mut rig);
        let ((mut left, a), (mut right, _)) = tiled_pair(&mut rig);
        let third = Window::framed(&mut rig, 1);
        let (_third, c) = placed(&mut rig, third, 1, Frame { x: 700, y: 60, width: 300, height: 200 });

        // A finger resizes the left tile, its neighbour following, and the
        // left one's app closes it with the finger still down.
        finger_resizes_left_tile(&mut rig, &screen, &mut left, &a, &mut right);
        left.accept_close(&mut rig);
        right.sync(&mut rig);
        assert!(!right.resizing(&mut rig), "its neighbour is still told it's being resized");
        assert!(!rig.state.drag_in_rounds(), "the drag outlived the window");
        assert!(rig.state.round.is_none(), "a round still waits for the closed window");

        // The third window's edge resizes, and its neighbour stays let go.
        let theirs = frame(&rig, &c);
        let edge = (f64::from(theirs.loc.x + 2), f64::from(theirs.loc.y + theirs.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let resizing = resizing_by_pointer(&rig);
        to(&mut rig, edge.0 - 30.0, edge.1);
        button(&mut rig, BTN_LEFT, false);
        assert!(resizing, "the third's edge doesn't resize");
        right.sync(&mut rig);
        assert!(!right.resizing(&mut rig), "its neighbour is told it's being resized again");
        rig.up(&screen, Some(0));
    });
}

/// A mouse of its own, whose buttons app_server tells apart from
/// another's.
fn mouse(id: u64, name: &str) -> Dev {
    test_device(id, name, DeviceCapability::Pointer)
}

/// `code` pressed or let go on `mouse`.
fn click_with(rig: &mut Rig, mouse: &Dev, code: u32, pressed: bool) {
    rig.state.on_pointer_button::<Threaded>(Ev { time: 1000, device: mouse.clone(), data: Button { code, pressed } });
}

/// A click's delivery, the client's commit and the display it reached.
/// The pad can date the click from first contact. A mouse dates the press.
#[test]
fn a_fingers_rest_is_not_a_delay_delivering_the_click() {
    use crate::state::{felt_framed, felt_shown};
    use olo_protocol::Reply;
    use wayland_client::protocol::wl_pointer::ButtonState;

    isolated("input_handler::press_drag_tests::a_fingers_rest_is_not_a_delay_delivering_the_click", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        to(&mut rig, f64::from(WIDTH / 2), f64::from(HEIGHT / 2));
        let mut pad = mouse(2, "Tap pad");
        std::sync::Arc::get_mut(&mut pad.0).unwrap().tap_fingers = 1;
        for device in [test_device(1, "Gesture pad", DeviceCapability::Gesture), pad, mouse(3, "Mouse")] {
            let now = crate::contacts::now_us();
            for (time, pressed) in [(now - 96_000, true), (now, false)] {
                rig.state.on_pointer_button::<Threaded>(Ev { time, device: device.clone(), data: Button { code: BTN_LEFT, pressed } });
            }
            assert_eq!(app.take_buttons(&mut rig), [ButtonState::Pressed, ButtonState::Released]);
            app.title(&mut rig, &device.sysname);
            rig.state.space.refresh();
            felt_framed(&mut rig.state.felt, &rig.state.space, &rig.panels[0]);
            felt_shown(&mut rig.state.felt, &rig.panels[0]);
        }
        let (Reply::Timings { timings }, _) = rig.ask(&Request::Timings { quiet: true }) else { panic!("missing timings") };
        let clicks: Vec<_> = timings.felt.iter().filter(|t| t.what == "click").map(|t| t.to_here_us).collect();
        assert!(matches!(clicks.as_slice(), [None, None, Some(96_000..)]), "{clicks:?}");
    });
}

/// An Alt drag from `from` by `mouse`'s left button, ended by Escape:
/// the press is held till it's let go (`HeldPress`).
fn held_by(rig: &mut Rig, mouse: &Dev, from: (f64, f64)) {
    input(rig, Input::Key { key: ALT, pressed: true });
    to(rig, from.0, from.1);
    click_with(rig, mouse, BTN_LEFT, true);
    to(rig, from.0 + 40.0, from.1 + 20.0);
    input(rig, Input::Key { key: ALT, pressed: false });
    input(rig, Input::Key { key: ESC, pressed: true });
    input(rig, Input::Key { key: ESC, pressed: false });
    assert!(rig.state.pointer.is_grabbed(), "the press isn't held");
}

#[test]
fn a_held_press_ends_when_its_buttons_go() {
    isolated("input_handler::press_drag_tests::a_held_press_ends_when_its_buttons_go", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
        let (first, second) = (mouse(21, "first"), mouse(22, "second"));

        // Escape ends a move with the button still down, then the mouse
        // holding it goes: nothing is held, and the window under the
        // pointer has it.
        let from = middle(&rig, &window);
        held_by(&mut rig, &first, from);
        let there = middle(&rig, &b);
        to(&mut rig, there.0, there.1);
        other.take_buttons(&mut rig);
        rig.state.on_device_removed::<Threaded>(first);
        assert!(!rig.state.pointer.is_grabbed(), "the press is still held with its mouse gone");
        rig.step();
        let under = rig.state.surface_under(rig.state.pointer.current_location()).map(|(target, _)| target);
        assert!(under.is_some() && rig.state.pointer.current_focus() == under, "the window under the pointer doesn't have it");

        // Its button is up everywhere: another button clicked on another
        // mouse is a whole click for the window under the pointer.
        click_with(&mut rig, &second, BTN_RIGHT, true);
        click_with(&mut rig, &second, BTN_RIGHT, false);
        assert!(!rig.state.pointer.is_grabbed(), "the click kept the pointer after its release");
        assert_eq!(other.take_buttons(&mut rig).len(), 2, "the click didn't reach the window under the pointer");
    });
}

#[test]
fn a_held_press_lasts_till_its_own_mouse_lets_go() {
    isolated("input_handler::press_drag_tests::a_held_press_lasts_till_its_own_mouse_lets_go", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
        let (first, second) = (mouse(21, "first"), mouse(22, "second"));
        let there = middle(&rig, &b);

        // The same button clicked on another mouse lets go of nothing: the
        // press is held till the first mouse lets go.
        let from = middle(&rig, &window);
        held_by(&mut rig, &first, from);
        to(&mut rig, there.0, there.1);
        other.take_buttons(&mut rig);
        click_with(&mut rig, &second, BTN_LEFT, true);
        click_with(&mut rig, &second, BTN_LEFT, false);
        assert!(rig.state.pointer.is_grabbed(), "another mouse's click let go of the press");
        click_with(&mut rig, &first, BTN_LEFT, false);
        assert!(!rig.state.pointer.is_grabbed(), "the press is held after its mouse let go");
        assert!(other.take_buttons(&mut rig).is_empty(), "a button reached the window under the pointer while held");

        // Another mouse's button down when the first mouse goes: the press
        // is held till that one is let go too.
        let from = middle(&rig, &window);
        held_by(&mut rig, &first, from);
        to(&mut rig, there.0, there.1);
        click_with(&mut rig, &second, BTN_RIGHT, true);
        rig.state.on_device_removed::<Threaded>(first);
        assert!(rig.state.pointer.is_grabbed(), "the press was let go of with another mouse's button down");
        click_with(&mut rig, &second, BTN_RIGHT, false);
        assert!(!rig.state.pointer.is_grabbed(), "the press is held with every button up");
        assert!(other.take_buttons(&mut rig).is_empty(), "a button reached the window under the pointer while held");
    });
}

/// No round ends by the clock (`round_limit`): each ends by its windows'
/// drawing, however busy the computer is.
fn rounds_wait(rig: &mut Rig) {
    rig.state.round_limit = Duration::from_secs(3600);
}

/// A second finger taps `at`.
fn tap_second(rig: &mut Rig, screen: &Dev, at: (f64, f64)) {
    let (fx, fy) = on_screen(at.0, at.1);
    rig.down(screen, Some(1), fx, fy);
    rig.up(screen, Some(1));
}

#[test]
fn new_fingers_reach_no_window_while_one_moves_or_is_held() {
    isolated("input_handler::press_drag_tests::new_fingers_reach_no_window_while_one_moves_or_is_held", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 20, y: 60, width: 260, height: 180 });
        let other = Window::framed(&mut rig, 2);
        let (mut other, b) = placed(&mut rig, other, 2, Frame { x: 340, y: 60, width: 260, height: 180 });
        let there = middle(&rig, &b);
        other.take_buttons(&mut rig);

        // A finger moves a window: a second finger on a window that takes
        // no touch neither clicks it nor moves the pointer.
        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        app.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 + 30.0));
        let pointer = rig.state.pointer.current_location();
        tap_second(&mut rig, &screen, there);
        assert!(other.take_buttons(&mut rig).is_empty(), "a second finger clicked a window while the first moved one");
        assert_eq!(rig.state.pointer.current_location(), pointer, "a second finger moved the pointer while the first moved a window");

        // Escape ends the move and holds the finger: the same.
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        tap_second(&mut rig, &screen, there);
        assert!(other.take_buttons(&mut rig).is_empty(), "a second finger clicked a window while the first was held");
        assert_eq!(rig.state.pointer.current_location(), pointer, "a second finger moved the pointer while the first was held");

        // Once the first lifts, a tap clicks it.
        rig.up(&screen, Some(0));
        tap_second(&mut rig, &screen, there);
        assert!(!other.take_buttons(&mut rig).is_empty(), "a tap after the lift didn't click the window");
    });
}

#[test]
fn other_fingers_lift_during_a_fingers_move_or_resize() {
    isolated("input_handler::press_drag_tests::other_fingers_lift_during_a_fingers_move_or_resize", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 20, y: 60, width: 260, height: 180 });
        let other = Window::framed_touch(&mut rig, 2);
        let (mut other, c) = placed(&mut rig, other, 2, Frame { x: 340, y: 60, width: 260, height: 180 });

        // A finger on each window, then the first moves or resizes its
        // window: the other window's finger lifts for its app all the same.
        for how in ["move", "resize"] {
            let from = middle(&rig, &a);
            finger_down(&mut rig, &screen, from);
            let (fx, fy) = on_screen(middle(&rig, &c).0, middle(&rig, &c).1);
            rig.down(&screen, Some(1), fx, fy);
            assert!(matches!(other.take_touch(&mut rig)[..], [Touch::Down(_)]), "{how}: the other window hasn't its finger");
            if how == "move" {
                app.ask_move(&mut rig);
            } else {
                app.ask_resize(&mut rig, ResizeEdge::Right);
            }
            finger_to(&mut rig, &screen, (from.0 + 30.0, from.1));
            rig.up(&screen, Some(1));
            assert!(other.take_touch(&mut rig).iter().any(|t| matches!(t, Touch::Up(_))), "{how}: the other window's finger never lifted for its app");
            rig.up(&screen, Some(0));
            drawn(&mut rig, &mut app, &a);
        }
    });
}

#[test]
fn a_press_or_finger_outlives_the_window_it_moves() {
    isolated("input_handler::press_drag_tests::a_press_or_finger_outlives_the_window_it_moves", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let (app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
        let there = middle(&rig, &b);

        // An Alt drag, and the window's app quits with no Escape: the press
        // is held, and its release reaches the window under the pointer no
        // more than its motion.
        let from = middle(&rig, &window);
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 + 40.0, from.1 + 20.0);
        drop(app);
        rig.step();
        rig.step();
        other.take_buttons(&mut rig);
        to(&mut rig, there.0, there.1);
        assert!(rig.state.pointer.is_grabbed() && rig.state.pointer.current_focus().is_none(), "the move's press was let go of when its window went");
        let_go(&mut rig);
        assert!(other.take_buttons(&mut rig).is_empty(), "the move's release reached the window under the pointer");
        assert!(!rig.state.pointer.is_grabbed(), "the press is held after its release");

        // The same for a resize by the window's edge.
        let app = Window::framed(&mut rig, 3);
        let (app, window) = placed(&mut rig, app, 3, Frame { x: 100, y: 60, width: 300, height: 200 });
        let at = frame(&rig, &window);
        let edge = (f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        assert!(resizing_by_pointer(&rig), "the edge doesn't resize");
        to(&mut rig, edge.0 - 30.0, edge.1);
        drop(app);
        rig.step();
        rig.step();
        other.take_buttons(&mut rig);
        to(&mut rig, there.0, there.1);
        assert!(rig.state.pointer.is_grabbed() && rig.state.pointer.current_focus().is_none(), "the resize's press was let go of when its window went");
        button(&mut rig, BTN_LEFT, false);
        assert!(other.take_buttons(&mut rig).is_empty(), "the resize's release reached the window under the pointer");
        assert!(!rig.state.pointer.is_grabbed(), "the resize's press is held after its release");

        // The same for a finger: another finger reaches nothing till the
        // first lifts.
        let first = Window::framed_touch(&mut rig, 4);
        let (mut first, a) = placed(&mut rig, first, 4, Frame { x: 20, y: 300, width: 260, height: 160 });
        let second = Window::framed_touch(&mut rig, 5);
        let (mut second, c) = placed(&mut rig, second, 5, Frame { x: 340, y: 300, width: 260, height: 160 });
        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        first.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 - 30.0));
        drop(first);
        rig.step();
        rig.step();
        second.take_touch(&mut rig);
        let at = middle(&rig, &c);
        tap_second(&mut rig, &screen, at);
        assert!(second.take_touch(&mut rig).is_empty(), "another finger reached a window while the first was down");
        rig.up(&screen, Some(0));
        let at = middle(&rig, &c);
        tap_second(&mut rig, &screen, at);
        assert!(!second.take_touch(&mut rig).is_empty(), "a finger after the lift didn't reach the window");
    });
}

#[test]
fn a_window_put_away_mid_round_holds_back_no_neighbour() {
    isolated("input_handler::press_drag_tests::a_window_put_away_mid_round_holds_back_no_neighbour", || {
        for way in ["put away", "taken off the screen", "off the screen before a layout"] {
            let mut rig = Rig::start();
            rounds_wait(&mut rig);
            let screen = test_touch_device(1, "left", "DSI-1");
            rig.add(&screen);
            let ((mut left, a), (mut right, _)) = tiled_pair(&mut rig);

            // Auto-tiled with a third, the left one's app takes it off the
            // screen (a null buffer) and draws nothing more, then the third
            // is minimized: the layout's round sizes the other two, and
            // doesn't wait for the one off the screen.
            if way == "off the screen before a layout" {
                let output = rig.state.space.outputs().next().unwrap().name();
                rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(output) });
                let third = Window::framed(&mut rig, 1);
                let (mut third, c) = placed(&mut rig, third, 1, Frame { x: 700, y: 60, width: 300, height: 200 });
                for _ in 0..2 {
                    left.sync(&mut rig);
                    right.sync(&mut rig);
                    third.sync(&mut rig);
                }
                left.unmap_for_good(&mut rig);
                right.sync(&mut rig);
                third.sync(&mut rig);
                assert!(rig.state.round.is_none(), "a round was on its way before the layout");
                let surface = a.wl_surface().unwrap().into_owned();
                rig.request_ok(Request::Minimize { id: c.id() });
                let waited = rig.state.round.as_ref().is_some_and(|r| r.waits_for(&surface));
                right.sync(&mut rig);
                right.sync(&mut rig);
                assert!(!waited && rig.state.round.is_none(), "the layout's round waits for the window {way}");
                continue;
            }

            // A finger drags the edge between them, and the left one goes
            // before it has drawn the step: the round shows without it.
            finger_resizes_left_tile(&mut rig, &screen, &mut left, &a, &mut right);
            let surface = a.wl_surface().unwrap().into_owned();
            assert!(rig.state.round.as_ref().is_some_and(|r| r.waits_for(&surface)), "the left one has drawn the step already");
            if way == "put away" {
                rig.request_ok(Request::Minimize { id: a.id() });
            } else {
                left.unmap_for_good(&mut rig);
            }
            right.sync(&mut rig);
            right.sync(&mut rig);
            assert!(rig.state.round.is_none(), "the round still waits for the window {way}");

            // Its app then closes it: nothing waits for it either.
            left.accept_close(&mut rig);
            right.sync(&mut rig);
            assert!(rig.state.round.is_none() && !right.resizing(&mut rig), "its neighbour waits for the window {way}, closed");
            rig.up(&screen, Some(0));
        }
    });
}

/// `mouse` presses its left button at `from` with Alt held and drags a
/// little: the window there moves.
fn moved_by(rig: &mut Rig, mouse: &Dev, from: (f64, f64)) {
    input(rig, Input::Key { key: ALT, pressed: true });
    to(rig, from.0, from.1);
    click_with(rig, mouse, BTN_LEFT, true);
    to(rig, from.0 + 40.0, from.1 + 20.0);
    input(rig, Input::Key { key: ALT, pressed: false });
}

#[test]
fn a_window_confining_the_pointer_keeps_the_drag_buttons() {
    isolated("input_handler::press_drag_tests::a_window_confining_the_pointer_keeps_the_drag_buttons", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let from = middle(&rig, &window);
        to(&mut rig, from.0, from.1);
        let fence = app.confine(&mut rig);
        assert!(rig.state.pointer_held_and_over_fullscreen().0);
        let before = frame(&rig, &window);
        let device = mouse(21, "mouse");
        input(&mut rig, Input::Key { key: ALT, pressed: true });
        for button in [BTN_LEFT, BTN_RIGHT] {
            click_with(&mut rig, &device, button, true);
            assert!(rig.state.pointer_held_and_over_fullscreen().0, "the press freed the pointer");
            to(&mut rig, from.0 + 10.0, from.1 + 10.0);
            click_with(&mut rig, &device, button, false);
            assert_eq!(app.take_buttons(&mut rig).len(), 2, "the press and release belong to the app");
            assert_eq!(frame(&rig, &window), before);
        }
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        fence.destroy();
        app.sync(&mut rig);
        moved_by(&mut rig, &device, from);
        click_with(&mut rig, &device, BTN_LEFT, false);
        assert_ne!(frame(&rig, &window).loc, before.loc);
    });
}

#[test]
fn two_mice_on_one_button_let_go_together() {
    isolated("input_handler::press_drag_tests::two_mice_on_one_button_let_go_together", || {
        let mut rig = Rig::start();
        let other = Window::framed(&mut rig, 1);
        let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
        let there = middle(&rig, &b);

        // The first mouse holds the button down on a window, and the second
        // clicks the same button: the window hears one press and one
        // release, and the click lasts till the first mouse lets go, even
        // off the window.
        let (first, second) = (mouse(21, "first"), mouse(22, "second"));
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        to(&mut rig, there.0, there.1);
        other.take_buttons(&mut rig);
        click_with(&mut rig, &first, BTN_LEFT, true);
        click_with(&mut rig, &second, BTN_LEFT, true);
        click_with(&mut rig, &second, BTN_LEFT, false);
        assert!(rig.state.pointer.is_grabbed(), "another mouse's click let go of the click held");
        assert_eq!(other.take_buttons(&mut rig).len(), 1, "another mouse's click reached the window holding the click");
        let off = middle(&rig, &window);
        to(&mut rig, off.0, off.1);
        app.take_buttons(&mut rig);
        click_with(&mut rig, &first, BTN_LEFT, false);
        assert_eq!(other.take_buttons(&mut rig).len(), 1, "the click's release didn't reach its window");
        assert!(app.take_buttons(&mut rig).is_empty(), "the click's release reached the window under the pointer");
        assert!(!rig.state.pointer.is_grabbed(), "the click is held after its release");
        drop(app);

        // A move or resize by the first mouse, whose window's app quits: the
        // second mouse's click of the same button lets go of nothing, and
        // the first's release, or its mouse going, reaches no window.
        for (n, (resize, unplugged)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
            let what = format!("{} {}", if resize { "resize" } else { "move" }, if unplugged { "whose mouse went" } else { "let go" });
            let n = 3 + n as i32;
            let first = mouse(30 + 2 * n as u64, "first");
            let second = mouse(31 + 2 * n as u64, "second");
            let app = Window::framed(&mut rig, n);
            let (app, window) = placed(&mut rig, app, n, Frame { x: 100, y: 60, width: 300, height: 200 });
            if resize {
                let at = frame(&rig, &window);
                let edge = (f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
                to(&mut rig, edge.0, edge.1);
                click_with(&mut rig, &first, BTN_LEFT, true);
                rig.step();
                assert!(resizing_by_pointer(&rig), "the edge doesn't resize");
                to(&mut rig, edge.0 - 30.0, edge.1);
            } else {
                let from = middle(&rig, &window);
                moved_by(&mut rig, &first, from);
            }
            drop(app);
            rig.step();
            rig.step();
            to(&mut rig, there.0, there.1);
            other.take_buttons(&mut rig);
            click_with(&mut rig, &second, BTN_LEFT, true);
            click_with(&mut rig, &second, BTN_LEFT, false);
            assert!(rig.state.pointer.is_grabbed() && rig.state.pointer.current_focus().is_none(), "another mouse's click let go of the {what}");
            to(&mut rig, there.0 + 10.0, there.1);
            if unplugged {
                rig.state.on_device_removed::<Threaded>(first);
            } else {
                click_with(&mut rig, &first, BTN_LEFT, false);
            }
            assert!(other.take_buttons(&mut rig).is_empty(), "a button of the {what} reached the window under the pointer");
            assert!(!rig.state.pointer.is_grabbed(), "the {what} is still held");
        }
    });
}

#[test]
fn a_release_comes_once_after_input_is_lost() {
    isolated("input_handler::press_drag_tests::a_release_comes_once_after_input_is_lost", || {
        // A finger drags in a window that doesn't take touch (the pointer's
        // press, for it), and the session loses its input: the window
        // hears the release then, and not again as the finger lifts, is
        // called off, or goes with its screen.
        for end in ["lifts", "is called off", "goes with its screen"] {
            let mut rig = Rig::start();
            let screen = test_touch_device(1, "left", "DSI-1");
            rig.add(&screen);
            let app = Window::framed(&mut rig, 1);
            let (mut app, window) = placed(&mut rig, app, 1, Frame { x: 100, y: 60, width: 300, height: 200 });
            let from = middle(&rig, &window);
            finger_down(&mut rig, &screen, from);
            finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 + 20.0));
            rig.state.buttons_gone(None);
            match end {
                "lifts" => rig.up(&screen, Some(0)),
                "is called off" => {
                    let event = Ev { device: screen.clone(), time: 2000, data: crate::input_thread::TouchOf { slot: smithay::backend::input::TouchSlot::from(Some(0)) } };
                    rig.state.on_touch_cancel::<Threaded>(screen.touch_id(), event);
                }
                _ => rig.state.touch_screen_removed(screen.touch_id()),
            }
            assert_eq!(app.take_buttons(&mut rig).len(), 2, "the finger's press wasn't let go of once when it {end}");
        }

        // A mouse's press, the session's input lost, then the mouse's own
        // release: the window hears one release.
        let mut rig = Rig::start();
        let app = Window::framed(&mut rig, 1);
        let (mut app, window) = placed(&mut rig, app, 1, Frame { x: 100, y: 60, width: 300, height: 200 });
        let at = middle(&rig, &window);
        to(&mut rig, at.0, at.1);
        let first = mouse(21, "first");
        click_with(&mut rig, &first, BTN_LEFT, true);
        rig.state.buttons_gone(None);
        click_with(&mut rig, &first, BTN_LEFT, false);
        assert_eq!(app.take_buttons(&mut rig).len(), 2, "the mouse's press wasn't let go of once");
        assert!(!rig.state.pointer.is_grabbed(), "the press is still held");
    });
}

/// Open Twitcher with ⌘-Tab and move to its first cell on the first display.
fn twitcher_with_the_pointer_on_a_cell(rig: &mut Rig) {
    input(rig, Input::Key { key: COMMAND, pressed: true });
    input(rig, Input::Key { key: TAB, pressed: true });
    input(rig, Input::Key { key: TAB, pressed: false });
    let shown = rig.state.twitcher_entries().expect("Twitcher didn't show");
    let geo = rig.state.space.output_geometry(&rig.panels[0]).unwrap();
    let (cell, (x, y)) = crate::twitcher::cell_centres(&shown, (geo.size.w, geo.size.h)).next().expect("no Twitcher cell shown");
    to(rig, f64::from(geo.loc.x) + x, f64::from(geo.loc.y) + y);
    assert_eq!(rig.state.twitch_cell_at(rig.state.pointer.current_location()), Some(cell), "the pointer missed the first Twitcher cell");
}

#[test]
fn an_overlays_press_is_let_go_of_by_its_own_mouse() {
    isolated("input_handler::press_drag_tests::an_overlays_press_is_let_go_of_by_its_own_mouse", || {
        let mut rig = Rig::start();
        let (_app, _window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
        let (first, second) = (mouse(21, "first"), mouse(22, "second"));

        // The first mouse picks a window in Twitcher and holds its button
        // down; the second then clicks a window with the same button: the
        // window hears the whole click, and Twitcher takes only the first
        // mouse's release.
        twitcher_with_the_pointer_on_a_cell(&mut rig);
        click_with(&mut rig, &first, BTN_LEFT, true);
        input(&mut rig, Input::Key { key: COMMAND, pressed: false });
        assert!(rig.state.twitch.is_none(), "Twitcher is still up");
        let there = middle(&rig, &b);
        to(&mut rig, there.0, there.1);
        other.take_buttons(&mut rig);
        click_with(&mut rig, &second, BTN_LEFT, true);
        click_with(&mut rig, &second, BTN_LEFT, false);
        assert_eq!(other.take_buttons(&mut rig).len(), 2, "the second mouse's click didn't reach the window whole");
        assert!(!rig.state.pointer.is_grabbed(), "the second mouse's click kept the pointer");
        click_with(&mut rig, &first, BTN_LEFT, false);
        assert!(other.take_buttons(&mut rig).is_empty(), "the release of Twitcher's press reached the window");

        // The first mouse's next click is the window's, whole.
        click_with(&mut rig, &first, BTN_LEFT, true);
        click_with(&mut rig, &first, BTN_LEFT, false);
        assert_eq!(other.take_buttons(&mut rig).len(), 2, "the first mouse's next click didn't reach the window whole");
        assert!(!rig.state.pointer.is_grabbed(), "the first mouse's next click kept the pointer");

        // In the Overview, a window held down on is the mouse's that
        // pressed it. The other mouse's press over another window, and its
        // release or going, leave it held, and letting go of it there puts
        // it back, picking nothing. Its own mouse's going lets it go.
        let shown = |rig: &Rig| rig.state.overview.as_ref().is_some_and(|o| !o.leaving());
        for way in ["lets go", "goes", "its own goes"] {
            let mut rig = Rig::start();
            let _x = Window::framed(&mut rig, 0);
            let _y = Window::framed(&mut rig, 2);
            rig.state.open_overview();
            let middles: Vec<(f64, f64)> = rig.state.overview.as_ref().unwrap().cells.iter().map(|c| (c.to.loc.x + c.to.size.w / 2.0, c.to.loc.y + c.to.size.h / 2.0)).collect();
            let &[x, y] = &middles[..] else { panic!("not two windows in the Overview: {middles:?}") };
            let (first, second) = (mouse(21, "first"), mouse(22, "second"));
            to(&mut rig, x.0, x.1);
            click_with(&mut rig, &first, BTN_LEFT, true);
            to(&mut rig, y.0, y.1);
            click_with(&mut rig, &second, BTN_LEFT, true);
            match way {
                "lets go" => click_with(&mut rig, &second, BTN_LEFT, false),
                "goes" => rig.state.on_device_removed::<Threaded>(second),
                _ => {
                    rig.state.on_device_removed::<Threaded>(first);
                    assert!(!rig.state.overview_held(), "the window held down on stayed held when its mouse went");
                    click_with(&mut rig, &second, BTN_LEFT, false);
                    assert!(shown(&rig), "the other mouse's release picked a window");
                    continue;
                }
            }
            assert!(rig.state.overview_held() && shown(&rig), "the window held down on went when the other mouse {way}");
            click_with(&mut rig, &first, BTN_LEFT, false);
            assert!(shown(&rig) && !rig.state.overview_held(), "letting go of the window over another picked one");
        }
    });
}

#[test]
fn an_overlays_press_goes_with_lost_input() {
    isolated("input_handler::press_drag_tests::an_overlays_press_goes_with_lost_input", || {
        for way in ["the session lost its input", "its release came late", "its mouse went", "a held press took its release"] {
            let mut rig = Rig::start();
            let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
            let other = Window::framed(&mut rig, 1);
            let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
            let (first, second) = (mouse(21, "first"), mouse(22, "second"));

            // The first mouse picks a window in Twitcher, its button still
            // down, and then the press goes another way.
            twitcher_with_the_pointer_on_a_cell(&mut rig);
            click_with(&mut rig, &first, BTN_LEFT, true);
            input(&mut rig, Input::Key { key: COMMAND, pressed: false });
            let clicks = match way {
                "the session lost its input" => {
                    rig.state.buttons_gone(None);
                    first
                }
                "its release came late" => {
                    rig.state.buttons_gone(None);
                    click_with(&mut rig, &first, BTN_LEFT, false);
                    first
                }
                "its mouse went" => {
                    rig.state.on_device_removed::<Threaded>(first);
                    second
                }
                _ => {
                    // The second mouse moves a window and Escape ends the
                    // move: the hold takes the first mouse's release too.
                    let from = middle(&rig, &window);
                    moved_by(&mut rig, &second, from);
                    input(&mut rig, Input::Key { key: ESC, pressed: true });
                    input(&mut rig, Input::Key { key: ESC, pressed: false });
                    assert!(rig.state.pointer.is_grabbed(), "the press isn't held");
                    click_with(&mut rig, &first, BTN_LEFT, false);
                    click_with(&mut rig, &second, BTN_LEFT, false);
                    assert!(!rig.state.pointer.is_grabbed(), "the press is still held");
                    first
                }
            };

            // A click on a window then is the window's, whole.
            let there = middle(&rig, &b);
            to(&mut rig, there.0, there.1);
            other.take_buttons(&mut rig);
            click_with(&mut rig, &clicks, BTN_LEFT, true);
            click_with(&mut rig, &clicks, BTN_LEFT, false);
            assert_eq!(other.take_buttons(&mut rig).len(), 2, "a click after Twitcher's press, when {way}, didn't reach the window whole");
            assert!(!rig.state.pointer.is_grabbed(), "a click after Twitcher's press, when {way}, kept the pointer");
        }

        // A window held down on in the Overview, and the session loses its
        // input: the Overview holds it no more, and a click on a window
        // there picks it.
        let mut rig = Rig::start();
        let _app = Window::framed(&mut rig, 0);
        let _other = Window::framed(&mut rig, 1);
        rig.state.open_overview();
        let cell = |rig: &Rig, n: usize| {
            let to = rig.state.overview.as_ref().unwrap().cells[n].to;
            (to.loc.x + to.size.w / 2.0, to.loc.y + to.size.h / 2.0)
        };
        let first = mouse(21, "first");
        let at = cell(&rig, 0);
        to(&mut rig, at.0, at.1);
        click_with(&mut rig, &first, BTN_LEFT, true);
        assert!(rig.state.overview_held(), "the Overview doesn't hold the window pressed");
        to(&mut rig, at.0 + 40.0, at.1 + 30.0);
        rig.state.buttons_gone(None);
        assert!(!rig.state.overview_held(), "the Overview still holds a window with the input lost");
        let at = cell(&rig, 1);
        to(&mut rig, at.0, at.1);
        click_with(&mut rig, &first, BTN_LEFT, true);
        click_with(&mut rig, &first, BTN_LEFT, false);
        assert!(rig.state.overview.as_ref().is_none_or(|o| o.leaving()), "a click on a window in the Overview didn't pick it");
    });
}

#[test]
fn the_touch_pointer_goes_with_lost_input() {
    isolated("input_handler::press_drag_tests::the_touch_pointer_goes_with_lost_input", || {
        use wayland_client::protocol::wl_pointer::ButtonState::{Pressed, Released};
        let cancel = |rig: &mut Rig, screen: &Dev| {
            let event = Ev { device: screen.clone(), time: 2000, data: crate::input_thread::TouchOf { slot: smithay::backend::input::TouchSlot::from(Some(0)) } };
            rig.state.on_touch_cancel::<Threaded>(screen.touch_id(), event);
        };
        for late in ["is called off", "goes with its screen"] {
            // A finger drags as the pointer on one panel, and the session
            // loses its input; a finger then drags on the other panel, and
            // the first one's end comes late: the second drag goes on, and
            // its window hears one press and one release.
            let mut rig = Rig::start();
            let (a, b) = (test_touch_device(1, "left", "DSI-1"), test_touch_device(2, "right", "DSI-2"));
            rig.add(&a);
            rig.add(&b);
            let mut first = Window::on_panel(&mut rig, 0, false);
            let mut second = Window::on_panel(&mut rig, 1, false);
            rig.down(&a, Some(0), 0.25, 0.25);
            rig.motion(&a, Some(0), 0.50, 0.25);
            rig.state.buttons_gone(None);
            assert_eq!(first.take_buttons(&mut rig), [Pressed, Released], "the first drag wasn't let go of once");
            rig.down(&b, Some(0), 0.25, 0.25);
            rig.motion(&b, Some(0), 0.50, 0.25);
            assert_eq!(second.take_buttons(&mut rig), [Pressed], "the second drag didn't press");
            if late == "is called off" {
                cancel(&mut rig, &a);
            } else {
                rig.state.touch_screen_removed(a.touch_id());
            }
            assert!(rig.state.pointer.is_grabbed() && second.take_buttons(&mut rig).is_empty(), "the second drag was let go of when the first finger {late}");
            rig.up(&b, Some(0));
            assert_eq!(second.take_buttons(&mut rig), [Released], "the second drag wasn't let go of once");
            assert!(first.take_buttons(&mut rig).is_empty(), "the first finger's late end reached its window");
        }

        // A finger drags, the session loses its input, and the panel's
        // next finger comes on the same slot (its lift never came): it taps
        // as any finger does.
        let mut rig = Rig::start();
        let a = test_touch_device(1, "left", "DSI-1");
        rig.add(&a);
        let mut first = Window::on_panel(&mut rig, 0, false);
        rig.down(&a, Some(0), 0.25, 0.25);
        rig.motion(&a, Some(0), 0.50, 0.25);
        rig.state.buttons_gone(None);
        first.take_buttons(&mut rig);
        rig.down(&a, Some(0), 0.25, 0.25);
        rig.up(&a, Some(0));
        assert_eq!(first.take_buttons(&mut rig), [Pressed, Released], "the next finger on the slot didn't tap");

        // A finger down, not yet a drag, and the session loses its input:
        // its late lift is no tap.
        let mut rig = Rig::start();
        let a = test_touch_device(1, "left", "DSI-1");
        rig.add(&a);
        let mut first = Window::on_panel(&mut rig, 0, false);
        rig.down(&a, Some(0), 0.25, 0.25);
        rig.state.buttons_gone(None);
        rig.up(&a, Some(0));
        assert!(first.take_buttons(&mut rig).is_empty(), "a finger's late lift tapped");

        // A finger drags a window in the Overview onto a new workspace, and
        // its touch is called off, or its panel goes: the window goes back
        // to its place, on its own workspace.
        for late in ["is called off", "goes with its screen"] {
            let mut rig = Rig::start();
            let a = test_touch_device(1, "left", "DSI-1");
            rig.add(&a);
            let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
            rig.state.open_overview();
            let from = rig.state.overview.as_ref().unwrap().cells.iter().find(|c| c.window == window).unwrap().to;
            let info = rig.state.overview_info();
            let new = info.panes.iter().find(|p| p.new && p.output == rig.panels[0].name()).expect("no New Workspace pane").frame;
            let on_panel = |x: f64, y: f64| (x / f64::from(WIDTH), y / f64::from(HEIGHT));
            let (x, y) = on_panel(from.loc.x + from.size.w / 2.0, from.loc.y + from.size.h / 2.0);
            rig.down(&a, Some(0), x, y);
            let (x, y) = on_panel(f64::from(new.x + new.width / 2), f64::from(new.y + new.height / 2));
            rig.motion(&a, Some(0), x, y);
            assert!(rig.state.overview_held(), "the finger isn't dragging the window");
            if late == "is called off" {
                cancel(&mut rig, &a);
            } else {
                rig.state.touch_screen_removed(a.touch_id());
            }
            assert!(!rig.state.overview_held(), "the Overview still holds the window when the finger {late}");
            assert_eq!(rig.state.workspace_of(&window), 0, "the window moved when the finger dragging it {late}");
        }
    });
}

#[test]
fn a_refused_resize_leaves_a_glide_alone() {
    isolated("input_handler::press_drag_tests::a_refused_resize_leaves_a_glide_alone", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });

        // Escape ends a finger's move and holds the finger. Placed
        // elsewhere, the window glides there, and its app asking to resize
        // it with that finger leaves the glide as it is.
        let from = middle(&rig, &window);
        finger_down(&mut rig, &screen, from);
        app.ask_move(&mut rig);
        finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 + 30.0));
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 300, y: 240, width: 300, height: 200 } });
        let at = top(&rig, &window);
        assert!(rig.state.gliding(&window), "the window doesn't glide to its place");
        app.ask_resize(&mut rig, ResizeEdge::Right);
        assert!(rig.state.gliding(&window) && top(&rig, &window) == at, "a refused resize finished the window's glide");
        rig.up(&screen, Some(0));
    });
}

/// Full screen asked partway through a glide ends the glide. The
/// display's size is the last its app is asked, and out of full screen
/// the window is where the glide was going, not partway there. Out of a
/// zoom it glided into that way, it has its own frame again. A zoom
/// whose room changed on the way is zoomed in the room it has now.
#[test]
fn full_screen_partway_through_a_glide_goes_back_where_the_glide_went() {
    isolated("input_handler::press_drag_tests::full_screen_partway_through_a_glide_goes_back_where_the_glide_went", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = frame(&rig, &window);

        // Into a zoom.
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        let (zoom, _) = rig.state.glide_goal(&window).expect("on its way into the zoom");
        app.go_fullscreen(&mut rig);
        for _ in 0..8 {
            glide_step(&mut rig, &mut app);
        }
        assert_eq!(app.told(&mut rig), (Some((WIDTH, HEIGHT)), true), "in full screen, its app was asked another size");
        app.leave_fullscreen(&mut rig);
        app.sync(&mut rig);
        assert!(rig.state.is_zoomed(&window), "out of full screen, it isn't zoomed");
        assert_eq!(frame(&rig, &window), zoom, "out of full screen, it isn't in the zoom's frame");
        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), own, "out of the zoom, it isn't in its own frame");

        // Into a zoom whose room changes on the way (a wider margin).
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        let (before, _) = rig.state.glide_goal(&window).expect("on its way into the zoom");
        rig.state.settings.tiling.margin += 40;
        rig.state.tiling_space_changed();
        app.go_fullscreen(&mut rig);
        app.leave_fullscreen(&mut rig);
        app.sync(&mut rig);
        assert!(rig.state.is_zoomed(&window), "out of full screen, it isn't zoomed");
        let zoomed = frame(&rig, &window);
        assert_ne!(zoomed, before, "out of full screen, it's zoomed in the room it had before");
        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), own, "out of the zoom, it isn't in its own frame");
        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), zoomed, "out of full screen, it wasn't zoomed in the room it has now");
        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);

        // To a frame.
        let to = Rectangle::new((200, 150).into(), (360, 260).into());
        rig.state.glided(|s| s.set_frame(&window, to, false));
        glide_step(&mut rig, &mut app);
        assert_ne!(frame(&rig, &window), to, "there at its first step");
        app.go_fullscreen(&mut rig);
        for _ in 0..8 {
            glide_step(&mut rig, &mut app);
        }
        assert_eq!(app.told(&mut rig), (Some((WIDTH, HEIGHT)), true), "in full screen, its app was asked another size");
        app.leave_fullscreen(&mut rig);
        app.sync(&mut rig);
        assert_eq!(frame(&rig, &window), to, "out of full screen, it isn't where its glide went");
    });
}

/// A window whose glide ends while the pointer resizes another window
/// is told it's resized no longer, during that resize and after it.
#[test]
fn a_glide_that_ends_during_another_windows_resize_ends_resized_no_longer() {
    isolated("input_handler::press_drag_tests::a_glide_that_ends_during_another_windows_resize_ends_resized_no_longer", || {
        let mut rig = Rig::start();
        let (_held, a) = framed_at(&mut rig, Frame { x: 20, y: 40, width: 260, height: 180 });
        let other = Window::framed(&mut rig, 2);
        let (mut other, b) = placed(&mut rig, other, 2, Frame { x: 340, y: 240, width: 260, height: 180 });

        // The pointer resizes the first window by its right edge.
        let at = frame(&rig, &a);
        let edge = (f64::from(at.loc.x + at.size.w - 2), f64::from(at.loc.y + at.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        assert!(resizing_by_pointer(&rig), "the pointer doesn't resize the first window");
        to(&mut rig, edge.0 + 20.0, edge.1);

        // Meanwhile the other glides to another frame, and gets there.
        rig.state.glided(|s| s.set_frame(&b, Rectangle::new((300, 200).into(), (300, 220).into()), false));
        glide_step(&mut rig, &mut other);
        assert!(other.resizing(&mut rig), "on its way, it isn't told it's being resized");
        glide_to_end(&mut rig, &mut other, &b);
        assert!(!other.resizing(&mut rig), "there, it's still told it's being resized");
        button(&mut rig, BTN_LEFT, false);
        assert!(!other.resizing(&mut rig), "the first window's resize over, it's told it's being resized");
    });
}

/// A window moved clear of Deskbar as Deskbar shows, partway through
/// its glide, glides no more, and its app is told it's resized no
/// longer.
#[test]
fn a_window_moved_clear_of_deskbar_partway_through_a_glide_ends_resized_no_longer() {
    isolated("input_handler::press_drag_tests::a_window_moved_clear_of_deskbar_partway_through_a_glide_ends_resized_no_longer", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 300, y: 20, width: 260, height: 180 });

        // On its way to a frame under the top right, where Deskbar shows.
        rig.state.glided(|s| s.set_frame(&window, Rectangle::new((340, 10).into(), (280, 200).into()), false));
        glide_step(&mut rig, &mut app);
        assert!(app.resizing(&mut rig), "on its way, it isn't told it's being resized");
        let size = frame(&rig, &window).size;
        let _deskbar = app.open_deskbar(&mut rig, "DSI-1");
        assert!(!rig.state.gliding(&window), "moved clear of Deskbar, it's still gliding");
        assert_eq!(frame(&rig, &window).size, size, "moved clear of Deskbar, it was resized");
        assert!(!app.resizing(&mut rig), "moved clear of Deskbar, it's still told it's being resized");
    });
}

/// The same before its app has drawn the glide's first step. The size
/// its app is last asked is the one it is drawn at where Deskbar moved
/// it, not a larger one from the glide.
#[test]
fn a_window_moved_clear_of_deskbar_before_its_app_draws_keeps_its_size() {
    isolated("input_handler::press_drag_tests::a_window_moved_clear_of_deskbar_before_its_app_draws_keeps_its_size", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 300, y: 20, width: 260, height: 180 });
        let other = Window::framed(&mut rig, 2);
        let (mut other, _) = placed(&mut rig, other, 2, Frame { x: 20, y: 260, width: 200, height: 150 });
        let drawn = window.content_size();
        let size = frame(&rig, &window).size;

        // Growing toward the top right, two steps on, its app drawing
        // neither.
        rig.state.glided(|s| s.set_frame(&window, Rectangle::new((340, 10).into(), (290, 220).into()), false));
        for _ in 0..2 {
            rig.state.glides_later();
            rig.state.glide_tick();
        }
        assert!(rig.state.gliding(&window), "there in two steps");

        // Another app's Deskbar shows.
        let _deskbar = other.open_deskbar(&mut rig, "DSI-1");
        assert!(!rig.state.gliding(&window), "moved clear of Deskbar, it's still gliding");
        let moved = frame(&rig, &window);
        assert_eq!(moved.size, size, "moved clear of Deskbar, it was resized");
        app.sync(&mut rig);
        app.sync(&mut rig);
        assert_eq!(app.told(&mut rig).0, Some((drawn.w, drawn.h)), "its app was last asked a size from the glide");
        assert!(!app.resizing(&mut rig), "moved clear of Deskbar, it's still told it's being resized");
        assert_eq!(app.own_size(&mut rig), Some((drawn.w, drawn.h)), "its app keeps a size from the glide as its own");
        assert_eq!(frame(&rig, &window), moved, "it drew itself out of where Deskbar moved it");
    });
}

/// A floating window that reaches the end of its glide during a drag
/// of the edge two tiles share, its app slow to draw, is sent its last
/// size when its app catches up, not held for the tiles' rounds.
#[test]
fn a_glide_that_ends_during_a_tiles_drag_is_sent_its_last_size() {
    isolated("input_handler::press_drag_tests::a_glide_that_ends_during_a_tiles_drag_is_sent_its_last_size", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        rounds_wait(&mut rig);
        let ((mut left, a), (mut right, _)) = tiled_pair(&mut rig);
        let third = Window::framed(&mut rig, 1);
        let (mut third, c) = placed(&mut rig, third, 1, Frame { x: 700, y: 60, width: 300, height: 200 });

        // A finger drags the edge the tiles share, the right one following.
        // (The third's app answers the configure that told it it's no
        // longer active, which comes after the first round trip.)
        finger_resizes_left_tile(&mut rig, &screen, &mut left, &a, &mut right);
        third.sync(&mut rig);
        third.sync(&mut rig);

        // The third glides to a larger frame, its app drawing none of the
        // way but the first step, and draws that once the glide is over,
        // the drag still going.
        let to = Rectangle::new((700, 60).into(), (360, 260).into());
        rig.state.glided(|s| s.set_frame(&c, to, false));
        for _ in 0..40 {
            if !rig.state.gliding(&c) {
                break;
            }
            rig.state.glides_later();
            rig.state.glide_tick();
        }
        assert!(!rig.state.gliding(&c), "still gliding after 40 of its longest steps");
        third.sync(&mut rig);
        third.sync(&mut rig);
        assert!(rig.state.drag_in_rounds(), "the tiles' drag is over");
        rig.up(&screen, Some(0));
        left.sync(&mut rig);
        right.sync(&mut rig);
        assert!(!third.resizing(&mut rig), "the drag over, the third is still told it's being resized");
        assert_eq!(frame(&rig, &c), to, "the third isn't at the size its glide went to");
    });
}

/// Escape during a finger's drag-and-drop ends the drag with nothing
/// dropped (its source is told it was cancelled), and the edge of
/// another window that the pointer holds meanwhile stays held.
#[test]
fn escape_ends_a_fingers_drag_and_drop_and_leaves_the_pointer_be() {
    isolated("input_handler::press_drag_tests::escape_ends_a_fingers_drag_and_drop_and_leaves_the_pointer_be", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 20, y: 60, width: 260, height: 180 });
        let other = Window::framed(&mut rig, 2);
        let (_other, b) = placed(&mut rig, other, 2, Frame { x: 340, y: 60, width: 260, height: 180 });

        // The pointer resizes the other window by its right edge.
        let theirs = frame(&rig, &b);
        let edge = (f64::from(theirs.loc.x + theirs.size.w - 2), f64::from(theirs.loc.y + theirs.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        assert!(resizing_by_pointer(&rig), "the pointer doesn't resize the other window");

        // A finger drags from the first window, and Escape is pressed.
        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        app.begin_touch_drag(&mut rig);
        assert!(rig.state.dragging, "the finger's drag-and-drop didn't begin");
        finger_to(&mut rig, &screen, (from.0 + 20.0, from.1));
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert_eq!(app.drag_ends(&mut rig), (1, 0), "Escape didn't cancel the finger's drag-and-drop");
        assert!(!rig.state.dragging, "the drag-and-drop outlived Escape");
        assert!(resizing_by_pointer(&rig), "Escape ended the pointer's resize");

        // The finger lifts, and nothing more is dropped or cancelled.
        rig.up(&screen, Some(0));
        assert_eq!(app.drag_ends(&mut rig), (1, 0), "the finger's lift ended the drag-and-drop again");
        button(&mut rig, BTN_LEFT, false);
    });
}

/// A tile let go of partway through its glide back, its size there
/// already, is only moved into its tile, and its app is told it's
/// resized no longer.
#[test]
fn a_tile_let_go_of_partway_through_a_glide_ends_resized_no_longer() {
    isolated("input_handler::press_drag_tests::a_tile_let_go_of_partway_through_a_glide_ends_resized_no_longer", || {
        let mut rig = Rig::start();
        let (mut app, a) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 260, height: 180 });
        let other = Window::framed(&mut rig, 2);
        let (mut other, _) = placed(&mut rig, other, 2, Frame { x: 340, y: 40, width: 260, height: 180 });
        let output = rig.state.space.outputs().next().unwrap().name();
        rig.ask(&Request::SetWindowingMode { mode: WindowingMode::AutoTiling, workspace: None, output: Some(output) });
        for _ in 0..2 {
            app.sync(&mut rig);
            other.sync(&mut rig);
        }
        let tile = frame(&rig, &a);
        assert!(rig.state.auto_tiled(&a), "it isn't a tile");

        // Away from its tile and a little smaller, it glides back. Its
        // size gets there before its place, and its app is told it's
        // being resized at that size.
        rig.state.set_frame(&a, Rectangle::new((tile.loc.x + 300, tile.loc.y).into(), (tile.size.w - 4, tile.size.h - 4).into()), false);
        app.sync(&mut rig);
        app.sync(&mut rig);
        rig.state.glided(|s| s.set_frame(&a, tile, false));
        for _ in 0..3 {
            glide_step(&mut rig, &mut app);
        }
        assert!(rig.state.gliding(&a) && frame(&rig, &a).size == tile.size, "its size isn't there before its place");
        assert!(app.resizing(&mut rig), "on its way, it isn't told it's being resized");

        // The pointer takes it by its left side and lets it go over its
        // own tile.
        let at = frame(&rig, &a);
        let from = (f64::from(at.loc.x + 12), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, from);
        to(&mut rig, from.0 - 40.0, from.1 + 20.0);
        let_go(&mut rig);
        app.sync(&mut rig);
        assert!(!rig.state.gliding(&a), "let go of, it's still gliding");
        assert_eq!(frame(&rig, &a), tile, "let go of, it isn't in its tile");
        assert!(!app.resizing(&mut rig), "let go of, back in its tile, it's still told it's being resized");
    });
}

/// Escape puts the Overview away while a window in it is held down on
/// and dragged over another display's New Workspace. Let go of as the
/// Overview fades, the window stays on its own workspace and display.
#[test]
fn escape_in_the_overview_leaves_a_dragged_window_where_it_was() {
    isolated("input_handler::press_drag_tests::escape_in_the_overview_leaves_a_dragged_window_where_it_was", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        rig.state.open_overview();
        let info = rig.state.overview_info();
        let from = info.windows.iter().find(|w| w.id == window.id()).expect("the window isn't in the Overview").frame;
        let new = info.panes.iter().find(|p| p.new && p.output == rig.panels[1].name()).expect("no New Workspace pane").frame;
        to(&mut rig, f64::from(from.x + from.width / 2), f64::from(from.y + from.height / 2));
        button(&mut rig, BTN_LEFT, true);
        to(&mut rig, f64::from(new.x + new.width / 2), f64::from(new.y + new.height / 2));
        assert!(rig.state.overview_held(), "the window isn't held down on");
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert!(rig.state.overview.as_ref().is_some_and(|o| o.leaving()), "the Overview isn't fading away");
        button(&mut rig, BTN_LEFT, false);
        assert_eq!(rig.state.workspace_of(&window), 0, "let go of after Escape, the window went to another workspace");
        assert_eq!(rig.state.display_of(&window).as_ref(), Some(&rig.panels[0]), "let go of after Escape, the window went to another display");
    });
}

/// A finger working the pointer holds a window down in the Overview, or
/// moves one by its tab. A second finger, down and up, does nothing, and
/// the first goes on and lets go of it where it lifts. On an app's
/// content (choosing text, say), a second finger still makes the two a
/// scroll, and the first finger's press is let go.
#[test]
fn a_second_finger_leaves_what_the_first_holds() {
    isolated("input_handler::press_drag_tests::a_second_finger_leaves_what_the_first_holds", || {
        use wayland_client::protocol::wl_pointer::ButtonState::{Pressed, Released};
        let mid = |f: Frame| (f64::from(f.x + f.width / 2), f64::from(f.y + f.height / 2));
        let mut wrong = Vec::new();

        // In the Overview, onto this display's New Workspace.
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        rig.state.open_overview();
        let info = rig.state.overview_info();
        let from = mid(info.windows.iter().find(|w| w.id == window.id()).expect("the window isn't in the Overview").frame);
        let new = info.panes.iter().find(|p| p.new && p.output == rig.panels[0].name()).expect("no New Workspace pane").clone();
        finger_down(&mut rig, &screen, from);
        finger_to(&mut rig, &screen, (from.0 + 20.0, from.1));
        assert!(rig.state.overview_held(), "the finger isn't holding the window");
        tap_second(&mut rig, &screen, (from.0 - 60.0, from.1 + 40.0));
        if !rig.state.overview_held() {
            wrong.push("a second finger let go of the window held in the Overview".to_owned());
        }
        finger_to(&mut rig, &screen, mid(new.frame));
        rig.up(&screen, Some(0));
        if rig.state.workspace_of(&window) != new.workspace {
            wrong.push(format!("lifted over New Workspace {}, the window is on workspace {}", new.workspace, rig.state.workspace_of(&window)));
        }

        // A window moved by its tab, the second finger tapping before the
        // move has begun (it begins at the step after its press) and once
        // it has.
        for early in [true, false] {
            let when = if early { "before its move began" } else { "once its move began" };
            let mut rig = Rig::start();
            let screen = test_touch_device(1, "left", "DSI-1");
            rig.add(&screen);
            let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
            let at = frame(&rig, &window);
            let tab = window.decoration().tab_layout(&window.window_label(), window.content_size());
            let on_tab = (f64::from(at.loc.x + tab.x + tab.width / 2), f64::from(at.loc.y + 8));
            let tap = (on_tab.0 + 200.0, on_tab.1 + 150.0);
            finger_down(&mut rig, &screen, on_tab);
            finger_to(&mut rig, &screen, (on_tab.0 + 10.0, on_tab.1 + 5.0));
            if early {
                tap_second(&mut rig, &screen, tap);
            }
            rig.step();
            finger_to(&mut rig, &screen, (on_tab.0 + 30.0, on_tab.1 + 20.0));
            if rig.state.moving_in_hand().as_ref() != Some(&window) {
                wrong.push(format!("a second finger tapped {when}, and the first isn't moving the window by its tab"));
                rig.up(&screen, Some(0));
                continue;
            }
            if !early {
                tap_second(&mut rig, &screen, tap);
            }
            finger_to(&mut rig, &screen, (on_tab.0 + 60.0, on_tab.1 + 40.0));
            rig.up(&screen, Some(0));
            settle(&mut rig, &mut app, &window);
            let went = top(&rig, &window) - at.loc;
            if went != (60, 40).into() {
                wrong.push(format!("a second finger tapped {when}, and moved by its tab, the window went {went:?} with the finger's (60, 40)"));
            }
        }

        // On the app's content, the two make a scroll and the press is
        // let go.
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        app.take_buttons(&mut rig);
        let from = middle(&rig, &window);
        finger_down(&mut rig, &screen, from);
        finger_to(&mut rig, &screen, (from.0 + 30.0, from.1));
        let (fx, fy) = on_screen(from.0, from.1 + 40.0);
        rig.down(&screen, Some(1), fx, fy);
        let heard = app.take_buttons(&mut rig);
        if heard != [Pressed, Released] {
            wrong.push(format!("a second finger on the app's content didn't let the press go: it heard {heard:?}"));
        }
        rig.up(&screen, Some(1));
        rig.up(&screen, Some(0));
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// A tile following its neighbour's resize isn't moved meanwhile, nor
/// once the resize is let go till it has drawn its last size, so a press
/// on it with the drag key takes nothing. Then it moves.
#[test]
fn a_tile_following_a_resize_is_moved_once_it_has_drawn() {
    isolated("input_handler::press_drag_tests::a_tile_following_a_resize_is_moved_once_it_has_drawn", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let ((mut left, a), (mut right, b)) = tiled_pair(&mut rig);
        let taken = |rig: &mut Rig, window: &WindowElement| {
            let from = middle(rig, window);
            press_with_alt(rig, from);
            to(rig, from.0 + 60.0, from.1 + 50.0);
            let moving = rig.state.moving_in_hand();
            let_go(rig);
            moving.as_ref() == Some(window)
        };

        finger_resizes_left_tile(&mut rig, &screen, &mut left, &a, &mut right);
        assert!(!taken(&mut rig, &b), "the pointer moved a tile following its neighbour's resize");
        rig.up(&screen, Some(0));
        assert!(!taken(&mut rig, &b), "the pointer moved a tile before it drew the last size its neighbour's resize asked");
        assert!(!either_resizing(&mut rig, &mut left, &mut right), "an app is still told it's being resized");
        assert!(taken(&mut rig, &b), "the tile isn't moved once it has drawn its last size");

        // Again with another window's round on its way all the while (its
        // app slow to draw, on the other display): the drag's rounds wait,
        // and its neighbour is first asked for its size as it is let go.
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        rounds_wait(&mut rig);
        let ((mut left, a), (mut right, b)) = tiled_pair(&mut rig);
        let third = Window::framed(&mut rig, 1);
        let (mut third, c) = placed(&mut rig, third, 1, Frame { x: 700, y: 60, width: 300, height: 200 });
        c.0.toplevel().expect("a toplevel").with_pending_state(|s| s.size = Some((340, 240).into()));
        rig.state.round_send(std::slice::from_ref(&c));
        assert!(rig.state.in_round(), "the third window's round isn't on its way");
        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        left.ask_resize(&mut rig, ResizeEdge::Right);
        finger_to(&mut rig, &screen, (from.0 + 30.0, from.1));
        rig.up(&screen, Some(0));
        assert!(!taken(&mut rig, &b), "the pointer moved a tile asked to follow its neighbour's resize as the resize was let go, before it drew");
        third.sync(&mut rig);
        third.sync(&mut rig);
        assert!(!either_resizing(&mut rig, &mut left, &mut right), "an app is still told it's being resized");
        assert!(taken(&mut rig, &b), "the tile isn't moved once it has drawn its last size, after the other window's round");
    });
}

/// A tile the pointer has taken to move isn't pulled along by a finger
/// resizing its neighbour. Nothing follows the resize, and the tile
/// keeps its frame.
#[test]
fn a_tile_being_moved_does_not_follow_its_neighbours_resize() {
    isolated("input_handler::press_drag_tests::a_tile_being_moved_does_not_follow_its_neighbours_resize", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let ((mut left, a), (mut right, b)) = tiled_pair(&mut rig);
        let theirs = frame(&rig, &b);
        let on = middle(&rig, &b);
        press_with_alt(&mut rig, on);
        assert_eq!(rig.state.moving_in_hand().as_ref(), Some(&b), "the pointer hasn't taken the tile to move");

        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        left.ask_resize(&mut rig, ResizeEdge::Right);
        finger_to(&mut rig, &screen, (from.0 + 30.0, from.1));
        let followed = rig.state.drag_in_rounds() || right.resizing(&mut rig);
        rig.up(&screen, Some(0));
        drawn(&mut rig, &mut left, &a);
        drawn(&mut rig, &mut right, &b);
        let_go(&mut rig);
        assert!(!followed, "the tile being moved follows its neighbour's resize");
        assert_eq!(frame(&rig, &b), theirs, "the tile being moved was resized with its neighbour");
    });
}

/// One drag-and-drop at a time. While a finger's goes on, one the
/// pointer begins is cancelled, and Escape then ends the finger's.
#[test]
fn one_drag_and_drop_at_a_time() {
    isolated("input_handler::press_drag_tests::one_drag_and_drop_at_a_time", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 20, y: 60, width: 260, height: 180 });
        let other = Window::framed(&mut rig, 2);
        let (mut other, b) = placed(&mut rig, other, 2, Frame { x: 340, y: 60, width: 260, height: 180 });

        let from = middle(&rig, &a);
        finger_down(&mut rig, &screen, from);
        app.begin_touch_drag(&mut rig);
        assert!(rig.state.dragging, "the finger's drag-and-drop didn't begin");
        finger_to(&mut rig, &screen, (from.0 + 20.0, from.1));
        let there = middle(&rig, &b);
        to(&mut rig, there.0, there.1);
        button(&mut rig, BTN_LEFT, true);
        other.begin_pointer_drag(&mut rig);
        assert_eq!(other.drag_ends(&mut rig), (1, 0), "the pointer's drag-and-drop wasn't cancelled while the finger's went on");

        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert_eq!(app.drag_ends(&mut rig), (1, 0), "Escape didn't cancel the finger's drag-and-drop");
        assert!(!rig.state.dragging, "a drag-and-drop outlived Escape");
        button(&mut rig, BTN_LEFT, false);
        rig.up(&screen, Some(0));
        assert_eq!((app.drag_ends(&mut rig), other.drag_ends(&mut rig)), ((1, 0), (1, 0)), "a lift or a release ended a drag-and-drop again");
    });
}

/// A drag-and-drop asked for once the button is up, as an app slow to
/// draw asks for one after a quick drag, is over at once, and the app is
/// told so. It heard nothing, took its drag as still going on, and could
/// begin no other until it was started again.
#[test]
fn a_drag_asked_for_after_its_release_is_over() {
    isolated("input_handler::press_drag_tests::a_drag_asked_for_after_its_release_is_over", || {
        let mut rig = Rig::start();
        let app = Window::framed(&mut rig, 0);
        let (mut app, a) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        let there = middle(&rig, &a);
        to(&mut rig, there.0, there.1);
        button(&mut rig, BTN_LEFT, true);
        button(&mut rig, BTN_LEFT, false);
        app.begin_pointer_drag(&mut rig);
        assert!(!rig.state.dragging, "a drag-and-drop began with no button down");
        assert_eq!(app.drag_ends(&mut rig), (1, 0), "the app wasn't told its drag-and-drop is over");

        button(&mut rig, BTN_LEFT, true);
        app.begin_pointer_drag(&mut rig);
        assert!(rig.state.dragging, "the next drag-and-drop didn't begin");
        button(&mut rig, BTN_LEFT, false);
    });
}

/// A press on a Twitcher cell whose release never comes. The mouse's
/// next click reaches the window under the pointer whole, and leaves
/// the pointer free.
#[test]
fn a_click_after_a_lost_release_reaches_its_window_whole() {
    isolated("input_handler::press_drag_tests::a_click_after_a_lost_release_reaches_its_window_whole", || {
        let mut rig = Rig::start();
        let (_app, _window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        let other = Window::framed(&mut rig, 1);
        let (mut other, b) = placed(&mut rig, other, 1, Frame { x: 700, y: 120, width: 240, height: 200 });
        let mouse = mouse(21, "mouse");
        twitcher_with_the_pointer_on_a_cell(&mut rig);
        click_with(&mut rig, &mouse, BTN_LEFT, true);
        input(&mut rig, Input::Key { key: COMMAND, pressed: false });
        assert!(rig.state.twitch.is_none(), "Twitcher is still up");

        let there = middle(&rig, &b);
        to(&mut rig, there.0, there.1);
        other.take_buttons(&mut rig);
        click_with(&mut rig, &mouse, BTN_LEFT, true);
        click_with(&mut rig, &mouse, BTN_LEFT, false);
        assert_eq!(other.take_buttons(&mut rig).len(), 2, "the click after a lost release didn't reach the window whole");
        assert!(!rig.state.pointer.is_grabbed(), "the click after a lost release kept the pointer");
    });
}

/// A window its app took from the screen (a null buffer) is moved and
/// resized by nothing while it is off the screen. A move or a resize it
/// asks for then, with the touch of a finger put down before, begins
/// nothing.
#[test]
fn a_window_taken_from_the_screen_is_not_moved_or_resized_by_an_old_touch() {
    isolated("input_handler::press_drag_tests::a_window_taken_from_the_screen_is_not_moved_or_resized_by_an_old_touch", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        for (n, what) in [(0, "move"), (2, "resize")] {
            let app = Window::framed_touch(&mut rig, n);
            let (mut app, window) = placed(&mut rig, app, n, Frame { x: 20, y: 60, width: 260, height: 180 });
            let from = middle(&rig, &window);
            finger_down(&mut rig, &screen, from);
            // (For good: an app that draws again on the configure the null
            // buffer brings is back on screen, and may be moved.)
            app.unmap_for_good(&mut rig);
            if what == "move" {
                app.ask_move(&mut rig);
            } else {
                app.ask_resize(&mut rig, ResizeEdge::Right);
            }
            let began = rig.state.touch_in_hand();
            finger_to(&mut rig, &screen, (from.0 + 40.0, from.1 + 30.0));
            rig.up(&screen, Some(0));
            assert!(!began, "a {what} began on a window taken from the screen");
        }
    });
}

#[test]
fn a_press_just_outside_a_frame_takes_its_edge() {
    isolated("input_handler::press_drag_tests::a_press_just_outside_a_frame_takes_its_edge", || {
        use olo_theme::deco::RESIZE_MARGIN;
        let mut rig = Rig::start();
        let back = Window::framed(&mut rig, 0);
        let (_back, behind) = placed(&mut rig, back, 0, Frame { x: 100, y: 60, width: 500, height: 400 });
        let front = Window::framed(&mut rig, 2);
        let (mut front, window) = placed(&mut rig, front, 2, Frame { x: 200, y: 120, width: 200, height: 150 });
        assert_eq!(rig.state.space.elements().last(), Some(&window), "the second window is in front");
        let at = frame(&rig, &window);
        let y = f64::from(at.loc.y + at.size.h / 2);
        let right = f64::from(at.loc.x + at.size.w);
        let arrow = |rig: &Rig| matches!(rig.state.cursor_status, CursorImageStatus::Named(CursorIcon::Default));

        // Overshot outwards, over the window behind: still the front
        // window's right edge, which the press takes.
        to(&mut rig, right + 3.0, y);
        assert!(matches!(rig.state.cursor_status, CursorImageStatus::Named(CursorIcon::EResize)), "the edge's cursor: {:?}", rig.state.cursor_status);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let took = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(took, "a press just outside the frame resizes the window");
        assert_eq!(rig.state.space.elements().last(), Some(&window), "the window behind wasn't brought forward");

        // Past the margin, the press is the window behind's.
        to(&mut rig, right + f64::from(RESIZE_MARGIN) + 1.0, y);
        assert!(arrow(&rig), "past the margin, the arrow: {:?}", rig.state.cursor_status);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let took = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(!took, "a press past the margin resized the front window");
        assert_eq!(rig.state.space.elements().last(), Some(&behind), "the press brought the window behind forward");

        // The frame of a window behind, drawn within the front window's
        // margin, is still that window's: its left edge, not the front
        // window's right.
        let beside = Window::framed(&mut rig, 3);
        let (_beside, beside_window) = placed(&mut rig, beside, 3, Frame { x: at.loc.x + at.size.w + 2, y: at.loc.y, width: 120, height: at.size.h });
        rig.state.focus_window(&window);
        assert_eq!(rig.state.space.elements().last(), Some(&window), "the first window is in front of the third");
        assert_eq!(frame(&rig, &beside_window).loc.x, at.loc.x + at.size.w + 2, "its frame starts 2 points past the front window's");
        to(&mut rig, right + 3.0, y);
        assert!(matches!(rig.state.cursor_status, CursorImageStatus::Named(CursorIcon::WResize)), "the frame behind's own edge: {:?}", rig.state.cursor_status);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let took = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(took, "a press on the frame behind resizes its window");
        assert_eq!(rig.state.space.elements().last(), Some(&beside_window), "the window whose frame it is came forward");
        rig.request_ok(Request::Minimize { id: beside_window.id() });

        // A window of one size has no edge outside its frame: a press
        // there reaches the window behind it.
        rig.state.focus_window(&window);
        let content = window.content_size();
        front.fix_size(&mut rig, content.w, content.h);
        assert_eq!(frame(&rig, &window), at, "fixing its size left it where it was");
        to(&mut rig, right + 3.0, y);
        assert!(arrow(&rig), "beside a window of one size, the arrow: {:?}", rig.state.cursor_status);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let took = resizing_by_pointer(&rig);
        button(&mut rig, BTN_LEFT, false);
        assert!(!took, "a press beside a window of one size resized it");
        assert_eq!(rig.state.space.elements().last(), Some(&behind), "the press beside it brought the window behind forward");
    });
}
