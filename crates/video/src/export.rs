//! A recording edited and made again (Screenshot's editor;
//! `olo-screenshot --export`): what's kept of it (a trim is one stretch,
//! each cut splits one), each picture cropped and made smaller, at most
//! so many pictures a second, coded as finely as asked, its sound kept
//! or left out, its marks kept where their moments are; as an MP4 or a
//! GIF. On the caller's thread (a worker), told how far it is, and
//! stopped between any two pictures when `cancel` is set.
//!
//! The pictures are decoded in order (`read::Video`) and each is shown in
//! the new video for as long as it was in what's kept: a picture across
//! a cut joins up with itself (what's cut collapses), one wholly cut is
//! left out, and the times are put on the frame rate's grid when there is
//! one (a picture shorter than a step that doesn't reach the next is
//! left out, as a screen recording's pictures come only when something
//! changed). The sound (AAC) is decoded (symphonia), the stretches kept
//! taken to the sample, and coded again (`aac::Aac`). A GIF is made from
//! the edited video (`gif::from_mp4`).

use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{Choice, Codec, Encoder, Mp4, Order, Quality, read::Video};

/// What's done to a recording.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Edit {
    /// What's kept (seconds, in order, apart); empty: all of it.
    pub keep: Vec<(f64, f64)>,
    /// What's kept of each picture (its pixels: x, y, width, height).
    pub crop: Option<[u32; 4]>,
    /// The sound left out.
    pub mute: bool,
    /// Marks (seconds, title), each kept if its moment is; None: the
    /// recording's own.
    pub marks: Option<Vec<(f64, String)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Mp4,
    Gif,
}

impl Format {
    pub fn parse(s: &str) -> Option<Format> {
        match s {
            "mp4" => Some(Format::Mp4),
            "gif" => Some(Format::Gif),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Mp4 => "mp4",
            Format::Gif => "gif",
        }
    }
}

/// How it's made.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    pub format: Format,
    /// The pictures' width (their height follows); 0: as they are. Never
    /// larger than they are.
    pub width: u32,
    /// At most this many pictures a second; 0: as recorded (a GIF: 15).
    pub fps: u32,
    pub quality: Quality,
    pub encoder: Choice,
    pub codec: Codec,
}

impl Default for Options {
    fn default() -> Options {
        Options { format: Format::Mp4, width: 0, fps: 0, quality: Quality::High, encoder: Choice::Auto, codec: Codec::H264 }
    }
}

/// What was made.
#[derive(Debug, Clone, PartialEq)]
pub struct Exported {
    pub seconds: f64,
    pub frames: usize,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub sound: bool,
    /// What coded it ("NVIDIA's GPU (NVENC)"); a GIF's: its own.
    pub encoder: &'static str,
}

/// Where source moment `t` is in what's kept (what's cut collapsed; a
/// moment in a cut is where the next kept stretch starts).
pub fn kept_time(keep: &[(f64, f64)], t: f64) -> f64 {
    keep.iter().map(|&(a, b)| (t - a).clamp(0.0, (b - a).max(0.0))).sum()
}

/// Whether source moment `t` is kept.
pub fn is_kept(keep: &[(f64, f64)], t: f64) -> bool {
    keep.iter().any(|&(a, b)| (a..b).contains(&t))
}

