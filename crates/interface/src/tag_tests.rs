//! A window's xdg-toplevel-tag words, set while it runs: words set "now"
//! (`WindowCx::set_toplevel_tag_now`) reach the compositor before any
//! frame of what the window shows after them; words set "after a frame"
//! (`WindowCx::set_toplevel_tag_after_frame`) only once a frame drawn from
//! what it shows after them is committed, never with a frame drawn from
//! what it showed before; and words set now drop older ones still waiting
//! for a frame. The kit lists a window private with them (`private`, as
//! soon as it shows something private, and taken away only after a frame
//! that shows nothing private), so a reader of the window list never sees
//! a private frame of a window listed public. On a real window of a
//! headless program, which in the kit's tests notes each tag and frame in
//! turn, as a compositor would be sent them.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use crate::{Cx, Element, ParentElement as _, Styled as _, TAG_NOTES, TagNote, View, WindowCx, WindowSpec, div, px};

const HANG_GUARD: Duration = Duration::from_secs(20);

/// As many squares as `shown` says, each one quad in a frame.
struct Squares {
    shown: Arc<AtomicUsize>,
}

impl View for Squares {
    type Message = ();

    fn body(&mut self, _cx: &mut Cx<Self>) -> Element {
        let n = self.shown.load(Ordering::SeqCst);
        div().size_full().flex().children((0..n).map(|_| div().w(px(10.0)).h(px(10.0)).bg(crate::hsla(0.0, 0.8, 0.5, 1.0))))
    }
}

/// The window's stage draws a frame now, as a compositor's callback would
/// have it: from the latest commit it has.
fn draw_now(cx: &WindowCx) {
    let id = cx.window_id();
    crate::display::display().ask(move |on| on.stage(id).map(|stage| stage.picture_ready(0)));
}

#[test]
fn private_words_go_before_a_private_frame_and_leave_after_a_public_one() {
    crate::clock_tests::program();
    let shown = Arc::new(AtomicUsize::new(1));
    let spec = WindowSpec { toplevel_tag: Some("floating".into()), ..WindowSpec::new("tags", 100.0, 100.0) };
    let window = crate::open_window(spec, {
        let shown = shown.clone();
        move |_| Squares { shown }
    });
    let (tx, done) = mpsc::channel();
    window.with(move |cx| {
        assert_eq!(cx.toplevel_tag(), "floating", "the words it opened with");
        // One square stands for what isn't private, two for what is.
        let show = |cx: &mut WindowCx, n: usize| {
            shown.store(n, Ordering::SeqCst);
            cx.invalidate_main_view();
        };
        // Private: the words go out before the frame that shows it.
        cx.set_toplevel_tag_now("floating private");
        show(cx, 2);
        assert!(cx.flush_now());
        // Public again: a frame drawn before the looper commits shows the
        // private squares still, and the words wait for the next frame.
        cx.set_toplevel_tag_after_frame("floating");
        show(cx, 1);
        draw_now(cx);
        assert!(cx.flush_now());
        draw_now(cx);
        // Public words waiting for a frame, then private again before it:
        // the public words are never sent.
        cx.set_toplevel_tag_now("floating private");
        show(cx, 2);
        assert!(cx.flush_now());
        cx.set_toplevel_tag_after_frame("floating");
        show(cx, 1);
        assert!(cx.flush_now());
        cx.set_toplevel_tag_now("floating private");
        show(cx, 2);
        assert!(cx.flush_now());
        draw_now(cx);
        // Words to take away with nothing else changed: a frame for them.
        cx.set_toplevel_tag_after_frame("floating");
        assert!(cx.flush_now());
        draw_now(cx);
        let _ = tx.send(());
    });
    done.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window's frames");
    window.close();
    // (From the first words on: what the window drew as it opened isn't
    // this test's.)
    let notes: Vec<TagNote> = TAG_NOTES.lock().unwrap().iter().filter(|(title, _)| title == "tags").map(|(_, note)| note.clone()).skip_while(|note| matches!(note, TagNote::Frame(_))).collect();
    let tag = |words: &str| TagNote::Tag(words.into());
    assert_eq!(
        notes,
        [tag("floating private"), TagNote::Frame(2), TagNote::Frame(1), tag("floating"), tag("floating private"), tag("floating private"), TagNote::Frame(2), TagNote::Frame(2), tag("floating"),]
    );
}
