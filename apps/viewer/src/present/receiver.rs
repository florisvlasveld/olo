//! The slides on an AirPlay receiver or a Chromecast: their window leaves full
//! screen, takes the size of the receiver's screen in pixels, so its frames go
//! out as they are drawn, and is shown there live (`olo-airplay show`). The
//! speaker's view has the display to itself meanwhile.

use olo_kit::{Cx, px, size, watch};
use olo_protocol::{
    Client, Reply, Request,
    airplay::{self, Shown},
};

use super::{Talk, Word};
use crate::{Doc, DocMsg};

pub struct Receiver {
    /// The receiver, as the menu names it (`Paired::key`).
    pub key: String,
    screen: Option<(u32, u32)>,
    /// Told as the show starts and ends.
    _watch: Option<watch::Watch>,
}

/// The desktop's number for this program's window titled `title`.
fn window_titled(title: &str) -> Option<u64> {
    let Ok(Reply::Windows { windows }) = Client::connect().ok()?.request(&Request::ListWindows) else { return None };
    let me = std::process::id() as i32;
    windows.into_iter().find(|w| w.pid == Some(me) && w.title == title).map(|w| w.id)
}

impl Doc {
    pub fn show_on_receiver(&mut self, key: String, cx: &mut Cx<Self>) {
        self.stop_receiver();
        let tell = cx.messenger();
        let Some(talk) = &mut self.talk else { return };
        let (id, title) = (talk.id, Talk::slides_title(&talk.show.borrow().name));
        let watch = {
            let (title, begun) = (title.clone(), std::sync::atomic::AtomicBool::new(false));
            watch::watch([airplay::dir()], move |_| {
                use std::sync::atomic::Ordering::Relaxed;
                match airplay::all().into_iter().find(|p| p.live && p.title == title) {
                    Some(playing) => {
                        begun.store(true, Relaxed);
                        if let Some(screen) = playing.screen {
                            tell.send(DocMsg::Talk(id, Word::Receiver(Some(screen))));
                        }
                    }
                    None if begun.swap(false, Relaxed) => {
                        tell.send(DocMsg::Talk(id, Word::Receiver(None)));
                    }
                    None => {}
                }
            })
        };
        talk.windowed = false;
        talk.receiver = Some(Receiver { key: key.clone(), screen: None, _watch: watch });
        talk.slides.with(cx, |cx| cx.leave_full_screen());
        self.place_talk(cx);
        cx.work(
            move || {
                let shown = window_titled(&title).ok_or_else(|| "its window isn't there".to_owned()).and_then(|id| airplay::show_on(&key, &Shown::Window { id, title }).map_err(|e| e.to_string()));
                shown.inspect_err(|e| tracing::warn!("the slides couldn't be shown on the receiver: {e}")).is_ok()
            },
            move |shown| DocMsg::Talk(id, if shown { Word::Shown } else { Word::Receiver(None) }),
        );
    }

    pub(super) fn receiver_screen(&mut self, screen: (u32, u32), cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        let Some(receiver) = talk.receiver.as_mut().filter(|r| r.screen != Some(screen)) else { return };
        receiver.screen = Some(screen);
        talk.slides.with(cx, |cx| {
            let s = cx.scale_factor();
            cx.resize_window(size(px(screen.0 as f32 / s), px(screen.1 as f32 / s)));
        });
    }

    /// The receiver stopped by itself (its remote, the network): the
    /// slides come back to a display.
    pub(super) fn receiver_gone(&mut self, cx: &mut Cx<Self>) {
        if self.talk.as_mut().is_some_and(|t| t.receiver.take().is_some()) {
            self.place_talk(cx);
        }
    }

    /// Stops showing on a receiver, if the slides are on one.
    pub(super) fn stop_receiver(&mut self) {
        let Some(talk) = &mut self.talk else { return };
        if talk.receiver.take().is_none() {
            return;
        }
        let title = Talk::slides_title(&talk.show.borrow().name);
        // (Done before the program ends, if it ends with the talk.)
        olo_kit::store::edit(move || {
            for playing in airplay::all().into_iter().filter(|p| p.live && p.title == title) {
                if let Err(e) = olo_xdg::spawn_detached(&format!("olo-airplay stop --pid {}", playing.pid)) {
                    tracing::warn!("the slides are still shown on the receiver: {e}");
                }
            }
        });
    }
}