/// `keep` as given, or all of a `seconds`-long video; in order, apart,
/// within it, none empty.
fn tidy(keep: &[(f64, f64)], seconds: f64) -> Vec<(f64, f64)> {
    let mut v: Vec<(f64, f64)> = if keep.is_empty() { vec![(0.0, seconds)] } else { keep.to_vec() };
    v.retain(|(a, b)| a.is_finite() && b.is_finite());
    for r in &mut v {
        *r = (r.0.clamp(0.0, seconds), r.1.clamp(0.0, seconds));
    }
    v.retain(|(a, b)| b > a);
    v.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The crop within a `w` × `h` picture (whole of it if none), even, at
/// least 2 × 2.
fn crop_within(crop: Option<[u32; 4]>, w: u32, h: u32) -> [u32; 4] {
    let [x, y, cw, ch] = crop.unwrap_or([0, 0, w, h]);
    let (x, y) = (x.min(w.saturating_sub(2)), y.min(h.saturating_sub(2)));
    let (cw, ch) = (cw.min(w - x).max(2), ch.min(h - y).max(2));
    [x, y, cw & !1, ch & !1]
}

/// The pictures' size for `crop` (w, h) at `width` (0: as it is; never
/// larger): even, the crop's shape kept.
pub fn out_size(crop: (u32, u32), width: u32) -> (u32, u32) {
    let (cw, ch) = crop;
    let w = if width == 0 || width >= cw { cw } else { width.max(2) };
    let h = ((u64::from(ch) * u64::from(w) + u64::from(cw) / 2) / u64::from(cw.max(1))) as u32;
    crate::even(w.max(2), h.max(2))
}

/// `src` (RGB, `sw` wide) cut to `crop` and made `dw` × `dh` (RGBA, area
/// averages) into `dst`; `cut` a buffer kept between pictures.
fn fit(src: &[u8], sw: u32, crop: [u32; 4], cut: &mut Vec<u8>, dst: &mut [u8], dw: u32, dh: u32) {
    let [x, y, cw, ch] = crop;
    cut.clear();
    for row in y..y + ch {
        let at = (row as usize * sw as usize + x as usize) * 3;
        cut.extend_from_slice(&src[at..at + cw as usize * 3]);
    }
    crate::read::shrink(cut, cw as usize, ch as usize, dst, dw as usize, dh as usize);
}

/// The recording's own marks (Nero's `chpl`: seconds, title).
pub fn marks_of(path: &Path) -> Vec<(f64, String)> {
    let Some(moov) = crate::trim::moov(path) else { return Vec::new() };
    let Some(chpl) = crate::trim::find(&moov, b"udta").and_then(|u| crate::trim::find(u, b"chpl")) else { return Vec::new() };
    let mut out = Vec::new();
    let (Some(&count), mut at) = (chpl.get(8), 9usize) else { return out };
    for _ in 0..count {
        let Some(start) = chpl.get(at..at + 8).and_then(|b| b.try_into().ok()).map(u64::from_be_bytes) else { break };
        let Some(&n) = chpl.get(at + 8) else { break };
        let Some(title) = chpl.get(at + 9..at + 9 + n as usize) else { break };
        out.push((start as f64 / 1e7, String::from_utf8_lossy(title).into_owned()));
        at += 9 + n as usize;
    }
    out
}

/// `src` edited (`edit`) and made as `opts` say into `dst`; `progress`
/// told how far (0 to 1). It is written under a hidden name of its own
/// beside `dst`, made new so no other file is written into, and put in
/// place when whole, through its folder held open, only while `dst`'s
/// folder path still leads there. What it made under its hidden names is
/// removed however it ends, and nothing else is. A `dst` ending in `/`,
/// `/.` or `..` names no file, and is refused before anything is made
/// ([`split`]), as is one that names a folder.
///
/// A file it replaces keeps its permissions (its mode's `rwx` bits, not
/// an ACL), and until it is replaced the new one is open to its owner
/// alone. A link at `dst` is replaced itself, by a video with the
/// permissions of the file the link led to.
///
/// `src` is opened once, and every pass reads that file through its
/// descriptor: another file put at its name meanwhile isn't read. One
/// that isn't a regular file is refused before anything is made. A Stop
/// that comes once the making is done still puts nothing in place.
pub fn export(src: &Path, dst: &Path, edit: &Edit, opts: &Options, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<Exported, String> {
    use std::os::{
        fd::AsRawFd as _,
        unix::{
            ffi::OsStrExt as _,
            fs::{OpenOptionsExt as _, PermissionsExt as _},
        },
    };
    let said = |e: std::io::Error| format!("{}: {e}", dst.display());
    let (folder, name) = split(dst).map_err(said)?;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|e| said(e.into()))?;
    // (Not waiting on a pipe at its name.)
    let source = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if !source.metadata().map_err(|e| format!("{}: {e}", src.display()))?.is_file() {
        return Err(format!("{}: not a file Olo can export", src.display()));
    }
    let held = PathBuf::from(format!("/proc/self/fd/{}", source.as_raw_fd()));
    let part = Hidden::in_folder(folder, "part", Some(&name)).map_err(said)?;
    let out = part.file.try_clone().map_err(said)?;
    let mut made = export_into(&held, src, out, dst, edit, opts, cancel, progress)?;
    // The part takes the permissions of the file at the name as they are
    // now (one made private since stays so), or of the one it was made to
    // replace. Whether it is still to be put in place is asked before
    // that, as they can open it to others, and again after: they are
    // synced, which can take a while. They are set only where they differ
    // from `has`, those it was last given or was made with: a mount can
    // refuse to set them, or say it did and keep its own.
    let mut has = part.file.metadata().map_err(said)?.permissions().mode() & 0o777;
    for synced in 0.. {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        part.in_its_folder().map_err(said)?;
        let mode = mode_at(&part.dir, &name).map_err(said)?.or(part.replaces).unwrap_or(has);
        #[cfg(test)]
        if tests::STOP_DURING_MODE_READ.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if !part.holds() {
            return Err(said(std::io::Error::other("another file took the place of the one being written")));
        }
        // The folder and permission checks can block even when the mode hasn't changed.
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if mode == has {
            break;
        }
        if synced == MODE_SYNCS {
            return Err(said(std::io::Error::from_raw_os_error(libc::EAGAIN)));
        }
        part.file.set_permissions(std::fs::Permissions::from_mode(mode)).and_then(|()| part.file.sync_all()).map_err(said)?;
        has = mode;
    }
    part.put_as(&name).map_err(said)?;
    made.bytes = part.file.metadata().map(|m| m.len()).unwrap_or(made.bytes);
    // The callback can move the finished file back to its old hidden name.
    drop(part);
    progress(1.0);
    Ok(made)
}

/// [`export`] into `out`, a file its caller made and puts in place
/// itself, as whichever format `opts` says; `name` is the video's own
/// name where `src` reaches it by another road (a descriptor of it pinned
/// open, as `/proc/self/fd/N`). A GIF's video is made first under a
/// hidden name of its own beside `beside`, where the GIF is to go, open
/// to its owner alone, and removed however it ends. `progress` is told up
/// to the end of the making, not of the putting in place.
#[allow(clippy::too_many_arguments)]
pub fn export_into(src: &Path, name: &Path, out: File, beside: &Path, edit: &Edit, opts: &Options, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<Exported, String> {
    let said = |e: std::io::Error| format!("{}: {e}", beside.display());
    match opts.format {
        Format::Mp4 => to_mp4(src, name, out, edit, opts, cancel, progress),
        Format::Gif => {
            // The edited video first (finely: the GIF's colours are what
            // lose), then the GIF of it.
            let video = split(beside).and_then(|(folder, _)| Hidden::in_folder(folder, "video.part", None)).map_err(said)?;
            let fps = if opts.fps == 0 { 15 } else { opts.fps.min(50) };
            let first = Options { format: Format::Mp4, fps, quality: Quality::High, encoder: Choice::Cpu, codec: Codec::H264, ..*opts };
            // (Read back through its own descriptor: another file put under
            // its hidden name is never what the GIF is made of.)
            use std::os::fd::AsRawFd as _;
            let held = PathBuf::from(format!("/proc/self/fd/{}", video.file.as_raw_fd()));
            let into = video.file.try_clone().map_err(said)?;
            let made = to_mp4(src, name, into, &Edit { mute: true, ..edit.clone() }, &first, cancel, &|p| progress(0.6 * p))?;
            let (g, _) = crate::gif::from_mp4_into(&held, out, &crate::gif::Options { fps, width: 0 }, cancel, &|p| progress(0.6 + 0.4 * p))?;
            Ok(Exported { seconds: made.seconds, frames: g.frames, width: g.width, height: g.height, bytes: g.bytes, sound: false, encoder: "GIF" })
        }
    }
}

/// [`export`] as an MP4 (whatever `opts.format` says) into `out`, a file
/// its caller made and puts in place itself; `name` is the video's own
/// name where `src` reaches it by another road (a descriptor of it
/// pinned open, as `/proc/self/fd/N`).
pub fn export_mp4_into(src: &Path, name: &Path, out: File, edit: &Edit, opts: &Options, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<Exported, String> {
    let opts = Options { format: Format::Mp4, ..*opts };
    to_mp4(src, name, out, edit, &opts, cancel, progress)
}

/// A file made new under a hidden name of its own beside another, chosen
/// at random, in its folder held open: put in place and removed through
/// that folder, only while its name there still holds it, wherever the
/// folder has gone meanwhile. Drop removes the hidden name if it remains.
struct Hidden {
    /// The path its folder was opened by.
    folder: PathBuf,
    dir: std::os::fd::OwnedFd,
    name: std::ffi::CString,
    file: File,
    /// The permissions of the file it was made to replace, if there was
    /// one.
    replaces: Option<u32>,
}

/// How many times at most an export's permissions are set and synced, as
/// the file it replaces changes its own. If that file changes them again
/// after the last, the export fails (EAGAIN), as the Viewer's saves do.
const MODE_SYNCS: usize = 3;

/// What is at `name` in the folder `dir`, a link there followed or not
/// (`flags`).
fn stat_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, flags: libc::c_int) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: zeroes are a valid `stat`, filled in by the call.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: an open folder, a C string and a `stat` to fill, alive for
    // the call.
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// The permissions of the plain file at `name` in the folder `dir`, or of
/// the one a link there leads to: a video kept from others behind a link
/// stays so when the link is replaced. None where there is nothing (a
/// link to nothing too), or no plain file. A folder, or a link to one, is
/// an error (EISDIR), and so is what can't be looked at.
fn mode_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr) -> std::io::Result<Option<u32>> {
    let st = match stat_at(dir, name, 0) {
        Ok(st) => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => Ok(Some(st.st_mode & 0o777)),
        libc::S_IFDIR => Err(std::io::Error::from_raw_os_error(libc::EISDIR)),
        _ => Ok(None),
    }
}

/// `dst` split at its last `/` as spelled, into the folder it names and
/// the file's name there. (`Path::parent` and `Path::file_name` tidy a
/// trailing `/` or `/.` away, so `Trip.mp4/` would name Trip.mp4.) A path
/// whose last part is empty, `.` or `..` names no file: EISDIR. The name
/// keeps its bytes as they are.
fn split(dst: &Path) -> std::io::Result<(&Path, &std::ffi::OsStr)> {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = dst.as_os_str().as_bytes();
    let (folder, name): (&[u8], &[u8]) = match bytes.iter().rposition(|&b| b == b'/') {
        Some(0) => (b"/", &bytes[1..]),
        Some(at) => (&bytes[..at], &bytes[at + 1..]),
        None => (b".", bytes),
    };
    if matches!(name, b"" | b"." | b"..") {
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
    }
    Ok((Path::new(std::ffi::OsStr::from_bytes(folder)), std::ffi::OsStr::from_bytes(name)))
}

impl Hidden {
    /// Made in `folder`, a path [`split`] gave, to be put there as `to`;
    /// None: never put in place. It is open to its owner alone, unless it
    /// is to be a new file.
    fn in_folder(folder: &Path, ending: &str, to: Option<&std::ffi::CStr>) -> std::io::Result<Hidden> {
        use std::os::{fd::FromRawFd as _, unix::fs::OpenOptionsExt as _};
        // (Held, not read: a folder that can be written and searched but
        // not listed is opened too. Its descriptors are the export's
        // alone: none goes on to a program it starts.)
        let dir: std::os::fd::OwnedFd = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC).open(folder)?.into();
        let replaces = match to {
            Some(to) => mode_at(&dir, to)?,
            None => None,
        };
        let mode: libc::c_uint = if to.is_some() && replaces.is_none() { 0o666 } else { 0o600 };
        loop {
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
            let base = format!(".olo-{:032x}.{ending}", u128::from_ne_bytes(bytes));
            let name = std::ffi::CString::new(base.as_str()).map_err(std::io::Error::other)?;
            // SAFETY: an open folder and a C string, alive for the call.
            let fd = unsafe { libc::openat(std::os::fd::AsRawFd::as_raw_fd(&dir), name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, mode) };
            if fd < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(e);
            }
            // SAFETY: a descriptor just opened, owned from here.
            let file = unsafe { File::from_raw_fd(fd) };
            return Ok(Hidden { folder: folder.to_path_buf(), dir, name, file, replaces });
        }
    }

    /// Whether its name in its folder still holds this file.
    fn holds(&self) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let Ok(own) = self.file.metadata().map(|m| (m.dev(), m.ino())) else { return false };
        stat_at(&self.dir, &self.name, libc::AT_SYMLINK_NOFOLLOW).is_ok_and(|st| (st.st_dev, st.st_ino) == own)
    }

    /// Whether the path its folder was opened by still leads to that
    /// folder: one moved meanwhile gets nothing, and another put at its
    /// path gets nothing either. (A move in the instant between this look
    /// and the put still puts the file in the folder it was made in,
    /// wherever that is now.)
    fn in_its_folder(&self) -> std::io::Result<()> {
        use std::os::{fd::AsRawFd as _, unix::fs::MetadataExt as _};
        let moved = || std::io::Error::other("its folder was moved while the export ran");
        let there = match std::fs::metadata(&self.folder) {
            Ok(there) => there,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(moved()),
            Err(e) => return Err(e),
        };
        // SAFETY: zeroes are a valid `stat`, filled in by the call.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: an open folder and a `stat` to fill, alive for the call.
        if unsafe { libc::fstat(self.dir.as_raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast)]
        if (there.dev(), there.ino()) != (st.st_dev as u64, st.st_ino as u64) {
            return Err(moved());
        }
        Ok(())
    }

    /// Put in place as `name` in its folder, through that folder held
    /// open.
    fn put_as(&self, name: &std::ffi::CStr) -> std::io::Result<()> {
        use std::os::fd::AsRawFd as _;
        // SAFETY: an open folder and two C strings, alive for the call.
        if unsafe { libc::renameat(self.dir.as_raw_fd(), self.name.as_ptr(), self.dir.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Hidden {
    /// A successful rename leaves the hidden name in place if the destination
    /// was already a hard link to this file. Check which file is there either way.
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        if self.holds() {
            // SAFETY: an open folder and a C string, alive for the call.
            let _ = unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) };
        }
    }
}

