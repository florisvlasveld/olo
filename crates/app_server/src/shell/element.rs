use std::{borrow::Cow, cell::RefCell, collections::HashMap, time::Duration};

use smithay::{
    backend::input::ButtonState,
    backend::{
        input::InputTime,
        renderer::{
            ImportAll, ImportMem, Renderer, Texture,
            element::{AsRenderElements, Kind, memory::MemoryRenderBufferRenderElement, solid::SolidColorRenderElement, surface::WaylandSurfaceRenderElement},
        },
    },
    desktop::{Window, WindowSurface, WindowSurfaceType, space::SpaceElement, utils::OutputPresentationFeedback},
    input::{
        Seat,
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, MotionEvent, PointerTarget, RelativeMotionEvent,
        },
        tablet::tool::TabletToolTarget,
        touch::{FrameMarker, TouchTarget},
    },
    output::Output,
    reexports::{
        wayland_protocols::{wp::presentation_time::server::wp_presentation_feedback, xdg::shell::server::xdg_toplevel},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    render_elements,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Serial, Size, user_data::UserDataMap},
    wayland::{
        compositor::{SurfaceData as WlSurfaceData, with_states},
        dmabuf::DmabufFeedback,
        seat::WaylandFocus,
        shell::xdg::XdgToplevelSurfaceData,
    },
};

use super::deco;
use crate::{AnvilState, focus::PointerFocusTarget, state::Backend};

thread_local! {
    /// The apps whose windows are see-through
    /// (`TilingSettings::app_opacity`), for drawing, which has no settings.
    static APP_OPACITY: RefCell<HashMap<String, (f32, f32)>> = RefCell::new(HashMap::new());
}

