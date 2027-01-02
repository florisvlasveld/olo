//! A floating window for the media sink Ladybird moved out of a tab.
//! A new Stage surface displays the player's frames. The original tab
//! still owns the media session, captions, audio and decoder grant.

use crate::{AppEvent, Browser, Msg, Profile, app, next_id};
use olo_browser_engine::{Action, Change, Identity, Pointer, Viewport};
use olo_kit::{
    Bounds, Cx, Element, ExternalMemory, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, Styled as _, View, WindowHandle,
    WindowOptions, agent, div, metrics as m, px, size, style, theme, widgets::Button, words::tr,
};
use std::{cell::Cell, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum End {
    Stop,
    Return,
    GpuFailure,
}

pub struct Handle {
    view: u64,
    window: WindowHandle<Player>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.window.close();
    }
}

fn player_size(width: i32, height: i32) -> (f32, f32) {
    let ratio = (width.max(1) as f32 / height.max(1) as f32).clamp(0.5, 3.);
    let w = (360. * ratio).clamp(300., 480.);
    (w, (w / ratio).min(470.).round() + m::CONTROL_HEIGHT + 2. * m::WINDOW_INSET)
}

impl Browser {
    pub fn pop_out(&mut self, index: usize, view: u64, width: i32, height: i32, cx: &mut Cx<Self>) {
        let owner = self.tabs[index].id;
        let run = self.tabs[index].run;
        let id = Identity { window: next_id(), ..owner };
        if self.selected != index || !self.showing_page() || !cx.is_window_active() || self.profile.agent || self.profile.gpu_stop.lock().unwrap().affects(&self.tabs[index]) {
            let _ = self.profile.send(run, Some(owner), view, next_id(), Action::PipEnd { keep_playing: true });
            return;
        }
        let owner_view = self.tab().view;
        let origin = self.tab().origin();
        let profile = self.profile.clone();
        let (width, height) = player_size(width, height);
        let title = if profile.private { tr("Video (Private)") } else { tr("Picture in Picture") };
        let options = WindowOptions::new(title, width, height).min_size(300., 166.).floating();
        let options = if profile.private { options.private() } else { options };
        let window = olo_kit::open_window(options, move |cx| {
            agent::protect(cx, profile.private);
            profile.register_player(id.window, cx.messenger());
            Player {
                profile,
                run,
                owner,
                owner_view,
                origin,
                id,
                view,
                bound: false,
                ended: false,
                end: End::Stop,
                pressed: false,
                surface: next_id(),
                measured: Cell::new(None),
                viewport: None,
                bounds: Cell::default(),
                shown: cx.is_window_shown(),
            }
        });
        self.tab_mut().player = Some(Handle { view, window });
        self.reschedule(cx);
        cx.invalidate();
    }

    pub fn player_done(&mut self, owner: Identity, view: u64, end: End, cx: &mut Cx<Self>) {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.id.profile == owner.profile && tab.id.tab == owner.tab && tab.id.generation == owner.generation && tab.player.as_ref().is_some_and(|player| player.view == view))
        else {
            return;
        };
        self.tabs[index].player.take();
        if end != End::Stop {
            self.select(index, cx);
            cx.activate_window();
        }
        if end == End::GpuFailure && self.tabs[index].error.is_none() {
            let message = tr("Browser couldn’t display the video on the GPU. The video returned to its tab.");
            let _ = olo_kit::widgets::open_alert(cx, "Browser", "warning", message, &["OK"], |_, _| {});
        }
        self.reschedule(cx);
        cx.invalidate();
    }
}

struct Player {
    origin: String,
    profile: Arc<Profile>,
    // The engine run that plays the video.
    run: u64,
    owner: Identity,
    owner_view: u64,
    id: Identity,
    view: u64,
    surface: u64,
    viewport: Option<Viewport>,
    measured: Cell<Option<(Viewport, f64)>>,
    bounds: Cell<Bounds<Pixels>>,
    bound: bool,
    shown: bool,
    pressed: bool,
    ended: bool,
    end: End,
}

impl Player {
    fn lost_gpu(&self) -> bool {
        let stop = *self.profile.gpu_stop.lock().unwrap();
        stop.run == self.run && self.id.window < stop.before
    }

    fn gpu_failed(&mut self, cx: &mut Cx<Self>) {
        self.end = End::GpuFailure;
        cx.close_window();
    }

    fn send(&self, action: Action) -> bool {
        self.profile.send(self.run, Some(if self.bound { self.id } else { self.owner }), self.view, next_id(), action).is_ok()
    }

    fn pointer(&self, kind: u8, at: Point<Pixels>) {
        let Some(viewport) = self.viewport else { return };
        let origin = self.bounds.get().origin;
        self.send(Action::Pointer(Pointer {
            kind,
            x: f64::from(f32::from(at.x - origin.x)) * viewport.scale,
            y: f64::from(f32::from(at.y - origin.y)) * viewport.scale,
            button: u8::from(kind < 2),
            buttons: u8::from(self.pressed),
            count: u8::from(kind < 2),
            ..Default::default()
        }));
    }

    fn clear_surface(&mut self, cx: &mut Cx<Self>) {
        cx.set_external_buffer(self.surface, None);
        self.surface = next_id();
        cx.invalidate();
    }

