# Olo's Smithay

The compositor library app_server is built on. It began as Smithay 0.7.0
at upstream's commit 24647fc8d00131eb7f388efed26e35ea316b0018 (Smithay's
authors, under the MIT license, [smithay/LICENSE.txt](smithay/LICENSE.txt);
https://github.com/Smithay/smithay), and is Olo's own now: changed as
Olo needs, never synced with upstream.

- `smithay`: the library (`src/`, with its `build.rs` and the two C
  probes it compiles to see what the system's gbm can do).
- `smithay-drm-extras`: EDID and display-info helpers, as published.

Upstream's examples (anvil, smallvil), its test clients, benches and
docs aren't here: app_server (`crates/app_server`) is Olo's anvil.

What Olo changed, so far (see "Every frame on time" in
[docs/HACKING.md](../docs/HACKING.md)):

- `xdg-output` includes the last partial point in the display size it
  reports, as `Space` does for layout and input. A display 1372 pixels
  wide at 3× has 458 addressable points across.
- Smithay clips opaque regions at the surface edges before combining
  them. Adjacent rectangles can cover a page together. When a window
  fades, the page hides the background once, and Pixman keeps the
  edge pixels’ own alpha when scaling an ARGB page.
- `OutputDamageTracker` remembers the commit of each visible copy of
  a surface. A copy one frame behind now repaints when it catches up.
- `WaylandSurfaceRenderElement::surface_kind` keeps the role assigned
  in the window’s surface tree. A document that needs color conversion
  stays below a bundle’s tab tip and off the direct scanout plane.
- The GLES renderer converts a single-pixel buffer from the color
  space the client set on its surface, as it does for a texture.
- A synchronized subsurface's position belongs to its parent. On the
  parent commit, `MultiCache` commits only that position. The other
  pending surface state waits for the child to commit it.
- A surface that needs color conversion or group clipping offers no
  buffer for direct scanout. The primary DRM plane can accept even
  `Kind::Unspecified`, which would bypass the renderer.

- `wayland-server` is asked for libwayland 1.23, whose
  `wl_display_set_default_max_buffer_size` app_server uses
  (`UNREAD_EVENTS`).
- No default features: Olo is Wayland only, and a workspace build
  unifies a package's features across members, so upstream's default
  (X11, Xwayland, winit with X11) reached app_server. It names what it
  uses. And winit itself is asked for Wayland alone (`Cargo.toml`:
  upstream's `winit` dependency had its "x11" feature too, so
  `backend_winit`, which app_server's nested development run uses,
  still built winit-x11, x11rb and x11-dl into app_server until
  2026-11-12). The X11 backend and Xwayland sources are upstream's,
  behind features nothing turns on: not built, kept so the tree stays
  upstream's to merge with (their optional `x11rb` is why that name is
  still in Cargo.lock, in no build).
- A session lock can cover each `wl_output` global once, even if the
  client binds it twice. Destroying the lock role or its `wl_surface`
  frees the output for another lock window. When app_server publishes
  a panel again after the lid opens, the locker can cover the new
  global while its previous window closes.
- A zero or negative size in `wl_shm_pool.resize` ends only the
  requesting client's connection. Smithay used to report the error
  and then try to resize the pool anyway. A size of zero aborted
  app_server. The `out_of_sight` tests check that a second client
  stays connected and that a pool can grow to fit a new buffer.
- When a client destroys a window icon's buffer before the icon,
  upstream sends the fatal `no_buffer` error. Olo drops that buffer,
  keeps the icon's name and other sizes, and warns once per icon.
  This keeps gamescope connected. The Wayland client in app_server's
  `out_of_sight` test changes its window title after dropping the buffer.
- Where a frame's time goes is told to `backend::renderer::PHASE_HOOK`:
  the DRM compositor's "planes", "atomic test" and "render_output", the
  damage tracker's "draws" and "finish" (the flush to the GPU and its
  fence).
- An element refused an overlay plane without a test says why
  (`RenderingReason::Overlaps`, `Underlay`, `PlaneTaken`; upstream gave
  no reason), so a frame's record can say what was drawn and why.
- A window's own surfaces are `Kind::ScanoutCandidate` (upstream:
  `Unspecified`, which the compositor never tries on a plane), so a
  window whose buffer changes every frame can go straight to an overlay
  plane. Its popups stay as they were.
- The cursor plane is kept on the display: clipped at an edge (the
  destination the part of the pointer on the display, the source the
  same part of its buffer), tested when its size changes, no plane at
  all when the pointer is wholly off the display. apple-drm's overlay
  plane standing in for a cursor plane refused one hanging off the
  display with EINVAL.
- Every commit of a cursor plane puts it at the top of its `zpos`, where
  the driver lets that be set. Planes keep the order the last DRM master
  gave them, and upstream only reads it. On an AYN Thor (msm) an earlier
  session had left the primary planes at 255 and the cursor planes at 0,
  so the pointer was under the desktop.
