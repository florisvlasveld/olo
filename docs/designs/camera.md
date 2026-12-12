# Camera: an app for photos and videos (not built)

**Not built.** Olo reads cameras, but it has no app for using one. This
draft plans Camera: a window that shows the camera's picture, takes
photos and records videos. It is planned as three pull requests from an
outside contributor (under "Stages"). The first fixes the camera on
Apple silicon Macs, which also mends the screen recording's camera
bubble there. The open questions at the end are for Ben to settle on
the first pull request, before the app is built.

## What Olo has now

- `crates/camera` (`olo-camera`) reads a V4L2 camera in process and
  gives BGRA frames. It lists cameras from sysfs without opening them,
  prefers MJPEG (decoded by zune-jpeg) and takes YUYV otherwise, and
  passes over an infrared camera, which sends grey only. With
  `OLO_CAMERA_FAKE=1` it lists a stand-in first ("Test Camera", a moving
  pattern at 30 frames a second), so tests and test desktops never open
  a real camera.
- Screenshot's camera bubble (`olo-screenshot --camera-bubble`, Record…
  ▸ Show Camera) is the only program that uses `olo-camera`. It shows
  the camera's middle square in a mirrored circle while the screen is
  recorded.
- Face unlock (`olo-face`, `olo-faced`, `pam_olo_face`; Preferences ▸
  Security ▸ Sign In) reads the infrared camera with V4L2 code of its
  own. It never shows a picture.
- The Access portal (`apps/portal`) asks the person when a sandboxed
  app wants the camera.

## The camera on Apple silicon

Checked on an M1 Pro MacBook Pro (14-inch, 2021) running Fedora Asahi
Remix, 2026-12-12, by asking each node for its capabilities and formats
(no stream started):

| Node | Driver | What it is | Formats |
|---|---|---|---|
| `video0` | `apple-msr` | A memory-to-memory converter (`V4L2_CAP_VIDEO_M2M_MPLANE`), not a camera | Multi-planar only: NV12, NV16, NV24, P010 and others, RGBA and BGRA |
| `video1` | `apple-isp` | "FaceTime HD Camera" (`V4L2_CAP_VIDEO_CAPTURE`) | NV12 only, in 11 sizes: 1920 × 1080, 1280 × 960, 1280 × 720, 640 × 480, their portrait turns, 1760 × 1328 and its turn, and 1152 × 1152 |

`olo-camera` gets both wrong. `cameras()` keeps every device's first
node, so it lists `apple-msr` as a camera. `open(None, …)` then tries
`apple-msr`, which offers no single-planar capture formats, and the
FaceTime camera, which sends NV12, and refuses both. It names cameras
from sysfs, where both have only their driver's name, so the FaceTime
camera is listed as `apple-isp`. The device gives "FaceTime HD Camera"
only when asked for its capabilities (`VIDIOC_QUERYCAP`). The
recording's camera bubble can't start on these Macs:
`olo-screenshot --camera-bubble` says "apple-isp: it sends neither
MJPEG nor YUYV (an infrared camera?)" and quits.

## How BeOS did it, and what is kept

BeOS read cameras through the Media Kit. A capture card's driver was a
Media Kit add-on whose node produced video buffers, and the person chose
one node as the preferred video input in the Media preferences. A
program asked for that node (`BMediaRoster::GetVideoInput`) and
connected it to its own consumer. Be's sample code included CodyCam, a
window that showed the camera and saved a frame every few seconds,
which it could send to a web server by FTP.

Olo keeps the preferred video input. The camera chosen in Camera is the
one other programs use unless they ask for another, the recording's
bubble included, and it is remembered by a key that survives unplugging
("Several cameras", below). Olo does not bring back nodes and add-ons: programs
read cameras in process through `olo-camera`, the same way Olo reads
sound.

Photo Booth on macOS and Snapshot on GNOME both fill the window with
the preview and put one shutter button under it, with a choice between
photo and video and a timer. Both show captures beside the shutter
(Photo Booth a strip of them, Snapshot the last one), and a click opens
one. Camera does the same, without Photo Booth's effects and backdrops.

## What Camera does

Camera is `apps/camera`: package `olo-camera-app`, program
`olo-camera`, app id `olo.camera`. The pairing matches Calendar
(`olo-calendar-app` and `olo-calendar`).

### The window

- The preview fills the window above a bar of controls. The picture
  keeps its shape, centred, with a dark fill around it that stays the
  same in light, dark and night modes, so the picture's colours look the
  same in each. The preview is mirrored, as the bubble is, so moving left
  moves the picture left. Photos and videos are saved as the camera
  sees, not mirrored. Camera ▸ Mirror Preview turns the mirroring off.