/// The windows of `apps` are as opaque as it says, from the next frame on.
pub fn set_app_opacity(apps: &[olo_protocol::AppOpacity]) {
    APP_OPACITY.with_borrow_mut(|kept| {
        kept.clear();
        // The first rule wins, as in TilingSettings::app_opacity. Preferences
        // keeps an all-opaque row until Remove Rule, but drawing can skip it.
        for app in apps.iter().rev() {
            let pair = (app.percent(true), app.percent(false));
            if pair == (100, 100) {
                kept.remove(&app.app_id);
            } else {
                kept.insert(app.app_id.clone(), (f32::from(pair.0) / 100.0, f32::from(pair.1) / 100.0));
            }
        }
        // Resolve Chrome's web app IDs here so a frame only borrows the ID.
        for &(chrome, ours) in olo_xdg::apps::WEB_APPS {
            kept.remove(chrome);
            if let Some(&pair) = kept.get(ours) {
                kept.insert(chrome.to_owned(), pair);
            }
        }
    });
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowElement(pub Window);

impl WindowElement {
    /// Server-side decorated right now (negotiated, and not fullscreen).
    pub fn decorated(&self) -> bool {
        self.decoration().enabled && !self.drawn_fullscreen()
    }

    /// The buffer on screen was drawn for full screen. The state being
    /// sent to the app can already say otherwise (`autotile::fullscreen`).
    pub fn drawn_fullscreen(&self) -> bool {
        match self.0.underlying_surface() {
            WindowSurface::Wayland(t) => t.with_committed_state(|s| s.is_some_and(|s| s.states.contains(xdg_toplevel::State::Fullscreen))),
        }
    }

    pub fn title(&self) -> String {
        match self.0.underlying_surface() {
            WindowSurface::Wayland(t) => with_states(t.wl_surface(), |states| states.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().title.clone())).unwrap_or_default(),
        }
    }

    /// The app id it goes by: the one it gave, or ours for one of our
    /// web apps in Chrome (`olo_xdg::apps::WEB_APPS`: olo-slack's window
    /// is `olo.slack`).
    pub fn app_id(&self) -> String {
        match self.0.underlying_surface() {
            WindowSurface::Wayland(t) => {
                olo_xdg::apps::window_app_id(with_states(t.wl_surface(), |states| states.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().app_id.clone())).unwrap_or_default())
            }
        }
    }

    /// How opaque the screen draws it (Preferences ▸ Windows ▸ App Rules):
    /// as its app's active window or as one of the others. One that fills
    /// a display is opaque. A picture or a recording of it alone doesn't
    /// ask, and neither do Overview's.
    pub fn opacity(&self) -> f32 {
        APP_OPACITY.with_borrow(|apps| {
            // (Most computers have none: no app id to look for.)
            if apps.is_empty() || self.meta().fullscreen.get() {
                return 1.0;
            }
            let WindowSurface::Wayland(t) = self.0.underlying_surface();
            let pair = with_states(t.wl_surface(), |states| {
                let role = states.data_map.get::<XdgToplevelSurfaceData>()?.lock().unwrap();
                let id = role.app_id.as_deref()?;
                apps.get(id).copied()
            });
            pair.map_or(1.0, |(active, inactive)| if self.decoration().focused { active } else { inactive })
        })
    }

    /// The client's own geometry size (without our decoration).
    pub fn content_size(&self) -> Size<i32, Logical> {
        SpaceElement::geometry(&self.0).size
    }

    /// Offset from this element's render origin to the client's render origin.
    pub(crate) fn client_render_offset(&self) -> Point<i32, Logical> {
        let geo = SpaceElement::geometry(&self.0);
        if self.decorated() { deco::content_offset() - geo.loc } else { Point::default() }
    }

    /// Where the client's geometry starts relative to the element location.
    pub fn content_offset(&self) -> Point<i32, Logical> {
        if self.decorated() { deco::content_offset() } else { Point::default() }
    }

    /// Element size for a given client size.
    pub fn outer_size(&self, content: Size<i32, Logical>) -> Size<i32, Logical> {
        if self.decorated() { content + deco::extra_size() } else { content }
    }

    /// Whether it has Olo's frame once it answers the configure it is
    /// about to get: it asked for server-side decorations (xdg-decoration
    /// or KDE's) and isn't to be fullscreen. `decorated` only changes when
    /// it answers, so it is false until a new window's first answer.
    /// Over xdg-decoration, only while its app keeps the decoration
    /// object (`ToplevelSurface::has_decoration`).
    pub fn will_be_decorated(&self) -> bool {
        use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
        let WindowSurface::Wayland(t) = self.0.underlying_surface();
        let (server, fullscreen) = t.with_pending_state(|s| (s.decoration_mode == Some(Mode::ServerSide), s.states.contains(xdg_toplevel::State::Fullscreen)));
        ((server && t.has_decoration()) || crate::state::kde_server_side(t.wl_surface())) && !fullscreen
    }

    /// Client size for a given element size, as the next configure asks
    /// for it.
    pub fn inner_size(&self, outer: Size<i32, Logical>) -> Size<i32, Logical> {
        if self.will_be_decorated() {
            let extra = deco::extra_size();
            ((outer.w - extra.w).max(1), (outer.h - extra.h).max(1)).into()
        } else {
            outer
        }
    }

    /// Rolled up to just its tab.
    pub fn rolled(&self) -> bool {
        self.decorated() && self.decoration().rolled
    }

    /// Only its tab shows: rolled up, behind others in its group, being
    /// put in a group by hand, or come to the front of it with something
    /// new to draw first (`Decoration::fronting`).
    pub(crate) fn tab_only(&self) -> bool {
        self.decorated() && {
            let d = self.decoration();
            d.rolled || d.behind || d.docked || d.fronting.is_some()
        }
    }

    pub(crate) fn on_decoration(&self, location: Point<f64, Logical>) -> bool {
        if !self.decorated() {
            return false;
        }
        let title = self.window_label();
        let content = self.content_size();
        self.decoration().is_on_decoration(&title, content, location)
    }

    /// Whether `location` (element-local) is in the resize margin outside
    /// its frame (`deco::RESIZE_MARGIN`), not on its frame, tab or content.
    /// (Asked at every move over a window: inside the frame's outer line,
    /// the answer comes without the title being looked up.)
    pub(crate) fn in_resize_margin(&self, location: Point<f64, Logical>) -> bool {
        if !self.decorated() {
            return false;
        }
        let content = self.content_size();
        !deco::within_frame(content, location) && matches!(self.decoration().hit(&self.window_label(), content, location), deco::Part::Frame(_))
    }

    pub fn surface_under(&self, location: Point<f64, Logical>, window_type: WindowSurfaceType) -> Option<(PointerFocusTarget, Point<i32, Logical>)> {
        // Behind the window Focus shows (`shell::modes`).
        if self.meta().covered.get() {
            return None;
        }
        if self.on_decoration(location) {
            return Some((PointerFocusTarget::SSD(SSD(self.clone())), Point::default()));
        }
        if self.tab_only() || self.frame_keyboard() {
            return None;
        }
        let offset = self.client_render_offset();

        let surface_under = self.0.surface_under(location - offset.to_f64(), window_type);
        let (under, loc) = match self.0.underlying_surface() {
            WindowSurface::Wayland(_) => surface_under.map(|(surface, loc)| (PointerFocusTarget::WlSurface(surface), loc)),
        }?;
        Some((under, loc + offset))
    }

    pub fn with_surfaces<F>(&self, processor: F)
    where
        F: FnMut(&WlSurface, &WlSurfaceData),
    {
        self.0.with_surfaces(processor);
    }

    pub fn send_frame<T, F>(&self, output: &Output, time: T, throttle: Option<Duration>, primary_scan_out_output: F)
    where
        T: Into<Duration>,
        F: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
    {
        self.0.send_frame(output, time, throttle, primary_scan_out_output)
    }

    pub fn send_dmabuf_feedback<'a, P, F>(&self, output: &Output, primary_scan_out_output: P, select_dmabuf_feedback: F)
    where
        P: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
        F: Fn(&WlSurface, &WlSurfaceData) -> &'a DmabufFeedback + Copy,
    {
        self.0.send_dmabuf_feedback(output, primary_scan_out_output, select_dmabuf_feedback)
    }

    pub fn take_presentation_feedback<F1, F2>(&self, output_feedback: &mut OutputPresentationFeedback, primary_scan_out_output: F1, presentation_feedback_flags: F2)
    where
        F1: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
        F2: FnMut(&WlSurface, &WlSurfaceData) -> wp_presentation_feedback::Kind + Copy,
    {
        self.0.take_presentation_feedback(output_feedback, primary_scan_out_output, presentation_feedback_flags)
    }

    #[inline]
    pub fn is_wayland(&self) -> bool {
        self.0.is_wayland()
    }

    #[inline]
    pub fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }

    #[inline]
    pub fn user_data(&self) -> &UserDataMap {
        self.0.user_data()
    }
}