fn to_mp4(src: &Path, name: &Path, out: File, edit: &Edit, opts: &Options, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<Exported, String> {
    let video = Video::open(src)?;
    let starts = crate::trim::edit_starts(src).unwrap_or_default();
    // (A trimmed recording plays from its edit list's start: what's before
    // is there only to decode from.)
    let lead = starts.get(&1).map_or(0.0, |&t| f64::from(t) / f64::from(video.timescale().max(1)));
    let seconds = (video.seconds() - lead).max(0.0);
    let keep = tidy(&edit.keep, seconds);
    if keep.is_empty() {
        return Err("nothing is kept".into());
    }
    let total = kept_time(&keep, seconds);
    let crop = crop_within(edit.crop, video.width, video.height);
    let (ow, oh) = out_size((crop[2], crop[3]), opts.width);
    let fps = opts.fps.min(120);
    let mut enc = Encoder::with_quality(ow, oh, if fps == 0 { 30 } else { fps }, opts.encoder, opts.codec, opts.quality)?;
    let mut mp4 = Mp4::create_in(out, ow, oh, 1000, enc.codec()).map_err(|e| e.to_string())?;
    // (An export of Olo's recording is one too.)
    if crate::made_by_olo(src) || name.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Screen Recording")) {
        mp4.mark_olo();
    }
    // An output moment (seconds) to the MP4's ticks: on the frame rate's
    // grid when there is one.
    let ticks = |t: f64| -> u64 { if fps == 0 { (t * 1000.0).round() as u64 } else { ((t * f64::from(fps)).round() * 1000.0 / f64::from(fps)).round() as u64 } };
    let mut rgba = vec![0u8; ow as usize * oh as usize * 4];
    let mut cut = Vec::new();
    let mut frames = 0usize;
    let mut at = 0u64;
    video.each_picture(cancel, &mut |a, b, rgb| {
        let (a, b) = (a - lead, b - lead);
        let (from, to) = (ticks(kept_time(&keep, a)), ticks(kept_time(&keep, b)));
        // (Wholly cut, or between two steps of the frame rate: left out.)
        if to <= from || to <= at {
            return Ok(());
        }
        let from = from.max(at);
        // A gap before it (only at the very start): the first picture
        // shown from 0.
        let from = if frames == 0 { 0 } else { from };
        fit(rgb, video.width, crop, &mut cut, &mut rgba, ow, oh);
        let (bits, key) = enc.encode(&rgba, ow as usize * 4, Order::Rgba)?;
        mp4.add(&bits, key, (to - from) as u32).map_err(|e| e.to_string())?;
        frames += 1;
        at = to;
        progress((kept_time(&keep, b) / total.max(1e-9)) as f32 * if edit.mute { 1.0 } else { 0.9 });
        Ok(())
    })?;
    if frames == 0 {
        return Err("no picture is in what's kept".into());
    }
    // (The last picture held to the end.)
    let end = ticks(total);
    if end > at {
        mp4.extend_last((end - at) as u32);
    }
    let sound = if edit.mute { false } else { sound(src, &mut mp4, &keep, starts.get(&2).copied().unwrap_or(0), cancel)? };
    let marks = edit.marks.clone().unwrap_or_else(|| marks_of(src));
    mp4.chapters(marks.into_iter().filter(|(t, _)| is_kept(&keep, *t)).map(|(t, title)| ((kept_time(&keep, t) * 1000.0).round() as u64, title)).collect());
    mp4.finish().map_err(|e| e.to_string())?;
    Ok(Exported { seconds: total, frames, width: ow, height: oh, bytes: 0, sound, encoder: enc.name() })
}