- The bar has the last photo or video as a thumbnail on the left
  (clicking it opens the file in Viewer), the shutter in the middle with
  a Photo and Video `SegmentedControl` beside it, and the timer (Off,
  3 Seconds, 10 Seconds) as a `MenuField` on the right. With more than
  one camera connected, a second `MenuField` beside the timer chooses
  the camera.
- Space or Return takes a photo, or starts and stops a recording. The
  File menu has Take Photo and Start Recording with their keys.
- With a timer, the count (3, 2, 1) is drawn large over the preview, a
  second a number. When a photo is taken, the preview flashes white.
- While Camera records, the shutter becomes a stop button, and a red dot
  with the time recorded sits at the top of the preview.

### Menus

- **File:** Take Photo, Start Recording (Stop Recording while it
  records), Open Pictures Folder, Open Videos Folder, Close, Quit.
- **Edit:** Copy, which copies the last photo.
- **Camera:** each connected camera by name (one chosen), Next Camera
  with a key that moves to the next one, Photo and Video, Timer ▸ Off,
  3 Seconds, 10 Seconds, and Mirror Preview.

Every choice is in a menu or the bar, so Camera needs no Preferences
pane. It remembers the camera, the mode and the timer through `store`,
and the mirroring for each camera.

### Files

- Photos are JPEGs in the Pictures folder (`olo_xdg::user_dir("PICTURES")`),
  named `Photo 2026-12-12 at 14.03.22.jpg`.
- Videos are MP4s in the Videos folder, named
  `Video 2026-12-12 at 14.03.22.mp4`: H.264 from `olo_video` (OpenH264
  on the processor) with the microphone in AAC. The microphone is
  recorded with the screen recorder's sound code (`apps/screenshot/src/sound.rs`),
  which moves into a crate both programs use.
- Screenshot names its recordings `Screen Recording 2026-12-12 at
  14.03.22.mp4`, and Camera names its files the same way.

### When the camera is on

The camera streams only while Camera's window is open and shown, so its
light is on only then. Closing the window stops the stream and turns
the light off. A minimized window, or one on a workspace that isn't
shown, stops the stream too, and the preview starts again when the
window comes back. The kit can't tell a view that yet (stage 2).

### Several cameras

A computer can have more than one camera: the built-in one, a webcam on
USB-C or in a dock, a phone in its webcam mode, an HDMI capture stick.
Each shows up as a USB video device (UVC) beside the built-in camera,
and they come and go while Camera runs.