impl IsAlive for WindowElement {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SSD(pub WindowElement);

impl IsAlive for SSD {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for SSD {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }
}

const BTN_LEFT: u32 = 0x110;

impl<BackendData: Backend> PointerTarget<AnvilState<BackendData>> for SSD {
    fn enter(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &MotionEvent) {
        data.deco_motion(&self.0, event.location);
    }
    fn motion(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &MotionEvent) {
        data.deco_motion(&self.0, event.location);
    }
    fn relative_motion(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &RelativeMotionEvent) {}
    fn button(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &ButtonEvent) {
        let pressed = event.state == ButtonState::Pressed;
        data.deco_button(seat, &self.0, event.button, pressed, event.serial);
    }
    fn axis(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, frame: AxisFrame) {
        if self.0.decoration().hover == deco::Part::Panel {
            let rows = frame.v120.map_or(frame.axis.1 / 24., |(_, v)| v as f64 / 120.);
            data.bundle_input(&self.0, super::bundles::panel::Input::Wheel(rows));
        }
    }
    fn frame(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>) {}
    fn leave(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, _serial: Serial, _time: InputTime) {
        data.deco_leave(&self.0);
    }
    fn gesture_swipe_begin(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GestureSwipeBeginEvent) {}
    fn gesture_swipe_update(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GestureSwipeUpdateEvent) {}
    fn gesture_swipe_end(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GestureSwipeEndEvent) {}
    fn gesture_pinch_begin(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GesturePinchBeginEvent) {}
    fn gesture_pinch_update(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GesturePinchUpdateEvent) {}
    fn gesture_pinch_end(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GesturePinchEndEvent) {}
    fn gesture_hold_begin(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GestureHoldBeginEvent) {}
    fn gesture_hold_end(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &GestureHoldEndEvent) {}
}

impl<BackendData: Backend> TouchTarget<AnvilState<BackendData>> for SSD {
    fn down(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::DownEvent) {
        data.deco_motion(&self.0, event.location);
        data.deco_button(seat, &self.0, BTN_LEFT, true, event.serial);
    }