    fn resize(&mut self, viewport: Viewport, cx: &mut Cx<Self>) {
        // A player opening in another window can miss the broadcast.
        if !self.bound && self.lost_gpu() {
            return self.gpu_failed(cx);
        }
        if self.viewport != Some(viewport) {
            if self.profile.watch.reserve(self.id, viewport, false).is_err() {
                self.end = End::Return;
                return cx.close_window();
            }
            self.viewport = Some(viewport);
            let action = if self.bound { Action::Resize(viewport) } else { Action::PipBind { owner: self.owner_view, viewport } };
            self.bound = true;
            if !self.send(action) {
                return cx.close_window();
            }
        }
        self.send(Action::Display { hz: cx.display_refresh_hz().unwrap_or(60.) });
    }
}

impl View for Player {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Theme(_) => cx.invalidate(),
            Msg::Geometry(_, viewport) => self.resize(viewport, cx),
            Msg::Event(run, event) if run == self.run && event.id == Some(self.id) && event.view == self.view => match event.change {
                Change::PipSize { width, height } => {
                    let (w, h) = player_size(width, height);
                    cx.resize_window(size(px(w), px(h)));
                }
                Change::PipClose | Change::ViewClose => {
                    self.ended = true;
                    cx.close_window();
                }
                Change::Clear => self.clear_surface(cx),
                Change::Fallback => self.gpu_failed(cx),
                Change::ViewWebContentCrashed => cx.close_window(),
                _ => {}
            },
            Msg::Present(id, view, picture) if self.shown && id == self.id && view == self.view => {
                if self.viewport == Some(picture.viewport) {
                    cx.present_external(self.surface, picture.frame);
                } else {
                    self.clear_surface(cx);
                }
            }
            Msg::Rejected(id, view, memory, viewport) if id == self.id && view == self.view && self.viewport == Some(viewport) => {
                self.clear_surface(cx);
                if memory == ExternalMemory::DmaBuf {
                    self.gpu_failed(cx);
                } else {
                    cx.close_window();
                }
            }
            Msg::GpuStopped(run) if run == self.run && self.lost_gpu() => self.gpu_failed(cx),
            // The profile tells every player when any engine run ends. Ignore other runs.
            Msg::Lost(run, _) if run == self.run => {
                self.ended = true;
                cx.close_window();
            }
            Msg::Command(command) => {
                self.command(&command, cx);
            }
            _ => {}
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "return-video" => self.end = End::Return,
            "stop-video" | "close" => {}
            _ => return false,
        }
        cx.close_window();
        true
    }

    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        self.shown = shown;
        if !shown {
            cx.set_external_buffer(self.surface, None);
            self.surface = next_id();
        } else {
            cx.invalidate();
        }
        if self.bound {
            self.send(Action::Visibility { visible: shown });
        }
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        cx.set_external_buffer(self.surface, None);
        if !self.ended {
            self.send(Action::PipEnd { keep_playing: self.end != End::Stop });
        }
        self.profile.unregister_player(self.id.window);
        self.profile.watch.publish(self.id.window, &[]);
        app(AppEvent::PlayerDone(self.owner, self.view, self.end));
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let title = if self.profile.private { tr("Video (Private)") } else { tr("Picture in Picture") };
        if cx.window_title().as_str() != title {
            cx.set_window_title(title.to_owned());
        }
        let target = cx.messenger();
        let hz = cx.display_refresh_hz().unwrap_or(60.);
        let opacity = crate::preferences::page_opacity(&self.profile, &self.origin);
        let video = cx.canvas(move |v, g, place| {
            if place.size.width < px(1.) || place.size.height < px(1.) {
                return;
            }
            let bounds = g.external_bounds(place);
            v.bounds.set(bounds);
            let scale = g.scale_factor();
            let pixels = |p: Pixels| (f32::from(p) * scale).round() as u32;
            let viewport = Viewport { width: pixels(bounds.size.width), height: pixels(bounds.size.height), scale: scale.into() };
            if v.measured.replace(Some((viewport, hz))) != Some((viewport, hz)) {
                target.send(Msg::Geometry(v.id.tab, viewport));
            }
            style::fill_rect(g, bounds, if opacity < 1. { olo_kit::rgb(0).into() } else { style::c(theme::palette().document_background) });
            g.place_external_with_opacity(v.surface, place, opacity);
        });
        let content = div()
            .min_h_0()
            .flex_1()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v, e: &MouseDownEvent, _| {
                    v.pressed = true;
                    v.pointer(0, e.position);
                }),
            )
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, _| {
                if v.pressed && e.button == MouseButton::Left {
                    v.pressed = false;
                    v.pointer(1, e.position);
                }
            }))
            .on_window_mouse_move(cx.listener(|v, e: &MouseMoveEvent, _| {
                if v.pressed || v.bounds.get().contains(&e.position) {
                    v.pointer(2, e.position);
                }
            }))
            .child(video.size_full());
        let controls = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::TIGHT))
            .child(Button::new("Back to Tab").on_click(cx.msg_with(|_| Msg::Command("return-video".into()))))
            .child(div().flex_1())
            .child(Button::new("Stop").on_click(cx.msg_with(|_| Msg::Command("stop-video".into()))));
        div().flex().flex_col().size_full().child(content).child(controls)
    }
}