- `DrmCompositor::cursor_plane`: the cursor plane and where it is in
  the newest frame (rendered, queued, flipping or shown), so
  app_server's input thread can move it while the loop is held.
- Locks in one order (found by lockbud and olo-sync's tracing-mutex in
  debug builds): the popup manager's tree lock is a leaf, nothing else
  locked under it and it never under a surface's (`PopupManager`
  locked a toplevel's surface then the tree to add a popup, and the
  tree then each popup's surface to find one: a submenu closed the
  cycle, and a test session's app_server stopped there); the DRM
  surfaces' `commit_pending` takes the state then the pending lock, as
  everything else does, and `vrr_supported` reads its lock once.
- Atomic DRM surfaces acquire `state`, `used_planes`, `pending` and
  `prop_mapping` in that order wherever they need more than one.
  Upstream's `page_flip` took `state` last, so Olo's dev app_server
  panicked on its first flip after a modeset. Upstream's `clear_plane`
  and `clear_state` also took `prop_mapping` too early.
- A GPU plugged in on another seat isn't this seat's: `UdevBackend`
  passes on a device added only when its `ID_SEAT` is the backend's, as
  it already chose the GPUs it starts with (upstream offered every new
  card, and logind refused app_server the other seat's, which it logged
  as an error: found loading vkms on a seat of its own for a test).
- On startup and after a failed display test, an atomic device's
  `reset_state` skips a CRTC only if both `ACTIVE` and `MODE_ID` read
  zero. A missing value or failed read still sends both reset writes.
  Upstream names every CRTC. The contributor reports that on an M1 Pro
  running Asahi, apple-drm rejected a reset that named the idle CRTC
  after an HDMI disconnect. That ended the session on restart.
- The same reset clears `DEGAMMA_LUT`, `CTM` and `GAMMA_LUT` where a CRTC
  still holds one, idle or not. On an AYN Thor (msm) the mixers for
  external displays have no color hardware, and a monitor given a CRTC
  with a leftover gamma table was refused its mode and stayed dark.
- The damage tracker warns of a step of a frame over 4 ms: beginning
  it, an element's draw (naming the element, its place and kind), or
  finishing it (`slow frame: …`), so a slow frame says where it went.
- The GLES renderer keeps the last read-back's buffer (`GlesCleanup`'s
  spare) for the next read-back of its size, a screenshot's 33 MB at 4K,
  rather than making and freeing one each time; let go 10 s after its
  last use.