    fn up(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::UpEvent) {
        data.deco_button(seat, &self.0, BTN_LEFT, false, event.serial);
    }

    fn motion(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::MotionEvent) {
        data.deco_motion(&self.0, event.location);
    }

    fn frame(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _marker: FrameMarker) {}

    fn cancel(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, _marker: FrameMarker) {
        data.deco_leave(&self.0);
    }

    fn shape(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &smithay::input::touch::ShapeEvent) {}

    fn orientation(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _event: &smithay::input::touch::OrientationEvent) {}

    fn last_frame(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>) -> Option<FrameMarker> {
        None
    }
}

impl<BackendData: Backend> TabletToolTarget<AnvilState<BackendData>> for SSD {
    fn proximity_in(
        &self,
        _seat: &Seat<AnvilState<BackendData>>,
        _data: &mut AnvilState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _tablet: &smithay::input::tablet::Tablet,
        _serial: Serial,
    ) {
    }

    fn proximity_out(&self, _seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, _tool_descriptor: &smithay::backend::input::TabletToolDescriptor) {
        data.deco_leave(&self.0);
    }

    fn down(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::DownEvent,
    ) {
        data.deco_button(seat, &self.0, BTN_LEFT, true, event.serial);
    }

    fn up(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::UpEvent,
    ) {
        data.deco_button(seat, &self.0, BTN_LEFT, false, event.serial);
    }

    fn motion(
        &self,
        _seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::MotionEvent,
    ) {
        data.deco_motion(&self.0, event.location);
    }

    fn button(
        &self,
        _seat: &Seat<AnvilState<BackendData>>,
        _data: &mut AnvilState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _event: &smithay::input::tablet::tool::ButtonEvent,
    ) {
    }

    fn axis(
        &self,
        _seat: &Seat<AnvilState<BackendData>>,
        _data: &mut AnvilState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _frame: smithay::input::tablet::tool::AxisFrame,
    ) {
    }

    fn frame(&self, _seat: &Seat<AnvilState<BackendData>>, _data: &mut AnvilState<BackendData>, _tool_descriptor: &smithay::backend::input::TabletToolDescriptor, _time: InputTime) {}
}

/// Whether a size waits in a toplevel's state to be sent: one a resize's
/// round holds back until its client has caught up (`grabs`,
/// `rounds`), which an activation's configure mustn't send early.
fn size_waits(t: &smithay::wayland::shell::xdg::ToplevelSurface) -> bool {
    use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
    smithay::wayland::compositor::with_states(t.wl_surface(), |states| {
        states.data_map.get::<XdgToplevelSurfaceData>().is_some_and(|d| {
            let d = d.lock().unwrap();
            d.server_pending.as_ref().is_some_and(|p| p.size != d.current_server_state().size)
        })
    })
}

impl SpaceElement for WindowElement {
    fn geometry(&self) -> Rectangle<i32, Logical> {
        let geo = SpaceElement::geometry(&self.0);
        if self.decorated() { Rectangle::from_size(geo.size + deco::extra_size()) } else { geo }
    }
    fn bbox(&self) -> Rectangle<i32, Logical> {
        let bbox = SpaceElement::bbox(&self.0);
        if self.rolled() || self.decorated() && self.decoration().docked {
            let tab = self.decoration().tab_layout(&self.window_label(), self.content_size());
            return tab.rect();
        }
        if self.decorated() {
            let geo = SpaceElement::geometry(&self.0);
            let frame = Rectangle::from_size(geo.size + deco::extra_size());
            let mut client = bbox;
            client.loc += self.client_render_offset();
            frame.merge(client)
        } else {
            bbox
        }
    }
    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        // (Behind the window Focus shows: nothing, `shell::modes`; one
        // filling a display is found by that display alone.)
        !self.meta().covered.get()
            && !self.meta().fullscreen.get()
            && (self.on_decoration(*point) || !self.tab_only() && !self.frame_keyboard() && SpaceElement::is_in_input_region(&self.0, &(*point - self.client_render_offset().to_f64())))
    }
    fn z_index(&self) -> u8 {
        SpaceElement::z_index(&self.0)
    }