- **Telling them apart.** A node's name (`video0`, `video2`) depends on
  the order devices were connected, so nothing is remembered by it.
  `olo-camera` gives each camera a key read from sysfs: for a USB camera
  its vendor and product ids with its serial number, or its USB port
  when it has none (two of the same model without serials differ only
  by port); for a camera in the computer, its bus and device. Keys look
  like `usb-046d-085e-A1B2C3D4`, `usb-046d-085e-port-3-1.2` and
  `platform-384000000.isp` (the MacBook's FaceTime HD Camera). The key
  stays the same when the camera is unplugged and plugged in again (into
  the same port, for a camera with no serial).
- **Names.** Each camera is listed by the name it gives when asked for
  its capabilities ("FaceTime HD Camera"), not by sysfs's name, which is
  the driver's for a platform camera (`apple-isp`). Two that give the
  same name are told apart with a number after the second
  ("HD Pro Webcam C920 (2)"), in the order of their keys, so the same
  camera keeps the same number.
- **Built in or external.** A platform camera is built in, and so is a
  USB camera whose port sysfs calls `fixed`. Every other camera is
  external. The menu lists built-in cameras first.
- **Which camera opens.** Camera opens the camera chosen last, by its
  key. On the first start, or when that camera isn't connected, it opens
  an external camera if one is connected, since someone who plugs in a
  camera usually wants to use it, and the built-in camera otherwise.
  So a closed laptop on a desk, with a monitor and a webcam, uses the
  webcam, although Olo doesn't read the lid switch.
- **Connected and removed.** Camera learns of cameras connected or
  removed from udev's `video4linux` events, without polling. A camera
  connected joins the menu and doesn't take over the preview, unless it
  is the remembered camera coming back. When the camera in use is
  removed, Camera moves to the next camera by the rule above, or shows
  "No camera".
- **Removed while recording.** When the camera is removed during a
  recording, the recording stops and the video is saved up to that
  moment. The window says "Logitech BRIO was disconnected. The video was
  saved up to then." and the thumbnail shows that video.
- **Different cameras, different sizes.** Each camera streams at its own
  sizes and formats. A USB camera usually sends large sizes at 30 frames
  a second only as MJPEG, which `olo-camera` prefers. Mirroring is kept
  per camera, since a camera pointed at a desk or away from the person
  shouldn't be mirrored.
- **One camera, one program.** A camera streams to one program at a
  time. With the recording's bubble on the webcam, Camera can still use
  the built-in camera, and the reverse.

### Problems, each in the window's middle

Each problem is drawn as Olo's empty states are: a 48 pt icon about a
third of the way down, a bold title, a line of guidance and, where
something can be done, a default button.

- **No camera.** "Olo found no camera on this computer." Camera shows
  one as soon as one is connected.
- **In use.** "Another program is using FaceTime HD Camera." Camera
  shows this when the device answers that it is busy (`EBUSY`). Try
  Again opens it again.
- **Not allowed.** "Olo isn't allowed to open FaceTime HD Camera." The
  device node's permissions refused it, and the line names the node.
- **Can't read it.** "Camera can't read the picture FaceTime HD Camera
  sends." The line names the formats the camera offers, for a camera
  that sends only H.264 or raw Bayer, which `olo-camera` doesn't read.
- **Not enough USB bandwidth.** "There isn't enough USB bandwidth for
  Logitech BRIO." Linux refuses a stream with `ENOSPC` when the cameras
  on one USB bus would need more than it carries, which happens with two
  cameras on a dock's USB 2 hub. The guidance suggests a port on the
  computer itself, and Try Again opens it again.

An infrared camera is never listed: the one face unlock uses, or the
infrared half of a USB webcam that has both.

### For agents

- The kit's agent tree has every control. The preview is an `Image`
  node named with the camera, the size it streams at and whether it is
  mirrored ("Camera: FaceTime HD Camera, 1280 × 720, mirrored").
- `olo-camera --list` prints the cameras as JSON: each one's key, name,
  node, whether it is built in, whether it is the chosen one, and the
  sizes it sends.
- `olo-camera --photo [--camera KEY] [--timer N] [--to PATH]` takes a
  photo, and `olo-camera --video --seconds N [--camera KEY] [--to PATH]`
  records a video. `--camera` takes a key or a name. Each prints JSON
  with the file's path, its size and the camera's key and name, or why
  it couldn't.
- A capture asked for on the command line opens Camera's window and
  counts down from at least 3, so the person always sees the camera turn
  on and what it sees before anything is saved. The command line can't
  take a photo with no window shown.
- In a test desktop (`tsession`), `OLO_CAMERA_FAKE=1` gives Camera the
  stand-in, so an agent's tests never open a real camera.
  `OLO_CAMERA_FAKE=N` gives N stand-ins, and a stand-in can be
  unplugged and plugged in again (stage 3), so a test can drive several
  cameras.

### Sizes and tiling

Camera opens at 640 × 520 points and keeps its size
(`WindowOptions::keep_size`). Its least size fits every tiling layout on
a 1280 × 800 screen, the horizontal third included, where the preview is
short and wide. As the window narrows, the camera field leaves the bar
for the Camera menu, then the timer, then the thumbnail goes. The
shutter and Photo and Video stay.

### Upgrades and reloads

`View::save_state` keeps the camera, the mode and the timer, and the
preview starts again after an in-place reload. A recording in progress
is finished and saved before the program re-execs, and the window comes
back showing that video as the last capture.

### Fast and light

- Nothing of Camera runs while its window is closed. It isn't resident.
- While the window is shown, the camera paces the frames (30 a second).
  Each frame is converted on the camera's worker straight to the
  preview's size in device pixels, so a frame costs what the window
  shows, not what the camera sends. Only the frame a photo keeps is
  converted at full size. The window takes the latest frame only, one
  waiting at a time, as the bubble does.
- Performance is part of this item, so the preview is measured on
  release builds (`tools/dev/cost`) at 1280 × 720 and 1920 × 1080: CPU
  while the preview runs, and the time from the camera's frame to the
  screen. Both are measured on the FaceTime camera (NV12) and on a USB
  camera (MJPEG).

### Icon and words

Camera gets an app icon drawn as `docs/ICONS.md` says, starting from
Olo's `devices/camera`, which the icon theme already gives for
`camera-web` and `camera-photo`. Every word a person reads is in every
catalog of `data/words`. HACKING.md gets a section on Camera and
`olo-camera`, and this draft is removed once Camera is built.

## Stages

Each stage is a pull request from `origin/main` with only its own
change, so each can be merged alone.

1. **`olo-camera` on Apple silicon, and several cameras (built).**
   `cameras()` keeps only nodes whose device
   capabilities include `V4L2_CAP_VIDEO_CAPTURE` and that send a colour
   format, which leaves out `apple-msr`, metadata nodes and infrared
   cameras. Asking a node for its capabilities and formats opens it for
   a moment without a stream. On the MacBook, listing takes 0.13 ms and
   the camera's light stayed off through 100 listings in 10 seconds; a
   USB camera is still to be checked. If one lights, keep the sysfs list
   and pass over such nodes when a camera is opened instead.
   `olo-camera` reads NV12 and converts it to BGRA with the colour
   encoding and range the driver reports with the format (BT.601 or
   BT.709, limited or full), and YUYV gets the same treatment. The
   FaceTime camera reports BT.709. Each camera gets its key, its name
   from its capabilities (numbered when two are the same) and whether
   it is built in ("Several cameras"). `--camera` in the bubble takes a
   key, a name or a node, and without one `olo-camera` opens a camera
   plugged in before the computer's own. The recording's camera bubble
   now shows the FaceTime camera.
2. **The kit says when a window is hidden.** app_server sends a
   minimized window, and one on a workspace that isn't shown,
   xdg-shell's `suspended` state (`xdg_toplevel`, version 6), and the
   kit tells the view. Camera stops its stream on it. A view that
   animates could stop on it as well. This changes app_server's shell
   code, which Ben reads closely, so it is a pull request of its own.
3. **Camera.** The app as above, its icon, its words in every catalog,
   HACKING.md's section and the User's Guide. The stand-ins come from a
   folder the test controls, one file a camera, so removing a file
   unplugs one.

## Tests, each for a fault a person would meet

- **NV12 colours (stage 1):** greys stay grey and pure red, green and
  blue come out as themselves. This catches swapped planes or a wrong
  chroma step, which would turn every Apple silicon Mac's picture the
  wrong colour.
- **A camera keeps its key (stage 1):** from a sysfs the test makes, a
  USB webcam seen at two node numbers has one key, the same model
  without a serial is told apart by its port, the hub's ids are passed
  over, and a laptop's camera on a fixed port and a platform camera are
  built in. This catches a key that changes when a USB camera is
  plugged in again.
- **A photo is saved unmirrored (stage 3):** in a test desktop with the
  stand-in, the shutter saves a JPEG in the Pictures folder at the size
  streamed. The stand-in's gradient runs dark to light from left to
  right, so the saved picture's left edge must be the dark one. This
  catches a mirrored save.
- **A video is finished (stage 3):** `olo-camera --video --seconds 2`
  with the stand-in and Olo's fake sound server makes an MP4 with an
  H.264 track and an AAC track that `olo_video` reads back, and prints
  its path. This catches a recording left without its index, which no
  player opens.
- **The camera stops (stage 3):** the stand-in counts the streams open.
  After the window closes, and after it is minimized once stage 2 is
  in, the count is 0. This catches a light left on.
- **The remembered camera comes back (stage 3):** with two stand-ins,
  the second chosen, Camera started again opens the second. Unplugged,
  the preview moves to the first; plugged in again, it moves back to
  the second. This catches a choice remembered by node name, which a
  USB camera's replugging would break.
- **A recording survives its camera (stage 3):** a stand-in unplugged
  two seconds into a recording leaves an MP4 that `olo_video` reads
  back, with about two seconds in it. This catches a recording lost
  when a USB-C cable comes out.

What the tests can't reach is checked by hand and said in each pull
request: the listing on the MacBook with a USB-C webcam plugged in,
unplugged and plugged into another port, and on a laptop whose built-in
camera is on USB (stage 1); two USB cameras on one dock, for the
bandwidth message; and the preview's pictures in light, dark and night
at 1×, 1.25×, 1.5×, 1.75× and 2×, in every tiling layout and in every
state above (stage 3).

## Open questions

1. **Does Olo want a Camera app?** Ben decides before stage 3 is built.
   Stages 1 and 2 are worth having without it.
2. **Folders.** Photos and videos go straight into Pictures and Videos,
   as Screenshot's do, or into a `Camera` folder in each?
3. **Mirrored photos.** Proposed: saved as the camera sees, with the
   preview mirrored. Photo Booth, by default, saves what its mirrored
   preview showed.
4. **Captures from the command line.** Proposed: always with the window
   shown and a countdown of at least 3 seconds.
5. **The preferred camera.** Proposed: Camera's choice is the default
   for every program, the bubble included. Where that is kept (Olo's
   shared settings in `olo_protocol`, or Camera's own file) is decided
   in stage 3.
6. **A camera plugged in.** Proposed: it joins the menu and doesn't take
   over the preview. macOS switches FaceTime to an iPhone brought near,
   which some people like and others turn off.
7. **Built in, from sysfs.** Proposed: a USB camera is built in when its
   port is `fixed`. Laptops whose firmware marks the port `unknown` show
   their own camera as external, and that order is checked on a
   ThinkPad's integrated camera before stage 1 lands.
8. **Photo size.** Proposed: stream at the camera's largest size up to
   1920 × 1080, and convert only the preview's share of each frame (see
   "Fast and light"). The alternative streams at the preview's size and
   switches to the largest size for each photo. Measure how long the
   switch takes on both cameras before choosing.
