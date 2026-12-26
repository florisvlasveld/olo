# Patched dependencies

Crates here replace their crates.io release through `[patch.crates-io]`
in the workspace `Cargo.toml`. Drop each one once upstream has the fix.

- **rav1d 1.1.0** (BSD-2-Clause), the AV1 decoder. We started with the
  crates.io package matching the original `Cargo.lock` checksum and left
  out its CI files and `rust-toolchain.toml`. The package omits
  `src/arm/asm-offsets.h`, which the arm64 assembly needs when `asm` is
  enabled (memorysafety/rav1d#1449). We added the header from the same
  commit as the package (782dab21, tag `v1.1.0`). Upstream fixed the
  omission in memorysafety/rav1d#1509 (merged 2026-10-27).

  On x86 and x86_64, parallel `nasm-rs` jobs can return objects in
  different orders. We sort the paths in `build.rs` before archiving
  so the job count doesn't change the bytes of `librav1dasm.a`. Drop
  this copy once a release includes the header and fixes the order.
- **blocking 1.7.0** (Apache-2.0 OR MIT): an idle pool thread stopped
  only when there were more threads than the limit, and the limit is
  set to 500 when the first thread starts, so an idle thread never
  stopped: each woke every half second for good, in every program that
  had once read a file or socket through it (zbus for UDisks, smol):
  DriveSetup idled at 4 wakeups a second from two of them. The
  patch (`Executor::main_loop` in `src/lib.rs`) stops a thread that is
  over the limit *or* has had nothing to do for half a second, as its
  comment says it should.
- **russh 0.65.1** (Apache-2.0), the SSH client Rex reaches hosts
  with: its client asks its handler what a channel's window should be
  next (`client::Handler::adjust_window`) and then tops the channel up
  to the configuration's window all the same, so the answer changed
  nothing (its server side uses the answer). The window is how much a
  host may send before it is told to go on, and on a narrow link what
  it has been let send holds up everything else on the connection:
  beside a flood at 300,000 bytes a second a small request waited 6.2
  s behind russh's 2 MiB, and waits 0.1 to 0.3 s behind a window that
  follows the link (HACKING, Rex, "A flood that doesn't hold the
  link"). The patch (`src/client/encrypted.rs`, two places marked
  "Olo:"): the top-up goes to the window the handler last asked for.
  Its tests, benches and examples are left out, and its manifest's
  entries for them; one lint is allowed there (a variable unused
  without the crate's `rsa` feature, which a crate of the registry
  doesn't say). Drop it once upstream's client uses the handler's
  answer.
  A second patch (`src/client/session.rs`, `src/client/encrypted.rs`,
  `src/client/mod.rs`, `src/session.rs`, `src/channels/mod.rs`,
  `src/channels/channel_ref.rs`, `src/channels/io/mod.rs`,
  `src/channels/io/tx.rs`, each marked "Olo:", 2026-11-27):
  - Client-initiated `Session::close`, deferred `pending_close` flushes
    (`CHANNEL_WINDOW_ADJUST` and `kex_done` rekey flush), and peer-echoed
    `CHANNEL_CLOSE` all remove `Session.channels` alongside `enc.channels`
    so closed channels never leak `ChannelRef`s.
  - On peer `CHANNEL_CLOSE`, `Encrypted::close_on_peer_close` discards
    unsendable pending outbound data and replies `CHANNEL_CLOSE` at once
    so a closed window-blocked channel cannot stall sibling channels via
    `has_any_pending_data()`.
  - `Encrypted::closing_channels` reserves locally closed channel IDs
    until the peer's echoed `CHANNEL_CLOSE` arrives (bounded at 65,536)
    so a late echo cannot close a reused ID across 32-bit wraparound.
  - Cancelling `channel_open_*` closes the channel across both boundaries:
    when `ChannelMsg::Open` fails to send (receiver dropped before
    confirmation) and via `UnclaimedOpenGuard` inside
    `wait_channel_confirmation` (confirmation already queued before
    cancellation, sending `Close` synchronously on `priority_sender`).
  - `ChannelRef::drop` and peer `CHANNEL_CLOSE` mark `WindowSizeRef` closed
    and wake all credit waiters (`notify_waiters`), so `ChannelTx` and
    `reserve_writable_chunk` fail blocked or later writes with
    `BrokenPipe` / `SendError` on peer `CLOSE` or disconnect even when
    nobody polls `ChannelReadHalf` (keeping peer `EOF` alone writable).
    Peer `CHANNEL_CLOSE` delivers `ChannelMsg::Close` non-blockingly via
    `try_send` with a `peer_closed` fallback read by `ChannelReadHalf::wait`
    after buffered messages drain, and `CHANNEL_WINDOW_ADJUST` leaves
    headroom (`capacity() > 8`) so write-before-read uploads cannot fill
    the channel queue and deadlock `Eof`/`ExitStatus`/`Close`.
  - `ChannelCloseOnDrop` sends `Close` synchronously via FIFO `try_send`
    with unbounded `priority_sender` fallback instead of ambient
    `tokio::spawn` (preventing panics when dropped on a plain OS thread).
  - `CHANNEL_OPEN_FAILURE` no longer pushes an unread duplicate
    `Reply::ChannelOpenFailure` onto `Handle::receiver`.
  - Adds `Handle::open_channel_count` and hidden test helpers so tests
    verify zero leaked channels, replies, and wraparound collisions.
  The host key patch lives in `src/keys/known_hosts.rs` and
  `src/keys/mod.rs`. The `Olo:` comments mark unsupported key handling.
  A line for an unsupported type, such as `ssh-mldsa44-ed25519`, is
  skipped only when its type column and blob name the type the parser
  rejected. A matching key record with a missing blob or a key parsing
  error fails the check. A missing file gives an empty set of pins.
  Other open errors and all read errors stop verification. Both opens
  use `O_NONBLOCK` on Unix and require a regular file on the descriptor
  before reading or appending.

  An `@revoked` record takes precedence over an ordinary pin and can
  match the presented key or the signer of a host certificate. A
  revoked certificate record supplies its public key after decoding
  with the same nesting limit used for certificates received over
  SSH. The local OpenSSH certificate loader checks that limit before
  decoding the certificate. A hashed name matches the lowercased host,
  as OpenSSH writes it, and the host as typed, including bracketed names
  with a port.
  Rex and Armada skip `@cert-authority` records when looking for
  ordinary pins. Changed and revoked errors carry the physical line
  number, including comments and blank lines.
  [OpenSSH host file format](https://man.openbsd.org/sshd#SSH_KNOWN_HOSTS_FILE_FORMAT)

  To replace this patch, upstream needs equivalent certificate-aware
  revocation and error results for callers, plus the same file and
  parsing behavior. The russh, Rex, and Armada tests cover those cases.
  A third patch (2026-12-22) moves russh to the stable releases of
  the key crates that russh 0.66.2 uses: `ssh-key` 0.7.1,
  `ssh-encoding` 0.4.2, `rsa` 0.10.0, `pkcs1` 0.8.0 and
  `russh-cryptovec` 0.66.2. Passwords, `ssh-sign` and Doctor were held
  on `ssh-key` 0.7.0-rc.11 and `rsa` 0.10.0-rc.19 to match russh, and
  `ironrdp-server` needs `rsa` 0.10.0 (through `picky`). The patch
  ports only what `ssh-encoding` 0.4 changed, as 0.66.2 did:
  - Every `Decode` reads from a `Decoder`, so each packet's slice is
    wrapped once (`Decoder::new`). The server takes the signed part of
    a public key request from what its decoder has left
    (`remaining_len`), where it subtracted pointers before.
  - The client no longer re-encodes ECDSA signatures whose scalars
    carry leading zeros (Huawei VRP sends them). The new decoder
    accepts them, as OpenSSH does, and a test decodes one.
  - `ssh-key` 0.7 refuses a certificate whose CA key is itself a
    certificate (draft-ietf-sshm-cert §2.1.1), as OpenSSH does, and
    the nesting test now expects that.
  The rest of 0.66 is left out, its own fixes too: host keys and
  signatures checked against the negotiated algorithm, certificates
  checked for host or user type, the RSA hash in a certificate
  request, a cipher chosen for each direction. Moving to 0.66 would
  bring those in, with the three patches carried over. Cargo resolves
  no dev-dependencies for a crate outside the workspace, so russh's
  unit tests run from a copy of this folder with the workspace's
  `Cargo.lock` beside it: `cargo test` there (227 pass), and with
  `--no-default-features --features aws-lc-rs,flate2`, the features
  Olo builds (211 pass). The doctest of `load_public_key` reads a key
  file the package leaves out.
- **hayro 0.8.0** (Apache-2.0 OR MIT), the PDF renderer (Viewer, Quick
  Look, thumbnails): a picture drawn smaller than it is came out with a
  column and a row of it missing somewhere across, and softer than other
  viewers make it. It was resized to its size on the device rounded up
  to whole pixels (Hermite), and that was drawn through the last
  fraction of the scale with nearest-pixel sampling: at 2200.3 pixels
  across, resized to 2201 and squeezed. A page that is one 3840 × 2160
  picture (slides exported as pictures: Ben's, 2026-11-16) showed a
  break through its text. The patch (`src/exact.rs`, and
  `draw_image_exact` and the lines marked "Olo:" in `src/image.rs`): an
  upright picture drawn smaller is resampled once, with a three-lobed
  Lanczos filter, onto the very device pixels it covers, and drawn there
  a pixel to a pixel (its rows shared among up to eight threads: a full
  page takes 34 ms, as the published path did; 181 ms on one). Measured
  against an exact Lanczos resampling of the same picture: 57.5 dB
  (24 to 40 dB as published), as sharp as it (edge energy 14.42 against
  14.46; 12.97 as published). And a picture (not a stencil) drawn larger
  by less than four times is smoothed whether or not it asks to be, as
  other viewers do. 0.9.0 has the same code. Its tests:
  `CARGO_TARGET_DIR=/var/tmp/… cargo test --manifest-path
  vendor/hayro/Cargo.toml exact` (the crate isn't a member of the
  workspace), and Viewer's `a_picture_shown_smaller_keeps_every_column_
  and_its_detail`, which goes through the whole renderer and fails on
  the published one. The crate's example is left out. Drop it once
  upstream resamples exactly.
- **velato 0.12.0** (Apache-2.0 OR MIT): it read 11 of Telegram
  Desktop's 52 animated stickers. 24 hit `todo!()` (a transform with no
  rotation, or a split one), 17 a position it required; and a frame
  landing on a property's last keyframe weighed it 0/0, NaN for every
  point after (each such path cost vello_cpu milliseconds, drawing
  nothing). The patch (`src/import/converters.rs`, `src/schema/helpers/
  transform.rs`, `src/runtime/model/value.rs`, each marked "Olo:"):
  no rotation is none, a split one its z, a missing position the origin,
  Add and Hard Mix blending drawn (Plus, Normal) rather than
  `unimplemented!()`, and a keyframe span of nothing weighs 0. All 52
  read and draw (olo-images' `lottie`). Drop it once upstream reads them.
- **matroska-demuxer 0.8.1** (Zlib OR MIT OR Apache-2.0): seeking with
  cue points that carry a CueRelativePosition (as ffmpeg writes in WebM)
  read the position against the file's first cluster instead of the cue's
  own, so a seek past the first cluster landed in the wrong place and the
  Viewer showed no picture. The patch (`seek_broad_phase` in `src/lib.rs`)
  uses the cue's cluster. Its tests (and their 1 MB of sample files) are
  left out. It also skipped each block's additions, and with them WebM's
  alpha (a second VP8 or VP9 stream, BlockAddID 1): `next_frame` now
  goes into BlockAdditions and BlockMore and keeps that BlockAdditional
  as `Frame::additional` (Telegram's video stickers, olo-images' `webm`).
- **mp4 0.14.0** (MIT): a video's sample entry (`avc1`, `hev1`,
  `vp09`) was read as if its configuration box came first, so an H.264
  MP4 whose `avc1` has its `pasp` or `colr` before its `avcC`, as many
  encoders write it, wouldn't open at all ("avcc not found": Chromium's
  bear-1280x720.mp4 among them), and `vp09` took whatever came first for
  its `vpcC`. The patch (`find_child` in `src/mp4box/mod.rs`, used by
  `avc1.rs`, `hev1.rs` and `vp09.rs`, marked "Olo:") looks through the
  entry's boxes for it. Its sample-file doc example fails as published
  (the file isn't in the crate).
  In `src/track.rs`, `read_sample` returns the timing error when a
  readable packet has no `stts` entry. For fragmented files,
  `src/mp4box/mvex.rs` keeps every `trex` and writes them back in an
  `mvex` box. The writer used to label that box `mdia`. In `src/reader.rs`,
  each track gets its default duration, flags and sample description by ID.
  The reader records the start of each `moof` and the byte range of
  each `mdat` payload.
  `src/track.rs` uses the packet duration from `trun`, then the
  fragment default from `tfhd`, then the track default. Sample reads
  and Trim use the same duration runs and count ticks in 64 bits.
  The reader checks each packet's address against its `mdat`, including
  the signed run offset and the sizes of earlier packets. It reads sync
  flags and composition offsets from the fragment. It requires explicit
  packet sizes in `trun` and rejects ambiguous base addresses and tracks
  with both initial samples and fragments. In `src/mp4box/traf.rs` it
  rejects a second `trun` in a `traf` to avoid losing the first run.
- **taffy 0.9.0** (MIT): layout for a tree kept from one layout to the
  next went wrong when part of it was laid out again (a tree built anew
  for every frame never meets it; olo-interface keeps its tree). Two
  faults, both in how a node's results are kept
  (`src/tree/cache.rs`, `src/tree/taffy_tree.rs`, each marked "Olo:"):
  - A node's results were told apart by its known size and the space it
    had, not by its parent's size, which its percentages are of. A
    `height: 100%` child laid out once while its parent was only being
    measured (no height to be a part of: none) was handed that layout
    back when the parent had its height: Rescue's terminal, filling the
    pane over its list of processes, had no height once the list's rows
    changed. The patch keys every kept result by what it was worked out
    in too (`CacheContext`: the parent's size, whether the node's own
    style's size counted, whether its margins may collapse), as later
    releases do.
  - Working out a container's size lays some of its children out as it
    goes, for that pass's sizes (a block's in-flow children; a flex or
    grid container's baseline-aligned ones), and the final layout then
    puts them right. But when only the measuring had new inputs, the
    final one came from the cache and the children stayed as the
    measuring left them: a text view in a 90-point box had no width
    once its window was made shorter. The patch
    (`TaffyView::compute_child_layout`, `Cache::forget_final_layout`)
    drops a node's kept final layout when measuring it placed a child,
    and tells what holds it, on up, that something under it is out of
    place, so each final layout on the way is done again; nothing else
    is worked out twice (dropping it on every measuring pass cost a
    list a steady 13% a frame; this, nothing measurable).
  olo-interface's `a_kept_tree_lays_out_again_as_a_new_one_would` and
  `what_fills_a_pane_keeps_its_size_when_a_neighbour_changes` fail
  without them. Its examples are left out. Later releases (0.15) key
  the cache much as the first does (their code read, not tried); drop
  the patch when olo-interface moves to one and both tests still pass.
  A third (`src/compute/flexbox.rs`, `determine_container_main_size`,
  marked "Olo:"), found 2026-11-24 by a second investigator: working out
  a flex container's size from its items, an item whose contribution is
  under its flex basis (a negative margin on one that doesn't shrink)
  had its fraction divided by `max(1, flex_shrink × basis)` and
  multiplied back by `max(1, flex_shrink) × basis`, so its 2 points of
  negative margin came out as 30 off its container (a 15-point line):
  Passwords' editor laid the form's next row over a field's buttons. The
  spec multiplies by the factor it divided by; the patch does. Only an
  item that shrinks less than fully, or whose basis times its shrink is
  under 1, is laid out differently (otherwise the two agree).
  olo-interface's `a_negative_margin_takes_off_what_it_says` fails
  without it (the column 45 points tall, not 73).
  A fourth (`src/compute/flexbox.rs`, `determine_flex_base_size` and
  `determine_container_main_size`, marked "Olo:"), found 2026-11-25 by
  a second investigator: when measuring a flex item's intrinsic main
  size (height in a column), a definite cross size (`w_full()` +
  `max_w(...)`) was passed into `measure_child_size` unclamped by
  `min_size`/`max_size`, so wrapped prose was measured at the parent's
  full width (2–4× too short) and then wrapped to `max_w` during final
  layout, overflowing its parent and disabling Rex's transcript
  scrollbar on wide windows. The patch clamps a definite cross size by
  `min_size`/`max_size` (floored by cross padding+border, matching
  `determine_hypothetical_cross_size`). olo-interface's
  `a_clamped_cross_size_measures_wrapped_height_at_its_max_width` fails
  without it.
  A fifth (`src/compute/block.rs`, `determine_content_based_container_width`,
  marked "Olo:"), found 2026-12-09 in Armada's pins: a block container
  sized by what it holds (a flex item of no set width, say) counted a
  child of a set width without that child's side margins, though one
  sized by its content had them counted. The child, set in by its start
  margin, stood past the container's end by it: the kit's default
  button keeps its ring's room as its margins (`DEFAULT_RING`), and in a
  pin's row it stood 3 points past the field over it, its ring 6. The
  patch counts the margins for both, as CSS's max-content contribution
  does. Only a block whose in-flow child has a set width and side
  margins is laid out differently: it is now as wide as that child's
  margin box. olo-interface's
  `a_set_width_takes_its_margins_in_what_holds_it` fails without it.
- **brush-interactive 0.4.0** (MIT): brush's line editor gives no way in
  for its hints or for the lines entered. The patch adds `src/hooks.rs`
  (`set_hooks`: a program's own hinter, given the shell's folder and last
  status, each line as it's entered, and each prompt as it shows) and
  uses them in `src/reedline/input_backend.rs`; for Olo's model's
  suggestions in `apps/brush` (HACKING, "brush's suggestions"), and for
  olo-brush's process to go where the shell is at each prompt (brush
  keeps its folder for what it runs, not as its own process's, so
  `/proc/PID/cwd` said where it started). Drop it if upstream takes
  hooks like these (and changes its own folder on `cd`).
- **xkbcommon 0.8.0** (MIT), the keyboard library's bindings
  (olo-interface, app_server): the crate links libxkbcommon, so every
  kit program needed it installed before `main` ran. Olo's Installer
  stopped there on a minimal Arch with exit status 127 ("libxkbcommon.so.0:
  cannot open shared object file"), even for `--check` and `--console`,
  before it could install the package. The patch (`src/lib.rs`'s `dl!`,
  used by `src/xkb/ffi.rs`) gives each function a body that calls
  through a table of the library's symbols, opened with `dlopen` the
  first time one is called. The lookup is the crate's own: the
  handle kept open for good, each name a C string, each symbol taken as
  its function's type. Where the library or a function of it is
  missing, the table isn't made and nothing panics: `xkbcommon::loaded()`
  says why (the kit logs it at the first keymap and goes on without
  one), and each function gives what the C function gives when it fails. The two variadic functions
  (`xkb_state_mod_names_are_active`, `xkb_state_mod_index_are_active`)
  are left out, since a stable Rust function can't forward varargs and
  no wrapper or Olo code calls them. The X11 module, its example and its
  dev-dependencies are left out too.
- **pulseaudio 0.3.2** (MIT). The recorder and player in
  `crates/system/src/recording.rs` use its client. Dropping the last
  handle left an idle client's thread and socket open until the server
  sent something. The thread then reported a normal close as an error.
  The fix proposed in colinmarc/pulseaudio-rs#21 wakes the thread after
  the last command sender drops and lets it exit quietly. Losing the
  server still counts as an error.
  Our `pulseaudio::olo_idle` trace tells the test in
  `crates/fakesound/tests/closing.rs` when it can drop the client
  without a pending request waking the thread. The test checks both
  ends of a socket pair. A record stream's sink also hears when the
  server moves the stream to another source (`RecordSink::moved`) or
  ends it (`RecordSink::killed`), in order with its data; upstream
  logged both and dropped them. It hears when the connection ends under
  an open stream too (`RecordSink::disconnected`, from the reactor's
  thread as it stops with an error); upstream said nothing to the
  stream. A fixed input also stops on an unreadable command
  (`RecordSink::uncertain`), since it could have changed the source.
  `RecordStream::source_name` gives the
  source the server's reply says it opened. Camera keeps a video's
  microphone fixed with them (`olo_system::recording::Capture::
  start_fixed`), tested in `crates/fakesound/tests/fixed_source.rs`.
  All changes in `src/client/reactor.rs`, `record_sink.rs` and
  `record_stream.rs` are marked “Olo:”. We left out the examples, their
  audio sample, the dev-dependencies, the crate's lockfile and original
  manifest, `.cargo_vcs_info.json`, `.gitignore`, the workflow and
  editor settings. Drop this copy once a release includes these
  changes.
- **nvenc-sys/** (MIT): NVIDIA's NVENC API (nvEncodeAPI.h, Video Codec
  SDK 12) as declarations only: nvidia-video-codec-sdk 0.4.0's bindgen
  output (types, the function table, GUIDs, structure versions) with
  its `extern` block and build script left out, so nothing links
  libnvidia-encode and Olo builds and starts without NVIDIA's driver.
  olo-video's `nvenc` opens the library at run time and calls it through
  its function table.
- **va-sys/** (MIT): libva 2.24's declarations (va.h, va_drm.h,
  va_drmcommon.h, va_enc_av1.h) for what olo-video's VA-API AV1 encoder
  uses, from bindgen, types only (how: its README): nothing links libva;
  olo-video's `vaapi` opens libva.so.2 and libva-drm.so.2 at run time.
- **bebook/**: the Be Book as Markdown, for reference (see its README).

# Vendored libraries

Owned here outright (path dependencies), not tracking a release.

- **deep_filter/** (MIT OR Apache-2.0): DeepFilterNet's libDF
  (github.com/Rikorose/DeepFilterNet at d375b2d), the noise suppression in
  `crates/voice`: spectral transforms, the tract runtime, and the
  DeepFilterNet3 model (`models/`, 8 MB, in LFS). Olo's changes:
  - tract 0.23.9, pinned exactly (`=`): 0.21.10 to 0.21.19 build and run
    but the model's output is wrong (noise passes, or speech is muted); 0.22
    and 0.23 are right and faster. The 0.23 port: `TypedSimpleState`,
    `to_plain_array_view*`, `try_as_plain_ram`, `with_outputs_by_name`;
    ndarray 0.17 to match.
  - The encoder's input buffers are owned tensors (copied into a `TValue`
    each frame), not written through a shared `Arc` behind tract's back.
  - `process_with_gains`: per-frequency gains on the input spectrum right
    after analysis (residual echo suppression; see `crates/voice`).
  - No silence skip: upstream output zeros after five frames under -70
    dBFS without feeding the STFT or the look-ahead, so the frames after
    each pause came out of stale buffers, cutting word onsets.
  - The low-latency model is left out (measured: when another voice was
    heard first, even 40 dB quieter, it turns the next one down 5 dB).
  - Trimmed to inference: no dataset, capi, wasm, binaries.
- **sonora/** (BSD-3-Clause): a pure-Rust port of WebRTC's audio
  processing (github.com/dignifiedquire/sonora at 373f1d7), for AGC2's
  level normalization in `crates/voice` (its AEC3 was measured and not
  used: linear below 8 kHz only, ~10 s to converge on speech, 9 ms of
  delay, and its suppressor chops the near voice in double talk). Olo's
  changes:
  - AGC2's adaptive digital gain may go below 0 dB
    (`AdaptiveDigital::max_attenuation_db`, default 0 as WebRTC): WebRTC
    only ever raises the level, leaving loud talkers to the analog input
    volume, which Olo doesn't touch.
  - Manifests trimmed (no examples, benches, dev-dependencies).
- **rust_h265 0.4.1** (MIT OR Apache-2.0): its SPS parser skips the
  VUI's colour description, and many HEVC files say they're HDR10 (PQ in
  BT.2020) only there: Chromium's `bear-1280x720-hevc-10bit-hdr10.mp4`
  has no `colr` box. The patch (`src/sps.rs`: `StreamColour`, kept as the
  VUI is read; `src/lib.rs`: `stream_colour`, for an SPS NAL unit) keeps
  it, for Olo's HDR video (`olo_images::hevc`). Its tests, benches and
  examples are left out. Drop it if upstream reads the VUI.
- **ghostty-vt/** (MIT; Ghostty `6d244209978e599277904ff3ced7b8a2ebcc528d`):
  prebuilt static C ABI library (`lib/x86_64-linux-gnu/libghostty-vt.a`,
  tracked in Git LFS) and headers (`include/ghostty/vt/...`) used by
  `crates/rex-vt` (`olo-rex-vt`) for `apps/rex` (`olo-rex`). Gives
  lossless `GHOSTSNP` binary snapshot decoding, Kitty graphics, reflow,
  selection, search, and OSC 133/7501 parity with the Rex server. Rebuild
  from Ghostty source with `tools/build-ghostty-vt.sh`.

# From GPUI

**GPUI is gone for good.** Never add it back, as a dependency or as
code, and never measure Olo against it (Ben, 2026-11-16: "GPUI is gone,
never add it back, don't compare to it anymore"). What follows is where
some of Olo's code came from, kept for its licence.

Olo's apps were once drawn with GPUI (Zed Industries' UI framework,
GPUI 0.2.2 from crates.io, Apache-2.0), as Olo had changed it. They are
on Olo's own kits now (`crates/interface`, `crates/kit`: docs/HACKING.md
and the Olo Book), and GPUI, the kit built on it and the helper crates
it was published with are gone. Some of Olo's code began as that code
and carries its licence:

- the lower half of the Interface Kit (its Wayland client, text system,
  scene and renderer): `crates/interface/LICENSE-APACHE`;
- what Olo kept of the helper crates, folded into the kit on
  2026-11-16: `crates/interface/src/refineable.rs` (a style laid over
  another, from gpui_refineable), `arc_cow.rs` (`SharedString`'s, from
  gpui_util), and `crates/interface-macros` (the `Styled` helpers'
  generator, from gpui-macros, and `#[derive(Refineable)]`, from
  gpui_derive_refineable: `crates/interface-macros/LICENSE-APACHE`).
  The rest of them (the hash maps' aliases, Zed's `util` helpers) gave
  way to `rustc_hash` and a `log_err` of the kit's own.

# Blade

- **blade-graphics 0.7.1** (MIT; Dzmitry Malyshau and the Blade
  contributors, https://github.com/kvark/blade): the GPU layer the
  Interface Kit draws with (Vulkan here). It replaces the crates.io
  release for the whole workspace (`[patch.crates-io]`). A fullscreen
  switch can invalidate a Vulkan swapchain without changing the window
  size. The local patch reports acquire and present outcomes separately,
  retires the old chain even if replacement fails, and locks the queue
  during the idle wait. Metal and GLES report no Vulkan swapchain
  status and fall back to sRGB for HDR10 requests.
  The Interface Kit retries a missed repaint and
  waits for new damage after a successful suboptimal frame. Check with
  `jato test -p olo-interface --lib recovery::tests` and a fullscreen
  transition with a static window. Drop this patch when upstream reports
  those outcomes and handles failed replacement and teardown safely.
- **blade-util 0.3.0** (MIT, same authors): its buffer belt (per-frame
  GPU buffers): chunks are made a power of two in size, so a frame that
  grows reuses them rather than making a new one every frame (none is
  ever freed).