    fn set_activate(&self, activated: bool) {
        self.decoration().focused = activated;
        // Looked at: its red dot fades, where its app said it would.
        if activated && !self.frame_keyboard() && self.meta().unread.get().is_some_and(|u| u.clear_on_focus) {
            self.meta().unread_fade();
        }
        // Its client told at once (Ben, 2026-11-24: switched to "by
        // clicking on the app on the deskbar or cmd+tab sometimes it
        // doesn't seem to focus the window for text entry"). The state was
        // set and never sent: a window switched away from learnt it wasn't
        // active from the next configure of any kind (a tile, a zoom), and
        // switched back to by the keyboard or Deskbar it was never told it
        // was again. Chrome, GTK and Qt go by that state, not by having
        // the keyboard, and took no typing until clicked in; the kit's own
        // windows go by the keyboard, and an activation alone they answer
        // without drawing. Not before its first configure (that one says
        // it), and not where a size waits to go (a resize's round holds
        // it back, and sends this with it).
        if self.0.set_activated(activated && !self.frame_keyboard())
            && let WindowSurface::Wayland(t) = self.0.underlying_surface()
            && t.is_initial_configure_sent()
            && !size_waits(t)
        {
            t.send_pending_configure();
        }
    }
    fn output_enter(&self, output: &Output, overlap: Rectangle<i32, Logical>) {
        SpaceElement::output_enter(&self.0, output, overlap);
    }
    fn output_leave(&self, output: &Output) {
        SpaceElement::output_leave(&self.0, output);
    }
    #[profiling::function]
    fn refresh(&self) {
        SpaceElement::refresh(&self.0);
    }
}

render_elements!(
    pub WindowRenderElement<R> where R: ImportAll + ImportMem;
    Window=WaylandSurfaceRenderElement<R>,
    Tab=crate::render::Exact<MemoryRenderBufferRenderElement<R>>,
    Decoration=SolidColorRenderElement,
);

impl<R: Renderer> std::fmt::Debug for WindowRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(arg0) => f.debug_tuple("Window").field(arg0).finish(),
            Self::Tab(arg0) => f.debug_tuple("Tab").field(arg0).finish(),
            Self::Decoration(arg0) => f.debug_tuple("Decoration").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

impl WindowElement {
    /// Its client's surfaces at `location`, with their menus or without.
    fn client_elements<R>(&self, renderer: &mut R, location: Point<i32, Physical>, scale: Scale<f64>, alpha: f32, menus: bool) -> Vec<WindowRenderElement<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Texture + Send + 'static,
    {
        if menus {
            return AsRenderElements::render_elements(&self.0, renderer, location, scale, alpha);
        }
        let Some(surface) = self.0.wl_surface() else { return Vec::new() };
        let mut surfaces = smithay::backend::renderer::element::surface::render_elements_from_surface_tree(renderer, &surface, location, scale, alpha, Kind::ScanoutCandidate);
        WaylandSurfaceRenderElement::<R>::clip_opaque_subsurfaces(&mut surfaces, alpha);
        surfaces.into_iter().map(WindowRenderElement::Window).collect()
    }