/// The recording's sound (AAC), decoded: `f` given each piece (16-bit,
/// interleaved, its channel count), in order, from the very first sample
/// (the encoder's priming too: `edit_starts`' says how much). Its rate
/// and channels (the file's), or None if it has none.
pub fn each_sound(src: &Path, cancel: &AtomicBool, f: &mut dyn FnMut(&[i16], usize) -> Result<(), String>) -> Result<Option<(u32, u32)>, String> {
    use symphonia::core::{
        audio::SampleBuffer,
        codecs::{CODEC_TYPE_AAC, CodecParameters, DecoderOptions},
        formats::Packet,
    };
    let file = File::open(src).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut r = mp4::Mp4Reader::read_header(BufReader::new(file), size).map_err(|e| e.to_string())?;
    let Some((id, rate, count, config, channels)) =
        r.tracks().iter().find(|(_, t)| t.track_type().ok() == Some(mp4::TrackType::Audio) && t.media_type().ok() == Some(mp4::MediaType::AAC)).map(|(&id, t)| {
            let aot = t.audio_profile().map(|p| p as u8).unwrap_or(2);
            let freq = t.sample_freq_index().map(|f| f as u8).unwrap_or(3);
            let chans = t.channel_config().map(|c| c as u8).unwrap_or(2);
            let config = vec![(aot << 3) | (freq >> 1), ((freq & 1) << 7) | (chans << 3)];
            (id, t.timescale(), t.sample_count(), config, u32::from(chans).clamp(1, 2))
        })
    else {
        return Ok(None);
    };
    let params = CodecParameters::new().for_codec(CODEC_TYPE_AAC).with_sample_rate(rate).with_extra_data(config.into_boxed_slice()).clone();
    let mut dec = symphonia::default::get_codecs().make(&params, &DecoderOptions::default()).map_err(|e| format!("the sound: {e}"))?;
    let mut buf: Option<SampleBuffer<i16>> = None;
    for i in 1..=count {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let Some(s) = r.read_sample(id, i).map_err(|e| e.to_string())? else { break };
        let decoded = match dec.decode(&Packet::new_from_slice(0, s.start_time, u64::from(s.duration), &s.bytes)) {
            Ok(d) => d,
            // (A frame it can't decode: its moment left out.)
            Err(_) => continue,
        };
        let spec = *decoded.spec();
        let b = buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if b.capacity() < decoded.capacity() {
            *b = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        b.copy_interleaved_ref(decoded);
        f(b.samples(), spec.channels.count().max(1))?;
    }
    Ok(Some((rate, channels)))
}

/// The sound track's rate and channels (AAC only), if it has one.
fn sound_format(src: &Path) -> Result<Option<(u32, u32)>, String> {
    let file = File::open(src).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let r = mp4::Mp4Reader::read_header(BufReader::new(file), size).map_err(|e| e.to_string())?;
    Ok(r.tracks()
        .values()
        .find(|t| t.track_type().ok() == Some(mp4::TrackType::Audio) && t.media_type().ok() == Some(mp4::MediaType::AAC))
        .map(|t| (t.timescale(), t.channel_config().map(|c| c as u32).unwrap_or(2).clamp(1, 2))))
}

/// How loud the recording's sound is along it: `buckets` peaks (0 to 1),
/// each the loudest sample in its share of the length (priming left
/// out); None if it has no sound. For an editor's waveform.
pub fn peaks(src: &Path, buckets: usize, cancel: &AtomicBool) -> Result<Option<Vec<f32>>, String> {
    let Some((rate, _)) = sound_format(src)? else { return Ok(None) };
    let seconds = Video::open(src)?.seconds().max(1e-3);
    let delay = u64::from(crate::trim::edit_starts(src).unwrap_or_default().get(&2).copied().unwrap_or(0));
    let mut out = vec![0f32; buckets.max(1)];
    let per = f64::from(rate.max(1)) * seconds / out.len() as f64;
    let mut n = 0u64;
    each_sound(src, cancel, &mut |samples, ch| {
        for frame in samples.chunks_exact(ch) {
            if n >= delay
                && let Some(o) = out.get_mut(((n - delay) as f64 / per) as usize)
            {
                *o = frame.iter().map(|&v| f32::from(v).abs() / 32768.0).fold(*o, f32::max);
            }
            n += 1;
        }
        Ok(())
    })?;
    Ok(Some(out))
}

/// The recording's sound (AAC) in what's kept, coded again into `mp4`;
/// whether it had any. `delay`: the samples before its edit list's start
/// (the encoder's priming).
fn sound(src: &Path, mp4: &mut Mp4, keep: &[(f64, f64)], delay: u32, cancel: &AtomicBool) -> Result<bool, String> {
    let Some((rate, channels)) = sound_format(src)? else { return Ok(false) };
    let mut aac = crate::aac::Aac::new(rate, channels, crate::aac::SOUND_BITRATE)?;
    mp4.with_sound(&aac.track(), rate, crate::aac::SOUND_BITRATE);
    let ch = channels as usize;
    // Kept stretches in samples (a channel's), from the edit list's start.
    let kept: Vec<(u64, u64)> = keep.iter().map(|&(a, b)| ((a * f64::from(rate)).round() as u64, (b * f64::from(rate)).round() as u64)).collect();
    let mut frame: Vec<i16> = Vec::with_capacity(crate::aac::FRAME * ch);
    let mut n = 0u64;
    let mut skip = u64::from(delay);
    each_sound(src, cancel, &mut |samples, got| {
        for at in samples.chunks_exact(got) {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if kept.iter().any(|&(a, b)| (a..b).contains(&n)) {
                // (Mono from stereo or the other way, as the encoder takes it.)
                match (got, ch) {
                    (1, 2) => frame.extend_from_slice(&[at[0], at[0]]),
                    (g, 1) if g >= 2 => frame.push(((i32::from(at[0]) + i32::from(at[1])) / 2) as i16),
                    _ => frame.extend_from_slice(&at[..ch]),
                }
                if frame.len() == crate::aac::FRAME * ch {
                    if let Some(au) = aac.encode(&frame)? {
                        mp4.add_sound(&au).map_err(|e| e.to_string())?;
                    }
                    frame.clear();
                }
            }
            n += 1;
        }
        Ok(())
    })?;
    if !frame.is_empty() {
        frame.resize(crate::aac::FRAME * ch, 0);
        if let Some(au) = aac.encode(&frame)? {
            mp4.add_sound(&au).map_err(|e| e.to_string())?;
        }
    }
    for au in aac.flush()? {
        mp4.add_sound(&au).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_cut_collapses() {
        let keep = [(1.0, 3.0), (5.0, 6.0)];
        assert_eq!(kept_time(&keep, 0.5), 0.0);
        assert_eq!(kept_time(&keep, 2.0), 1.0);
        assert_eq!(kept_time(&keep, 4.0), 2.0);
        assert_eq!(kept_time(&keep, 5.5), 2.5);
        assert_eq!(kept_time(&keep, 9.0), 3.0);
        assert!(is_kept(&keep, 5.2) && !is_kept(&keep, 4.0));
        // Overlapping and out of order, made tidy; outside the video, cut.
        assert_eq!(tidy(&[(5.0, 7.0), (1.0, 3.0), (2.0, 4.0)], 6.0), vec![(1.0, 4.0), (5.0, 6.0)]);
        assert_eq!(tidy(&[], 4.0), vec![(0.0, 4.0)]);
    }

    #[test]
    fn sizes_keep_the_crop_s_shape() {
        assert_eq!(out_size((1280, 800), 0), (1280, 800));
        assert_eq!(out_size((1280, 800), 640), (640, 400));
        // Never larger; odd sizes made even.
        assert_eq!(out_size((1280, 800), 4000), (1280, 800));
        assert_eq!(out_size((601, 301), 0), (600, 300));
        assert_eq!(crop_within(Some([10, 10, 5000, 5000]), 320, 240), [10, 10, 310, 230]);
        assert_eq!(crop_within(None, 321, 241), [0, 0, 320, 240]);
    }

    /// A recording (a red square moving, a second each place, four
    /// places) cut in the middle, cropped and halved: the length, size,
    /// pictures and marks as asked, and the square where it should be.
    #[test]
    fn a_recording_cut_cropped_and_halved() {
        let dir = PathBuf::from(format!("/var/tmp/olo-export-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (src, dst) = (dir.join("r.mp4"), dir.join("e.mp4"));
        let (w, h) = (320u32, 240u32);
        let mut enc = crate::H264::new(w, h, 30).unwrap();
        let mut mp4 = Mp4::create(&src, w, h, 1000).unwrap();
        for i in 0..4u32 {
            let px: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    let (x, y) = (p % w, p / w);
                    if (40 + i * 60..80 + i * 60).contains(&x) && (100..140).contains(&y) { [0, 0, 220, 255] } else { [128, 128, 128, 255] }
                })
                .collect();
            let (bits, key) = enc.encode(&px, w as usize * 4, Order::Bgra).unwrap();
            mp4.add(&bits, key, 1000).unwrap();
        }
        mp4.chapters(vec![(500, "first".into()), (1500, "cut".into()), (2500, "third".into())]);
        mp4.finish().unwrap();
        assert_eq!(marks_of(&src).iter().map(|m| m.1.as_str()).collect::<Vec<_>>(), ["first", "cut", "third"]);
        // Not marked as Olo's: its export isn't either.
        assert!(!crate::made_by_olo(&src));
        // The second second cut out; the right half kept, halved.
        let edit = Edit { keep: vec![(0.0, 1.0), (2.0, 4.0)], crop: Some([160, 0, 160, 240]), mute: true, marks: None };
        let never = AtomicBool::new(false);
        let made = export(&src, &dst, &edit, &Options { width: 80, encoder: Choice::Cpu, ..Options::default() }, &never, &|_| {}).unwrap();
        assert_eq!((made.width, made.height), (80, 120));
        assert!((made.seconds - 3.0).abs() < 1e-6, "{made:?}");
        // Three pictures: the first, then the third and fourth (the cut's
        // gone).
        assert_eq!(made.frames, 3, "{made:?}");
        assert_eq!(marks_of(&dst), vec![(0.5, "first".to_owned()), (1.5, "third".to_owned())]);
        assert!(!crate::made_by_olo(&dst));
        // Its last picture: the square (x 220..260 of the source) at x 30..50
        // of the half-size crop.
        let v = Video::open(&dst).unwrap();
        assert_eq!((v.width, v.height), (80, 120));
        assert!((v.seconds() - 3.0).abs() < 0.01, "{}", v.seconds());
        let mut last = Vec::new();
        v.each_picture(&never, &mut |_, _, rgb| {
            last = rgb.to_vec();
            Ok(())
        })
        .unwrap();
        let at = |x: usize, y: usize| &last[(y * 80 + x) * 3..(y * 80 + x) * 3 + 3];
        let red = at(40, 60);
        assert!(red[0] > 160 && red[1] < 80, "{red:?}");
        let grey = at(5, 10);
        assert!((100..160).contains(&grey[0]), "{grey:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An export writes only files of its own: what is at the names it
    /// once wrote first (“e.mp4.part”, and “e.gif.video.part” for a GIF)
    /// is another program's and stays as it was, and an export that
    /// stops leaves nothing behind. Before, it wrote into those names,
    /// and removed or renamed what was there.
    #[test]
    fn an_export_writes_only_files_of_its_own() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let src = two_shades(dir);
        let theirs: &[u8] = b"another program's";
        let sentinels = ["e.mp4.part", "e.gif.part", "e.gif.video.part"];
        for name in sentinels {
            std::fs::write(dir.join(name), theirs).unwrap();
        }
        let (edit, never) = (Edit { keep: vec![(0.0, 2.0)], mute: true, ..Edit::default() }, AtomicBool::new(false));
        for (format, name) in [(Format::Mp4, "e.mp4"), (Format::Gif, "e.gif")] {
            export(&src, &dir.join(name), &edit, &Options { format, encoder: Choice::Cpu, ..Options::default() }, &never, &|_| {}).unwrap();
        }
        let stopped = AtomicBool::new(true);
        assert!(export(&src, &dir.join("s.mp4"), &edit, &Options { encoder: Choice::Cpu, ..Options::default() }, &stopped, &|_| {}).is_err(), "a stopped export finished");
        for name in sentinels {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), theirs, "{name} was written into");
        }
        assert_eq!(&std::fs::read(dir.join("e.mp4")).unwrap()[4..8], b"ftyp", "the export isn't an MP4");
        assert_eq!(&std::fs::read(dir.join("e.gif")).unwrap()[..3], b"GIF", "the export isn't a GIF");
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["e.gif", "e.gif.part", "e.gif.video.part", "e.mp4", "e.mp4.part", "r.mp4"], "an export left a file of its own behind");
    }

    /// A GIF's video, made under a hidden name beside where the GIF goes,
    /// is removed when the export stops, from a folder moved away while
    /// it was made too. Before, it was looked for under the folder's old
    /// path and left in the folder where it had gone.
    #[test]
    fn a_gifs_video_part_goes_from_a_folder_moved_meanwhile() {
        let scratch = tempfile::tempdir().unwrap();
        let (a, b) = (scratch.path().join("A"), scratch.path().join("B"));
        std::fs::create_dir(&a).unwrap();
        let src = two_shades(scratch.path());
        let gif = a.join("e.gif");
        let out = File::create(&gif).unwrap();
        let (edit, stop) = (Edit { keep: vec![(0.0, 2.0)], mute: true, ..Edit::default() }, AtomicBool::new(false));
        let moved = std::cell::Cell::new(false);
        let made = export_into(&src, &src, out, &gif, &edit, &Options { format: Format::Gif, encoder: Choice::Cpu, ..Options::default() }, &stop, &|_| {
            if !moved.get() {
                moved.set(true);
                std::fs::rename(&a, &b).unwrap();
                stop.store(true, Ordering::Relaxed);
            }
        });
        assert!(moved.get(), "the export said nothing of how far it was");
        assert!(made.is_err(), "a stopped export finished");
        let left: Vec<String> = std::fs::read_dir(&b).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(".olo-")).collect();
        assert!(left.is_empty(), "the GIF's video was left in the folder moved: {left:?}");
    }

    /// An export puts its file only into the folder it was made in: when
    /// that folder is moved away as the export runs, and another made
    /// under its path holds a file under the export's hidden name, the
    /// export fails, puts nothing in the new folder and leaves that file
    /// as it was, and the moved folder keeps nothing of it. Before, it
    /// looked at its own file in the moved folder, then moved the other
    /// folder's file into place by its path, as the export.
    #[test]
    fn an_export_puts_its_file_only_in_the_folder_it_was_made_in() {
        let scratch = tempfile::tempdir().unwrap();
        let (out, moved) = (scratch.path().join("out"), scratch.path().join("moved"));
        std::fs::create_dir(&out).unwrap();
        let src = two_shades(scratch.path());
        let theirs: &[u8] = b"another program's";
        let (edit, never) = (Edit { keep: vec![(0.0, 2.0)], mute: true, ..Edit::default() }, AtomicBool::new(false));
        let hidden = std::cell::RefCell::new(None);
        let made = export(&src, &out.join("e.mp4"), &edit, &Options { encoder: Choice::Cpu, ..Options::default() }, &never, &|_| {
            if hidden.borrow().is_some() {
                return;
            }
            let name = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).find(|n| n.to_string_lossy().starts_with(".olo-")).expect("the export made no hidden part");
            std::fs::rename(&out, &moved).unwrap();
            std::fs::create_dir(&out).unwrap();
            std::fs::write(out.join(&name), theirs).unwrap();
            *hidden.borrow_mut() = Some(name);
        });
        let name = hidden.into_inner().expect("the export said nothing of how far it was");
        assert!(made.is_err(), "the export was put into a folder it wasn't made in");
        assert!(!out.join("e.mp4").exists(), "another program's file was put in place as the export");
        assert_eq!(std::fs::read(out.join(&name)).unwrap(), theirs, "another program's file was moved or written into");
        let left: Vec<String> = std::fs::read_dir(&moved).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(".olo-")).collect();
        assert!(left.is_empty(), "the export left its file in the folder moved: {left:?}");
    }

    /// A path ending in `/` or `/.` names a folder, though
    /// `Path::file_name` tidies those away: an export to it is refused
    /// before anything is made, and the file the path would name without
    /// them is left as it was. So is one to “.”, “..”, “” or “/”. Before,
    /// an export to `Trip.mp4/` or `Trip.mp4/.` replaced Trip.mp4.
    #[test]
    fn an_export_to_a_path_ending_in_a_slash_replaces_nothing() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let src = two_shades(scratch.path());
        let trip = scratch.path().join("Trip.mp4");
        let original: &[u8] = b"a video of the person's own";
        std::fs::write(&trip, original).unwrap();
        let (edit, never) = (Edit { keep: vec![(0.0, 2.0)], mute: true, ..Edit::default() }, AtomicBool::new(false));
        let spelled = |tail: &[u8]| PathBuf::from(std::ffi::OsStr::from_bytes(&[trip.as_os_str().as_bytes(), tail].concat()));
        let folder = std::io::Error::from_raw_os_error(libc::EISDIR).to_string();
        for dst in [spelled(b"/"), spelled(b"/."), PathBuf::from("."), PathBuf::from(".."), PathBuf::new(), PathBuf::from("/")] {
            let made = export(&src, &dst, &edit, &Options { encoder: Choice::Cpu, ..Options::default() }, &never, &|_| {});
            assert!(made.as_ref().is_err_and(|e| e.ends_with(&folder)), "{dst:?}: {made:?}");
            assert_eq!(std::fs::read(&trip).unwrap(), original, "an export to {dst:?} replaced Trip.mp4");
        }
        let left: Vec<String> = std::fs::read_dir(scratch.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(".olo-")).collect();
        assert!(left.is_empty(), "the export left its file: {left:?}");
    }

    /// The permissions of what is at `path` (no link followed), special
    /// bits too.
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// What `dir`'s hidden files are called after their random part, and
    /// their permissions.
    fn hidden_in(dir: &Path) -> Vec<(String, u32)> {
        let names = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter_map(|n| Some((n.strip_prefix(".olo-")?.split_once('.')?.1.to_owned(), mode_of(&dir.join(&n))))).collect()
    }

    /// An export over a file keeps that file's permissions, and what it
    /// writes meanwhile is open to its owner alone: over a file kept from
    /// others, one made private while the export runs, and one a link
    /// leads to (the link is replaced, and its file left as it was).
    /// Before, the video was as open as any new file, while it was written
    /// and after.
    #[test]
    fn an_export_keeps_the_permissions_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt as _;
        let set = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        // The file's mode, what it is made while the export runs, whether
        // a link leads to it, and the export's mode. (No special bit is
        // given to another file.)
        let cases = [
            (0o600, None, false, 0o600),
            (0o400, None, false, 0o400),
            (0o664, None, false, 0o664),
            (0o755, None, false, 0o755),
            (0o4640, None, false, 0o640),
            (0o644, Some(0o600), false, 0o600),
            (0o600, None, true, 0o600),
        ];
        for (format, name, parts) in [(Format::Mp4, "e.mp4", &["part"][..]), (Format::Gif, "e.gif", &["part", "video.part"][..])] {
            for (was, made_meanwhile, linked, expected) in cases {
                let case = format!("{name} over {was:o}{}", if linked { ", by a link" } else { "" });
                let scratch = tempfile::tempdir().unwrap();
                let (src, dir, old) = (two_shades(scratch.path()), scratch.path().join("out"), scratch.path().join("old"));
                std::fs::create_dir(&dir).unwrap();
                let dst = dir.join(name);
                let file = if linked { &old } else { &dst };
                std::fs::write(file, b"a video of the person's own").unwrap();
                set(file, was);
                if linked {
                    std::os::unix::fs::symlink(&old, &dst).unwrap();
                }
                let (seen, meanwhile) = (std::cell::RefCell::new(std::collections::BTreeSet::new()), std::cell::Cell::new(made_meanwhile));
                let opts = Options { format, encoder: Choice::Cpu, ..Options::default() };
                export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|_| {
                    seen.borrow_mut().extend(hidden_in(&dir));
                    // (Once: the last it tells comes when it is in place.)
                    if let Some(mode) = meanwhile.take() {
                        set(&dst, mode);
                    }
                })
                .unwrap();
                let private: Vec<(String, u32)> = parts.iter().map(|p| ((*p).to_owned(), 0o600)).collect();
                assert_eq!(seen.into_inner().into_iter().collect::<Vec<_>>(), private, "{case}: what it wrote meanwhile");
                assert_eq!(mode_of(&dst), expected, "{case}: the export");
                assert!(std::fs::symlink_metadata(&dst).unwrap().is_file() && std::fs::metadata(&dst).unwrap().len() > 100, "{case}: the export isn't there");
                if linked {
                    assert_eq!((std::fs::read(&old).unwrap().as_slice(), mode_of(&old)), (&b"a video of the person's own"[..], was), "{case}: the file the link led to");
                }
            }
        }
    }

    /// An export over a file others can read isn't opened to them when it
    /// was stopped as it ended, or its hidden file or its folder was moved
    /// by then. A hidden file moved aside stays where it was put, and
    /// others could go on reading it.
    #[test]
    fn an_export_that_fails_as_it_ends_is_not_opened_to_others() {
        use std::os::unix::fs::PermissionsExt as _;
        let mut modes = Vec::new();
        for ending in ["stopped", "its file moved", "its folder moved"] {
            let scratch = tempfile::tempdir().unwrap();
            let at = |name: &str| scratch.path().join(name);
            let (src, dir, dst) = (two_shades(scratch.path()), at("out"), at("out/e.mp4"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(&dst, b"a video of the person's own").unwrap();
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o644)).unwrap();
            let (cancel, ended) = (AtomicBool::new(false), std::cell::Cell::new(false));
            let opts = Options { encoder: Choice::Cpu, ..Options::default() };
            let made = export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &cancel, &|p| {
                if p < 0.999 || ended.replace(true) {
                    return;
                }
                let part = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| *p != dst).expect("the export made no hidden part");
                // (A second name for it, to look at it by once it is gone.)
                std::fs::hard_link(&part, at("kept")).unwrap();
                match ending {
                    "stopped" => cancel.store(true, Ordering::Relaxed),
                    "its file moved" => std::fs::rename(&part, at("aside")).unwrap(),
                    _ => std::fs::rename(&dir, at("moved")).unwrap(),
                }
            });
            assert!(ended.get() && made.is_err(), "{ending}: {made:?}");
            modes.push((ending, mode_of(&at("kept"))));
        }
        assert_eq!(modes, [("stopped", 0o600), ("its file moved", 0o600), ("its folder moved", 0o600)]);
    }

    /// A GIF's video, which nothing but its export reads, is open to its
    /// owner alone under a new name too, and the export itself is as open
    /// as any new file there. Before, others could read that video while
    /// the GIF was made.
    #[test]
    fn a_gifs_video_part_is_private_and_a_new_export_is_not() {
        let scratch = tempfile::tempdir().unwrap();
        let src = two_shades(scratch.path());
        let plain = scratch.path().join("plain");
        File::create(&plain).unwrap();
        for (format, name) in [(Format::Mp4, "e.mp4"), (Format::Gif, "e.gif")] {
            let (dst, video) = (scratch.path().join(name), std::cell::RefCell::new(None));
            let opts = Options { format, encoder: Choice::Cpu, ..Options::default() };
            export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|_| {
                if let Some((_, mode)) = hidden_in(scratch.path()).into_iter().find(|(n, _)| n == "video.part") {
                    *video.borrow_mut() = Some(mode);
                }
            })
            .unwrap();
            assert_eq!(video.into_inner(), (format == Format::Gif).then_some(0o600), "{name}: its video");
            assert_eq!(mode_of(&dst), mode_of(&plain), "{name}: not as open as a new file");
        }
    }

    /// An export to the name of a folder, or of a link to one or to
    /// itself, is refused before any of the video is made, and what is
    /// there stays. Before, the whole video was made first, and then the
    /// folder refused it or the link was replaced.
    #[test]
    fn an_export_to_a_folder_or_a_link_to_one_is_refused_at_once() {
        let scratch = tempfile::tempdir().unwrap();
        let src = two_shades(scratch.path());
        let at = |name: &str| scratch.path().join(name);
        std::fs::create_dir(at("folder.mp4")).unwrap();
        std::os::unix::fs::symlink("folder.mp4", at("link.mp4")).unwrap();
        std::os::unix::fs::symlink("loop.mp4", at("loop.mp4")).unwrap();
        for (name, why) in [("folder.mp4", libc::EISDIR), ("link.mp4", libc::EISDIR), ("loop.mp4", libc::ELOOP)] {
            let begun = std::cell::Cell::new(false);
            let opts = Options { encoder: Choice::Cpu, ..Options::default() };
            let made = export(&src, &at(name), &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|_| begun.set(true));
            let why = std::io::Error::from_raw_os_error(why).to_string();
            assert!(made.as_ref().is_err_and(|e| e.ends_with(&why)), "{name}: {made:?}");
            assert!(!begun.get(), "{name}: the video was made first");
        }
        assert!(at("folder.mp4").is_dir() && at("link.mp4").is_dir() && at("loop.mp4").is_symlink());
        assert_eq!(hidden_in(scratch.path()), []);
    }

    /// An export that panics, in a decoder say, leaves none of its hidden
    /// files. Before, they stayed in the person's folder.
    #[test]
    fn an_export_that_panics_leaves_nothing() {
        for (format, name) in [(Format::Mp4, "e.mp4"), (Format::Gif, "e.gif")] {
            let scratch = tempfile::tempdir().unwrap();
            let src = two_shades(scratch.path());
            let opts = Options { format, encoder: Choice::Cpu, ..Options::default() };
            let ended = std::panic::catch_unwind(|| export(&src, &scratch.path().join(name), &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|_| panic!("a decoder's")));
            assert!(ended.is_err(), "{name}: the export didn't panic");
            assert_eq!(hidden_in(scratch.path()), [], "{name}");
        }
    }

    /// An export goes into a folder its user can write and search but not
    /// list (0300), as a path given with `--to` can be. Before, its hidden
    /// file's folder was opened to be read, which that folder refuses.
    #[test]
    fn an_export_goes_into_a_folder_it_can_write_but_not_list() {
        use std::os::unix::fs::PermissionsExt as _;
        /// The folder opened again, however the test ends.
        struct Shut<'a>(&'a Path);
        impl Drop for Shut<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        // SAFETY: no arguments, and it can't fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("not run: root can list any folder");
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let src = two_shades(scratch.path());
        let shut = scratch.path().join("shut");
        std::fs::create_dir(&shut).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o300)).unwrap();
        let _open_after = Shut(&shut);
        let (edit, never) = (Edit { keep: vec![(0.0, 2.0)], mute: true, ..Edit::default() }, AtomicBool::new(false));
        if let Err(why) = export(&src, &shut.join("e.mp4"), &edit, &Options { encoder: Choice::Cpu, ..Options::default() }, &never, &|_| {}) {
            panic!("an export into a folder it can't list failed: {why}");
        }
        assert!(std::fs::metadata(shut.join("e.mp4")).is_ok_and(|m| m.len() > 0), "the export isn't there");
    }

    /// An export reads one recording from start to end: the file its
    /// first look found, though another takes its name meanwhile. Each
    /// pass opened the name again, so a recording renamed over mid-export
    /// gave the export another video's chapters.
    #[test]
    fn an_export_reads_one_source_throughout() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let make = |name: &str, mark: &str| {
            let path = dir.join(name);
            let (w, h) = (64u32, 48u32);
            let mut enc = crate::H264::new(w, h, 30).unwrap();
            let mut mp4 = Mp4::create(&path, w, h, 1000).unwrap();
            for shade in [60u8, 180] {
                let (bits, key) = enc.encode(&vec![shade; (w * h * 4) as usize], w as usize * 4, Order::Bgra).unwrap();
                mp4.add(&bits, key, 1000).unwrap();
            }
            mp4.chapters(vec![(0, mark.to_owned())]);
            mp4.finish().unwrap();
            path
        };
        let (src, other) = (make("r.mp4", "of the recording"), make("other.mp4", "of another video"));
        let (dst, moved) = (dir.join("e.mp4"), std::sync::Once::new());
        let opts = Options { encoder: Choice::Cpu, ..Options::default() };
        export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|_| moved.call_once(|| std::fs::rename(&other, &src).unwrap())).unwrap();
        assert!(moved.is_completed());
        assert_eq!(marks_of(&dst), [(0.0, "of the recording".to_owned())]);
    }

    thread_local! {
        pub(super) static STOP_DURING_MODE_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn an_export_stopped_during_the_last_permission_check_keeps_the_previous_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let src = two_shades(dir);
        let dst = dir.join("e.mp4");
        std::fs::write(&dst, b"previous").unwrap();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600)).unwrap();
        let stop = AtomicBool::new(false);
        let opts = Options { encoder: Choice::Cpu, ..Options::default() };
        STOP_DURING_MODE_READ.set(true);
        let result = export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &stop, &|_| {});
        assert!(stop.load(Ordering::Relaxed));
        assert_eq!(result, Err("cancelled".into()));
        assert_eq!(std::fs::read(dst).unwrap(), b"previous");
        assert!(hidden_in(dir).is_empty());
    }

    /// When both names already lead to the same inode, rename succeeds
    /// and leaves both names in place.
    #[test]
    fn an_export_removes_its_hidden_name_when_the_destination_already_links_to_it() {
        use std::os::unix::fs::MetadataExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let src = two_shades(dir);
        let dst = dir.join("e.mp4");
        let opts = Options { encoder: Choice::Cpu, ..Options::default() };
        let linked = std::cell::Cell::new(false);
        let result = export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|_| {
            if !linked.replace(true) {
                let part = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).find(|p| p != &src).unwrap();
                std::fs::hard_link(part, &dst).unwrap();
            }
        });
        assert_eq!(result.unwrap().frames, 2);
        assert!(linked.get());
        assert!(hidden_in(dir).is_empty());
        assert_eq!(std::fs::metadata(dst).unwrap().nlink(), 1);
    }

    #[test]
    fn cleanup_leaves_a_symlink_to_the_export_at_the_old_hidden_name() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let part = Hidden::in_folder(dir, "part", Some(c"e.mp4")).unwrap();
        let hidden = dir.join(part.name.to_str().unwrap());
        part.put_as(c"e.mp4").unwrap();
        std::os::unix::fs::symlink("e.mp4", &hidden).unwrap();
        drop(part);
        assert_eq!(std::fs::read_link(hidden).unwrap(), Path::new("e.mp4"));
    }

    #[test]
    fn cleanup_leaves_the_export_moved_back_to_its_hidden_name_by_the_caller() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let src = two_shades(dir);
        let dst = dir.join("e.mp4");
        let opts = Options { encoder: Choice::Cpu, ..Options::default() };
        let hidden = std::cell::OnceCell::new();
        let published = std::cell::OnceCell::new();
        export(&src, &dst, &Edit { mute: true, ..Edit::default() }, &opts, &AtomicBool::new(false), &|progress| {
            let part = hidden.get_or_init(|| std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).find(|p| p != &src).unwrap());
            if dst.exists() {
                assert_eq!(progress, 1.0);
                assert!(!part.exists());
                published.set(std::fs::read(&dst).unwrap()).unwrap();
                std::fs::rename(&dst, part).unwrap();
            }
        })
        .unwrap();
        assert!(!dst.exists());
        assert_eq!(std::fs::read(hidden.get().unwrap()).unwrap(), published.into_inner().unwrap());
    }

    /// A Stop that comes as an export ends (its last picture told, the
    /// file being synced, a GIF's last step) puts nothing in place and
    /// leaves nothing behind. The export was put in place.
    #[test]
    fn a_cancel_at_the_end_publishes_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let src = two_shades(dir);
        for (format, name) in [(Format::Mp4, "e.mp4"), (Format::Gif, "e.gif")] {
            let cancel = AtomicBool::new(false);
            let opts = Options { format, encoder: Choice::Cpu, ..Options::default() };
            let made = export(&src, &dir.join(name), &Edit { mute: true, ..Edit::default() }, &opts, &cancel, &|p| {
                if p >= 0.999 {
                    cancel.store(true, Ordering::Relaxed);
                }
            });
            assert_eq!(made.map(|m| m.frames), Err("cancelled".to_owned()), "{name}");
            let left: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(left, ["r.mp4"], "{name}");
        }
    }

    /// A two-second video in `dir`, “r.mp4”: a dark second, then a light
    /// one.
    fn two_shades(dir: &Path) -> PathBuf {
        let src = dir.join("r.mp4");
        let (w, h) = (64u32, 48u32);
        let mut enc = crate::H264::new(w, h, 30).unwrap();
        let mut mp4 = Mp4::create(&src, w, h, 1000).unwrap();
        for shade in [60u8, 180] {
            let (bits, key) = enc.encode(&vec![shade; (w * h * 4) as usize], w as usize * 4, Order::Bgra).unwrap();
            mp4.add(&bits, key, 1000).unwrap();
        }
        mp4.finish().unwrap();
        src
    }

    /// Another program's file put under the export's hidden file whose
    /// name ends in `ending`, as the export runs: whether there was one.
    fn put_over_hidden(dir: &Path, ending: &str, theirs: &[u8]) -> bool {
        let hidden = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).find(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(".olo-") && name.ends_with(ending)
        });
        let Some(hidden) = hidden else { return false };
        let impostor = dir.join("impostor");
        std::fs::write(&impostor, theirs).unwrap();
        std::fs::rename(&impostor, hidden).unwrap();
        true
    }

    /// An export puts in place only the file it wrote, and makes a GIF
    /// only of the video it made: another program's file put under either
    /// hidden name meanwhile is never put in place, read or removed.
    /// Before, the part's name was moved into place whatever it held by
    /// then, and the GIF read its video back by name.
    #[test]
    fn an_export_publishes_and_reads_only_its_own_parts() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let src = two_shades(dir);
        let theirs: &[u8] = b"another program's";
        let (edit, never) = (Edit { keep: vec![(0.0, 2.0)], mute: true, ..Edit::default() }, AtomicBool::new(false));
        let opts = |format| Options { format, encoder: Choice::Cpu, ..Options::default() };
        let put = std::cell::Cell::new(false);
        let made = export(&src, &dir.join("e.mp4"), &edit, &opts(Format::Mp4), &never, &|_| {
            if !put.get() {
                put.set(put_over_hidden(dir, ".part", theirs));
            }
        });
        assert!(put.get(), "the export made no hidden part");
        assert!(made.is_err() && !dir.join("e.mp4").exists(), "another program's file was put in place as the export");
        let put = std::cell::Cell::new(false);
        export(&src, &dir.join("e.gif"), &edit, &opts(Format::Gif), &never, &|_| {
            if !put.get() {
                put.set(put_over_hidden(dir, ".video.part", theirs));
            }
        })
        .expect("the GIF wasn't made of the export's own video");
        assert!(put.get(), "the GIF's export made no hidden video");
        assert_eq!(&std::fs::read(dir.join("e.gif")).unwrap()[..3], b"GIF", "the export isn't a GIF");
        let left: Vec<Vec<u8>> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".olo-")).map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(left, [theirs, theirs], "another program's file was removed, or the export left one of its own");
    }

    /// The sound cut to the sample: a second of 440 Hz then a second of
    /// 880 Hz, half of each kept, comes out a second long, 440 then 880
    /// (where libfdk-aac is installed).
    #[test]
    fn the_sound_is_cut_to_the_sample() {
        use symphonia::core::{
            audio::SampleBuffer,
            codecs::{CODEC_TYPE_AAC, CodecParameters, DecoderOptions},
            formats::Packet,
        };
        let Ok(mut aac) = crate::aac::Aac::new(48_000, 2, 160_000) else { return eprintln!("no libfdk-aac here") };
        let dir = PathBuf::from(format!("/var/tmp/olo-export-sound-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (src, dst) = (dir.join("r.mp4"), dir.join("e.mp4"));
        let (w, h) = (64u32, 48u32);
        let mut enc = crate::H264::new(w, h, 30).unwrap();
        let mut mp4 = Mp4::create(&src, w, h, 1000).unwrap();
        mp4.with_sound(&aac.track(), 48_000, 160_000);
        mp4.mark_olo();
        for _ in 0..2 {
            let (bits, key) = enc.encode(&vec![128u8; (w * h * 4) as usize], w as usize * 4, Order::Bgra).unwrap();
            mp4.add(&bits, key, 1000).unwrap();
        }
        let tone = |n: usize| -> i16 {
            let f = if n < 48_000 { 440.0 } else { 880.0 };
            ((n as f32 / 48_000.0 * f * std::f32::consts::TAU).sin() * 8000.0) as i16
        };
        for f in 0..(2 * 48_000 / crate::aac::FRAME + 1) {
            let frame: Vec<i16> = (0..crate::aac::FRAME).flat_map(|i| [tone(f * crate::aac::FRAME + i); 2]).collect();
            if let Some(au) = aac.encode(&frame).unwrap() {
                mp4.add_sound(&au).unwrap();
            }
        }
        for au in aac.flush().unwrap() {
            mp4.add_sound(&au).unwrap();
        }
        mp4.finish().unwrap();
        let edit = Edit { keep: vec![(0.5, 1.0), (1.5, 2.0)], ..Edit::default() };
        let never = AtomicBool::new(false);
        let made = export(&src, &dst, &edit, &Options { encoder: Choice::Cpu, ..Options::default() }, &never, &|_| {}).unwrap();
        assert!(made.sound);
        // Olo's recording, and its export too, by their mark.
        assert!(crate::made_by_olo(&src) && crate::made_by_olo(&dst));
        // Its waveform: loud all through the source, but for the edges.
        let p = peaks(&src, 20, &never).unwrap().unwrap();
        assert!(p[2..18].iter().all(|&v| (0.15..0.4).contains(&v)), "{p:?}");
        // Decoded back, its priming cut as its edit list says.
        let delay = crate::trim::edit_starts(&dst).unwrap_or_default().get(&2).copied().unwrap_or(0) as usize;
        let f = File::open(&dst).unwrap();
        let size = f.metadata().unwrap().len();
        let mut r = mp4::Mp4Reader::read_header(BufReader::new(f), size).unwrap();
        let (&id, t) = r.tracks().iter().find(|(_, t)| t.track_type().ok() == Some(mp4::TrackType::Audio)).unwrap();
        let count = t.sample_count();
        let params = CodecParameters::new().for_codec(CODEC_TYPE_AAC).with_sample_rate(48_000).with_extra_data(vec![0x11, 0x90].into_boxed_slice()).clone();
        let mut dec = symphonia::default::get_codecs().make(&params, &DecoderOptions::default()).unwrap();
        let mut left: Vec<i16> = Vec::new();
        for i in 1..=count {
            let s = r.read_sample(id, i).unwrap().unwrap();
            let d = dec.decode(&Packet::new_from_slice(0, s.start_time, u64::from(s.duration), &s.bytes)).unwrap();
            let mut b = SampleBuffer::<i16>::new(d.capacity() as u64, *d.spec());
            b.copy_interleaved_ref(d);
            left.extend(b.samples().chunks_exact(2).map(|c| c[0]));
        }
        let left = &left[delay.min(left.len())..];
        assert!((47_000..50_100).contains(&left.len()), "{} samples", left.len());
        // Zero crossings a second, in the middle of each half: twice the
        // frequency.
        let crossings = |s: &[i16]| s.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count() as f32 * 48_000.0 / s.len() as f32 / 2.0;
        let (first, second) = (crossings(&left[4_000..20_000]), crossings(&left[28_000..44_000]));
        assert!((first - 440.0).abs() < 15.0, "{first} Hz, then {second} Hz");
        assert!((second - 880.0).abs() < 25.0, "{first} Hz, then {second} Hz");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video to try an editor on (`OLO_FIXTURE=PATH cargo test
    /// --release -p olo-video make_fixture -- --ignored`): 12 s at 30 a
    /// second, 640 × 400, a bar going across and the colour changing each
    /// 3 s, a tone rising each second, two marks.
    #[test]
    #[ignore]
    fn make_fixture() {
        let Some(path) = std::env::var_os("OLO_FIXTURE").map(PathBuf::from) else { return };
        let (w, h) = (640u32, 400u32);
        let mut enc = crate::H264::new(w, h, 30).unwrap();
        let mut mp4 = Mp4::create(&path, w, h, 1000).unwrap();
        let mut aac = crate::aac::Aac::new(48_000, 2, 160_000).ok();
        if let Some(a) = &aac {
            mp4.with_sound(&a.track(), 48_000, 160_000);
        }
        let colours = [[200u8, 80, 60], [60, 160, 90], [70, 90, 200], [190, 170, 60]];
        for f in 0..360u32 {
            let c = colours[(f / 90) as usize % 4];
            let bar = (f * 4) % w;
            let px: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    let (x, _) = (p % w, p / w);
                    if (bar..bar + 24).contains(&x) { [255, 255, 255, 255] } else { [c[2], c[1], c[0], 255] }
                })
                .collect();
            let (bits, key) = enc.encode(&px, w as usize * 4, Order::Bgra).unwrap();
            mp4.add(&bits, key, if f % 3 == 0 { 34 } else { 33 }).unwrap();
        }
        if let Some(a) = aac.as_mut() {
            for k in 0..(12 * 48_000 / crate::aac::FRAME + 2) {
                let frame: Vec<i16> = (0..crate::aac::FRAME)
                    .flat_map(|i| {
                        let n = k * crate::aac::FRAME + i;
                        let t = n as f32 / 48_000.0;
                        let f = 220.0 * (1.0 + (t as u32 % 12) as f32 / 6.0);
                        let loud = if (t as u32) % 4 == 3 { 0.1 } else { 0.4 };
                        let v = ((t * f * std::f32::consts::TAU).sin() * 32767.0 * loud) as i16;
                        [v, v]
                    })
                    .collect();
                if let Some(au) = a.encode(&frame).unwrap() {
                    mp4.add_sound(&au).unwrap();
                }
            }
            for au in a.flush().unwrap() {
                mp4.add_sound(&au).unwrap();
            }
        }
        mp4.chapters(vec![(2000, "Intro".into()), (7500, "Demo".into())]);
        mp4.finish().unwrap();
    }

    /// 4K60 clips to measure playing (`OLO_FIXTURE_DIR=DIR cargo test
    /// --release -p olo-video make_4k60 -- --ignored`): 10 s of 3840 ×
    /// 2160 at 60 a second, every frame different (a gradient sliding, bars
    /// crossing), as H.264, HEVC and AV1 through NVIDIA's encoder (those it
    /// opens).
    #[test]
    #[ignore]
    fn make_4k60() {
        let Some(dir) = std::env::var_os("OLO_FIXTURE_DIR").map(PathBuf::from) else { return };
        let (w, h) = (3840u32, 2160u32);
        // Ten seconds, or `OLO_SECONDS`.
        let seconds: u32 = std::env::var("OLO_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
        let mut frame = vec![0u8; (w * h * 4) as usize];
        for codec in [crate::Codec::H264, crate::Codec::Hevc, crate::Codec::Av1] {
            let Ok(mut enc) = Encoder::new(w, h, 60, Choice::Nvidia, codec) else {
                eprintln!("no NVENC for {}", codec.name());
                continue;
            };
            let path = dir.join(if seconds == 10 { format!("4k60-{}.mp4", codec.id()) } else { format!("4k60-{}-{seconds}s.mp4", codec.id()) });
            let mut mp4 = Mp4::create_for(&path, w, h, 60_000, enc.codec()).unwrap();
            for f in 0..seconds * 60 {
                for y in 0..h {
                    let row = &mut frame[(y * w * 4) as usize..((y + 1) * w * 4) as usize];
                    for (x, px) in row.chunks_exact_mut(4).enumerate() {
                        let [r, g, b] = pattern(x as u32, y, f, w, h);
                        px.copy_from_slice(&[b, g, r, 255]);
                    }
                }
                let (bits, key) = enc.encode(&frame, (w * 4) as usize, Order::Bgra).unwrap();
                mp4.add(&bits, key, 1000).unwrap();
            }
            mp4.finish().unwrap();
            eprintln!("made {}", path.display());
        }
    }

    /// Frame `f`'s pixel (x, y) of the 4K60 clips (RGB): a gradient
    /// sliding and bars crossing, every frame different.
    fn pattern(x: u32, y: u32, f: u32, w: u32, h: u32) -> [u8; 3] {
        let bar = ((x + f * 16) / 120) % 2 == 0 && ((y + f * 4) / 270) % 3 != 0;
        let g = (((x + f * 8) * 255 / w) % 256) as u8;
        if bar { [(y * 255 / h) as u8, 255 - g, g] } else { [g, (y * 200 / h) as u8, 40] }
    }

    /// The same frames as Y4M (4:2:0, BT.709 in its limited range) into
    /// `OLO_Y4M` (a FIFO), for an encoder of a format nothing here makes:
    /// VP9 through libvpx's vpxenc (`OLO_Y4M=FIFO OLO_SECONDS=60 cargo
    /// test --release -p olo-video make_4k60_y4m -- --ignored`, vpxenc
    /// reading the FIFO).
    #[test]
    #[ignore]
    fn make_4k60_y4m() {
        use std::io::Write;
        let Some(path) = std::env::var_os("OLO_Y4M") else { return };
        let (w, h) = (3840u32, 2160u32);
        let seconds: u32 = std::env::var("OLO_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
        let mut out = std::io::BufWriter::with_capacity(1 << 24, std::fs::OpenOptions::new().write(true).open(path).unwrap());
        writeln!(out, "YUV4MPEG2 W{w} H{h} F60:1 Ip A1:1 C420jpeg XCOLORRANGE=LIMITED").unwrap();
        let (cw, ch) = (w / 2, h / 2);
        let luma = |[r, g, b]: [u8; 3]| 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
        let mut planes = vec![0u8; (w * h + 2 * cw * ch) as usize];
        for f in 0..seconds * 60 {
            let (y_plane, chroma) = planes.split_at_mut((w * h) as usize);
            let (u_plane, v_plane) = chroma.split_at_mut((cw * ch) as usize);
            // (Rows in bands over the machine's threads.)
            let bands = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
            let per = ch.div_ceil(bands);
            std::thread::scope(|scope| {
                for ((ys, us), (vs, band)) in y_plane.chunks_mut((w * 2 * per) as usize).zip(u_plane.chunks_mut((cw * per) as usize)).zip(v_plane.chunks_mut((cw * per) as usize).zip(0..)) {
                    scope.spawn(move || {
                        for cy in 0..(us.len() as u32 / cw) {
                            for cx in 0..cw {
                                let (mut cb, mut cr) = (0.0, 0.0);
                                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                                    let (x, y) = (cx * 2 + dx, (band * per + cy) * 2 + dy);
                                    let rgb = pattern(x, y, f, w, h);
                                    let l = luma(rgb);
                                    ys[((cy * 2 + dy) * w + x) as usize] = (16.0 + l * 219.0 / 255.0).round() as u8;
                                    cb += (f32::from(rgb[2]) - l) / 1.8556;
                                    cr += (f32::from(rgb[0]) - l) / 1.5748;
                                }
                                us[(cy * cw + cx) as usize] = (128.0 + cb / 4.0 * 224.0 / 255.0).round() as u8;
                                vs[(cy * cw + cx) as usize] = (128.0 + cr / 4.0 * 224.0 / 255.0).round() as u8;
                            }
                        }
                    });
                }
            });
            out.write_all(b"FRAME\n").unwrap();
            out.write_all(&planes).unwrap();
        }
        out.flush().unwrap();
    }
}