- Its doctests build in `cargo test --workspace`: it's its own
  dev-dependency with `renderer_test`, the dummy renderer they use
  (`cfg(doctest)` doesn't reach the library, rust-lang/rust#67295).
  Only test builds get it.
- The seat is version 10, and the compositor can make a held key's
  repeats (`KeyboardHandle::make_repeats`, `repeatable`, `send_repeat`;
  `SeatHandler::repeatable_key_changed`): a keyboard of that version is
  told a repeat rate of 0 and sent key events in the "repeated" state;
  what would repeat is kept where every key reaches a client
  (`KeyboardTarget for WlSurface`). app_server's `key_repeat.rs` is the
  timer (HACKING, "Key repeat").
- If a seat has lost its pointer, `wp_cursor_shape_manager_v1.get_pointer`
  returns an inert device. The client can still destroy it. A replacement
  pointer on that seat gets its own shape device.
- A popup's pointer grab, replaced, ends the keyboard's grab only once
  the popups have gone (`PopupPointerGrab::unset`). Upstream ends it
  whenever the keyboard's grab has the replaced grab's serial, which a
  nested popup opened without a press has (a submenu opened by the
  pointer resting on its item asks with its menu's serial): the
  keyboard went back to the window under the menus, and keys to it
  (HACKING, "Menus"; `tools/dev/menu-keys-check`).
- The text-input that is turned on keeps what its client last
  committed: its content type, its cursor rectangle and the text round
  its caret (`TextInputHandle::active_state`, `ActiveTextInput`).
  Upstream passes these to an input method and keeps none of them, so
  a compositor acting as the input method itself
  (`set_compositor_input_method`) couldn't tell a password field from
  another, nor say where the caret is. app_server's `accents.rs` reads
  them (HACKING, "Accents for a held letter"). What it keeps starts
  again at each enable and after `leave`, a field turned off keeps
  nothing, and the text round the caret of a password, a PIN or a
  field hinted sensitive or hidden is never kept.
- A text-input is entered while an input method serves its client:
  one bound on input-method-v2, or the compositor acting as one
  (`TextInput::served`). Its client hears `enter` and `leave` only when
  that changes, so the compositor can turn its own role on and off
  while IBus is bound without taking the field from IBus. Upstream
  enters on either and leaves on either, so a field heard `enter`
  twice, or `leave` while IBus still served it. When an input method
  binds or goes while the compositor serves, the client hears `leave`
  and `enter` (`set_input_method_bound`), so it turns its field on
  afresh for the one that serves it now. A text-input made after its
  client has the keyboard is entered at once if served
  (`add_instance`).
- When a client destroys its active text input, the seat releases it
  even if the keyboard never sent `leave`. A second input in the same
  window can take over. Closing a spare input leaves the active one
  alone. Without this, opening Notebook after Hours could turn one
  `insert_text` into separate keystrokes. One Undo then removed only
  the last word. The `accents` test covers two inputs in one window.
  `tools/dev/otalk-layouts hours notebook` checks successive clients.
- A toplevel says whether its client has an xdg-decoration object for
  it now (`ToplevelSurface::has_decoration`). A null buffer resets the
  decoration mode settled with that object, but the object stays.
  app_server sets the mode again for a window shown again only while
  the object lives (HACKING, "Window chrome").
- The decoration handler hears when a client destroys a toplevel's
  xdg-decoration object (`XdgDecorationHandler::decoration_destroyed`,
  which does nothing unless a compositor implements it). Upstream
  drops the object without a word, so a toplevel the compositor framed
  kept its frame. app_server takes the frame away at the toplevel's
  next commit, as the protocol says (HACKING, "Window chrome").
- Each xdg-decoration object a client makes hears its mode at the next
  configure. Upstream keeps whether the mode was sent for the toplevel,
  so a second object, made after the first was destroyed, never heard
  it while the mode stayed the same. `get_toplevel_decoration` clears
  the toplevel's flag (`initial_decoration_configure_sent`).
- A drag-and-drop refused because its press is over is cancelled
  (`wl_data_source.cancelled`). Upstream says nothing. An Olo app busy
  drawing during a quick drag asks for it after the button is up, and
  took its drag as still going on: nothing could be dragged out of that
  app until it was started again.
- `ImageCopyCaptureState::cleanup` forgets a capture session once its
  client has destroyed it and none of its frames is still to come
  (`SessionRef::has_ended`). Upstream forgets every session that has
  stopped or been destroyed. A frame asked for just before the session's
  destroy then failed, though the protocol says that the destroy doesn't
  affect it. And a client whose shared window had closed was
  disconnected at its third frame (`DuplicateFrame`) when the compositor
  lost track of its stopped session.
- Each capture frame has a weak link to its session. Destroying the frame
  frees the slot even if app_server rejected the share before listing it.
  A viewer can request another frame before it hears `stopped`.
- The capture session made from a cursor session outlives it, so it
  still hears of a new buffer size, the cursor session stays listed for
  it, and the handler hears when it is destroyed
  (`cursor_session_destroyed`). The cursor session refers to it weakly.
  Upstream's strong reference was a cycle that kept both for good.
  Asking for it twice is a `duplicate_session` error. Upstream returned
  without setting up the new object, which made wayland-server panic.
- A capture frame made before its session stopped and captured after it
  hears that the session stopped, also if the client had destroyed the
  session by then. Upstream never answered it. A frame made after hears
  the same, where upstream blamed its buffer.
- `XdgForeignState::export` gives the compositor a handle for a toplevel
  whose client exported nothing, and `revoke` ends it. app_server hands
  one to the program that asks about keyboard capture, so the question
  opens over the window it is about (HACKING, "Keyboard capture").
- `ExportMem::copy_framebuffer_to_shm` reads part of a framebuffer
  straight into a client's shared-memory buffer, where upstream only
  reads into a buffer of the driver's. The software GLES renderer does it
  for an offscreen texture, if the pool is ordinary shared memory sealed
  against shrinking (`Pool::sealed_len`). Everything else answers false,
  and the caller copies the rows (HACKING, "Capture").
- `OutputDamageTracker::shows_picture` says whether what one tracker last
  drew is the picture another describes: the same visible elements, with
  the same commits, placement and opacity, at the same size and scale,
  over the same background. An element that reads what is behind it never
  matches. app_server asks before it reads a headless screen share from
  the display's texture (HACKING, "Capture"). If `damage_output` finds
  damage, `shows_picture` answers false until that tracker has drawn
  again, and it then draws the whole picture.
- A commit that changes a surface's colors (`SurfaceColor`) damages its
  whole buffer, also when it attaches none. Before, the display and its
  shares kept the old colors until the program next drew. The surface's
  render element takes its colors from `RendererSurfaceState`, which
  also keeps the damage.
- `Space::element_under_within` finds the element under a point as
  `element_under` does, after growing each element's bounding box by a
  margin. app_server uses it so a window's edge can be taken a little
  outside its frame (HACKING, "Resizing by a window's edge"). Growing
  the box itself would also have changed the outputs the window is on.