    /// Its menus (its popups: a context menu, a menu bar's, a menu
    /// field's list) for the window drawn at `location`, to go over
    /// everything but the overlays (lock, screenshot): drawn with it,
    /// they went under Deskbar when opened near it.
    pub fn menu_elements<R>(&self, renderer: &mut R, location: Point<i32, Physical>, scale: Scale<f64>, alpha: f32) -> Vec<WindowRenderElement<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Texture + Send + 'static,
    {
        let Some(surface) = self.menus_drawn() else { return Vec::new() };
        let alpha = if self.meta().ghost.get() { alpha.min(0.45) } else { alpha };
        let location = location + self.client_render_offset().to_physical_precise_round(scale);
        let geo = SpaceElement::geometry(&self.0);
        let mut out = Vec::new();
        for (popup, offset) in smithay::desktop::PopupManager::popups_for_surface(&surface) {
            let at = location + (geo.loc + offset - popup.geometry().loc).to_physical_precise_round(scale);
            let drawn =
                smithay::backend::renderer::element::surface::render_elements_from_surface_tree(renderer, popup.wl_surface(), at, scale, alpha, smithay::backend::renderer::element::Kind::Unspecified);
            out.extend(drawn.into_iter().map(WindowRenderElement::Window));
            // Its shadow, under it (elements go topmost first).
            if let Some(shown) = super::shadow::casts(popup.wl_surface()) {
                let rect = Rectangle::new(at + shown.loc.to_physical_precise_round(scale), shown.size.to_physical_precise_round(scale));
                out.extend(super::shadow::elements(renderer, popup.wl_surface(), rect, scale.x, alpha).into_iter().map(WindowRenderElement::Tab));
            }
        }
        out
    }

    /// Where its menus are drawn (`menu_elements`) for the window drawn
    /// at `location` (in the desktop's points, where `menu_elements` takes
    /// pixels): the bounds of each one's surfaces. None while it draws
    /// none.
    pub fn menu_rects(&self, location: Point<i32, Logical>) -> Vec<Rectangle<i32, Logical>> {
        let Some(surface) = self.menus_drawn() else { return Vec::new() };
        let location = location + self.client_render_offset();
        let geo = SpaceElement::geometry(&self.0);
        smithay::desktop::PopupManager::popups_for_surface(&surface)
            .map(|(popup, offset)| smithay::desktop::utils::bbox_from_surface_tree(popup.wl_surface(), location + geo.loc + offset - popup.geometry().loc))
            .collect()
    }

    /// Its surface, while its menus are drawn. They aren't while it is
    /// behind the window Focus shows, while only its tab shows, or while
    /// a bundle holds it hidden or as a panel.
    fn menus_drawn(&self) -> Option<Cow<'_, WlSurface>> {
        if self.meta().covered.get() || self.tab_only() || self.frame_keyboard() {
            return None;
        }
        self.0.wl_surface()
    }

    /// Which of its menus' surfaces is at `location` (from where it is
    /// drawn, as `surface_under`), over Deskbar as they are drawn.
    pub fn menu_under(&self, location: Point<f64, Logical>) -> Option<(PointerFocusTarget, Point<i32, Logical>)> {
        if self.meta().covered.get() || self.tab_only() || self.frame_keyboard() {
            return None;
        }
        let offset = self.client_render_offset();
        let (surface, loc) = self.0.surface_under(location - offset.to_f64(), WindowSurfaceType::POPUP | WindowSurfaceType::SUBSURFACE)?;
        Some((PointerFocusTarget::WlSurface(surface), loc + offset))
    }
}

impl<R> AsRenderElements<R> for WindowElement
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    type RenderElement = WindowRenderElement<R>;

    fn render_elements<C: From<Self::RenderElement>>(&self, renderer: &mut R, location: Point<i32, Physical>, scale: Scale<f64>, alpha: f32) -> Vec<C> {
        self.render_parts(renderer, location, scale, alpha, true)
    }
}

impl WindowElement {
    /// What it draws (`render_elements`), with its menus (its popups) or
    /// without: the screen draws them on their own, over Deskbar
    /// (`menu_elements`).
    pub fn render_parts<R, C>(&self, renderer: &mut R, location: Point<i32, Physical>, scale: Scale<f64>, alpha: f32, menus: bool) -> Vec<C>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Texture + Send + 'static,
        C: From<WindowRenderElement<R>>,
    {
        let (hidden, panel) = self.decoration().bundle.as_ref().map_or((false, false), |b| (b.hidden, b.panel));
        if hidden && !panel || panel && !self.decorated() {
            return Vec::new();
        }
        // Being moved over another of its app's windows: see-through.
        let alpha = if self.meta().ghost.get() { alpha.min(0.45) } else { alpha };
        let window_bbox = SpaceElement::bbox(&self.0);

        // New: its glow behind it (`glow`), while it lasts.
        let glow = self.meta().glow_strength() * alpha;
        if self.decorated() && !window_bbox.is_empty() {
            let title = self.window_label();
            let content = self.content_size();
            let start = std::time::Instant::now();
            // (Its red dot: room on the tab while it's there, drawn over it
            // as strong as it is, `deco::dot_elements`.)
            let dot = self.meta().unread_strength();
            self.decoration().dot = dot > 0.0;
            let (mut tabs, frame, tip) = self.decoration().render_elements(renderer, &title, content, location, scale, alpha);
            if dot > 0.0 && !hidden {
                // (Over the tab: elements go topmost first.)
                let dots = self.decoration().dot_elements(renderer, &title, content, location, scale, alpha * dot);
                tabs.splice(0..0, dots);
            }
            if self.tab_only() {
                return tip.into_iter().chain(tabs).map(WindowRenderElement::Tab).map(C::from).collect();
            }
            let decorated = start.elapsed();
            let client_location = location + self.client_render_offset().to_physical_precise_round(scale);
            let mut window_elements = if panel { Vec::new() } else { self.client_elements(renderer, client_location, scale, alpha, menus) };
            if let Some(tip) = tip {
                // The tip sits below popups and above the document, even
                // when color conversion keeps a page off the scanout plane.
                let at = window_elements.partition_point(|e| !matches!(e, WindowRenderElement::Window(s) if s.surface_kind() == Kind::ScanoutCandidate));
                window_elements.insert(at, WindowRenderElement::Tab(tip));
            }
            let client = start.elapsed() - decorated;
            let halo = if glow > 0.0 {
                let (outline, tab) = self.decoration().outline(&title, content, location, scale);
                self.meta().glow_pieces.borrow_mut().elements(renderer, outline, Some(tab), scale.x, glow)
            } else {
                Vec::new()
            };
            // (Which of them made a slow frame slow: `render::slow_elements`.)
            if start.elapsed() > std::time::Duration::from_millis(4) {
                tracing::info!(
                    "slow window elements: decoration {:.1} ms, the client's surfaces {:.1} ms ({} elements), glow {:.1} ms",
                    decorated.as_secs_f64() * 1e3,
                    client.as_secs_f64() * 1e3,
                    window_elements.len(),
                    (start.elapsed() - decorated - client).as_secs_f64() * 1e3
                );
            }

            // Popups and the window first, so menus overlap the tab.
            window_elements
                .into_iter()
                .chain(tabs.into_iter().map(WindowRenderElement::Tab))
                .chain(frame.into_iter().map(WindowRenderElement::Decoration))
                .chain(halo.into_iter().map(WindowRenderElement::Tab))
                .map(C::from)
                .collect()
        } else {
            let mut elements: Vec<C> = self.client_elements(renderer, location, scale, alpha, menus).into_iter().map(C::from).collect();
            if glow > 0.0 {
                // Round what it draws as its window (its own frame, if any).
                let g = self.0.geometry();
                let outline = Rectangle::<i32, Physical>::new(location + g.loc.to_physical_precise_round(scale), g.size.to_physical_precise_round(scale));
                let halo = self.meta().glow_pieces.borrow_mut().elements(renderer, outline, None, scale.x, glow);
                elements.extend(halo.into_iter().map(WindowRenderElement::Tab).map(C::from));
            }
            elements
        }
    }
}

#[test]
fn window_opacity_keeps_defaults_out_of_the_drawing_copy() {
    let mut settings = olo_protocol::TilingSettings::default();
    settings.set_app_opacity("olo.mail", Some((100, 100)));
    settings.set_app_opacity("olo.browser", Some((120, 255)));
    set_app_opacity(settings.app_opacities());
    assert_eq!(settings.app_opacities().len(), 2);
    assert!(APP_OPACITY.with_borrow(|rules| rules.is_empty()));
}
