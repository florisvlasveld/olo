//! Pictures made small (a wallpaper's preview, a picture file's), decoded
//! and shrunk on a thread of their own in the order asked for, kept by
//! the file (its path and when it last changed) and size. A drawing asks
//! as it's made; while its picture isn't ready it draws without, and is
//! drawn again, alone, when the picture comes
//! (`Painter::paint_unfinished`).
//!
//! A notification's picture is another matter ([`covering`], [`carried`]:
//! the card of Deskbar's Inbox): its file is whatever its sender named,
//! so it is read only as the very file the notification came with
//! ([`open_file`]: a file of its own, opened without waiting, so a pipe
//! holds no worker), decoded within a bound ([`decode`]), and nothing of
//! it is looked at on the thread that draws.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc},
    time::SystemTime,
};

use olo_interface::{DragImage, Painter, RenderImage};
use olo_protocol::notifications::FileId;
use olo_sync::Mutex;

/// A file, the size asked for, and when the file last changed. A height
/// of 0: no bigger than the width on a side ([`thumbnail`]); else fitted
/// within that many pixels ([`fitted`]).
type Key = (PathBuf, u32, u32, Option<SystemTime>);

enum Slot {
    Loading,
    Ready(Option<Arc<RenderImage>>),
}

static CACHE: Mutex<Option<HashMap<Key, Slot>>> = Mutex::new(None);

/// What's told when a picture it asked for is made ([`thumbnail_soon`]).
type Again = Box<dyn FnOnce() + Send>;
static WAITING: Mutex<Vec<(Key, Again)>> = Mutex::new(Vec::new());

/// What the worker is asked for: a file's picture made small, or a
/// notification's ([`covering`]).
enum Job {
    File(Key),
    Note(NoteKey),
}

/// The worker's queue (the worker starts with the first picture asked
/// for).
fn loader() -> &'static Mutex<mpsc::Sender<Job>> {
    static LOADER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    LOADER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new().name("pictures".into()).spawn(move || {
            for job in rx {
                let key = match job {
                    Job::File(key) => key,
                    Job::Note(key) => {
                        let made = make_covering(&key.0, key.1, (key.2, key.3));
                        NOTES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(key, NoteSlot::Ready(made));
                        olo_interface::all_windows(|cx| cx.repaint_unfinished());
                        continue;
                    }
                };
                let img = if key.2 == 0 { make(&key.0, key.1) } else { make_fitted(&key.0, (key.1, key.2)) };
                {
                    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                    let map = c.get_or_insert_with(HashMap::new);
                    // (What the file held before is of no more use: one
                    // written every minute would fill the memory.)
                    if img.is_some() {
                        map.retain(|k, slot| matches!(slot, Slot::Loading) || (&k.0, k.1, k.2) != (&key.0, key.1, key.2));
                    }
                    map.insert(key.clone(), Slot::Ready(img));
                }
                // What was drawn without it is drawn again, and what
                // waits to hand it on is told.
                olo_interface::all_windows(|cx| cx.repaint_unfinished());
                let waiting: Vec<Again> = {
                    let mut w = WAITING.lock().unwrap_or_else(|e| e.into_inner());
                    let (mine, rest) = std::mem::take(&mut *w).into_iter().partition(|(k, _)| *k == key);
                    *w = rest;
                    mine.into_iter().map(|(_, again)| again).collect()
                };
                for again in waiting {
                    again();
                }
            }
        });
        Mutex::new(tx)
    })
}

/// The picture at `path` no bigger than `px` pixels on a side, its shape
/// kept, as the Interface Kit draws it (BGRA).
fn make(path: &Path, px: u32) -> Option<Arc<RenderImage>> {
    let (img, _) = olo_images::open(path).ok()?;
    let mut img = img.thumbnail(px, px).to_rgba8();
    for p in img.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(img)])))
}

/// The picture at `path`, `px` device pixels at most on a side, for what
/// `g` is painting: None while it's made (the drawing is made again
/// when it has been), or if it isn't a picture that can be read.
pub fn thumbnail(g: &mut Painter, path: &Path, px: u32) -> Option<Arc<RenderImage>> {
    get(g, path, (px, 0))
}

/// [`thumbnail`] for a view that hands its pictures on as it says what
/// it shows (a `ThumbnailPicker`'s choices), not a drawing: None while
/// it's made, and `again` is called once it has been, on the pictures'
/// thread (a view's `Cx::invalidator`, so it says what it shows again).
pub fn thumbnail_soon(path: &Path, px: u32, again: impl FnOnce() + Send + 'static) -> Option<Arc<RenderImage>> {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let key: Key = (path.to_owned(), px, 0, mtime);
    {
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = c.get_or_insert_with(HashMap::new);
        match map.get(&key) {
            Some(Slot::Ready(img)) => return img.clone(),
            Some(Slot::Loading) => {
                WAITING.lock().unwrap_or_else(|e| e.into_inner()).push((key, Box::new(again)));
                return None;
            }
            None => {}
        }
        if map.len() > 64 {
            map.retain(|_, s| matches!(s, Slot::Loading));
        }
        map.insert(key.clone(), Slot::Loading);
        WAITING.lock().unwrap_or_else(|e| e.into_inner()).push((key.clone(), Box::new(again)));
    }
    let _ = loader().lock().unwrap_or_else(|e| e.into_inner()).send(Job::File(key));
    None
}

/// The picture at `path` fitted whole within `place` device pixels, its
/// shape kept (to be centred there, a texture pixel to a device pixel):
/// resampled on its premultiplied colours (Lanczos made smaller,
/// Catmull-Rom made bigger), so one with clear corners (a person's round
/// picture) keeps clean edges. None while it's made (the drawing is made
/// again when it has been), or if it isn't a picture that can be read. A
/// file that was one, and is changed or being written, is drawn as it was
/// until the new picture is ready.
pub fn fitted(g: &mut Painter, path: &Path, place: (u32, u32)) -> Option<Arc<RenderImage>> {
    get(g, path, (place.0.max(1), place.1.max(1)))
}

/// [`fitted`]'s picture, made.
fn make_fitted(path: &Path, place: (u32, u32)) -> Option<Arc<RenderImage>> {
    let img = olo_images::open(path).ok()?.0.to_rgba8();
    let (sw, sh) = (img.width().max(1), img.height().max(1));
    let mut rgba = img.into_raw();
    premultiply(&mut rgba);
    let k = (place.0 as f32 / sw as f32).min(place.1 as f32 / sh as f32);
    let (w, h) = (((sw as f32 * k).round() as u32).max(1), ((sh as f32 * k).round() as u32).max(1));
    resampled(&rgba, (sw, sh), (w, h))
}

/// Straight RGBA made premultiplied, in place: what's resampled.
pub fn premultiply(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        if a < 255 {
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
    }
}

fn resampled_inner(rgba: &[u8], from: (u32, u32), to: (u32, u32), opaque: bool) -> Option<Arc<RenderImage>> {
    use std::cell::RefCell;
    use fast_image_resize::{
        FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
        images::{Image, ImageRef},
    };
    thread_local! {
        static RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
    }
    let ((sw, sh), (w, h)) = (from, to);
    let mut out = if (sw, sh) == (w, h) {
        rgba.to_vec()
    } else {
        let from = ImageRef::new(sw, sh, rgba, PixelType::U8x4).ok()?;
        let mut to = Image::new(w, h, PixelType::U8x4);
        let filter = if w > sw || h > sh { FilterType::CatmullRom } else { FilterType::Lanczos3 };
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter)).use_alpha(false);
        RESIZER.with(|cell| cell.borrow_mut().resize(&from, &mut to, &opts)).ok()?;
        to.into_vec()
    };
    // (Straight BGRA: as the Interface Kit draws it.)
    if opaque {
        for p in out.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
    } else {
        for p in out.as_chunks_mut::<4>().0 {
            let a = p[3];
            if a != 0 && a != 255 {
                let k = 255.0 / f32::from(a);
                for c in &mut p[..3] {
                    *c = (f32::from(*c) * k).round().min(255.0) as u8;
                }
            }
            p.swap(0, 2);
        }
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::from_raw(w, h, out)?)])))
}

/// Premultiplied RGBA pixels, `from` in size, resampled to `to` device
/// pixels (Lanczos made smaller; Catmull-Rom made bigger, as sharp to the
/// eye at a third of the cost), as a picture to draw a texel a device
/// pixel. Off the window's looper: it's milliseconds for a big one.
pub fn resampled(rgba: &[u8], from: (u32, u32), to: (u32, u32)) -> Option<Arc<RenderImage>> {
    resampled_inner(rgba, from, to, false)
}

/// Opaque RGBA pixels resampled to `to` device pixels with the same filter
/// choices as [`resampled`], skipping per-pixel alpha un-premultiplication.
pub fn resampled_opaque(rgba: &[u8], from: (u32, u32), to: (u32, u32)) -> Option<Arc<RenderImage>> {
    resampled_inner(rgba, from, to, true)
}

fn get(g: &mut Painter, path: &Path, (w, h): (u32, u32)) -> Option<Arc<RenderImage>> {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let key: Key = (path.to_owned(), w, h, mtime);
    let was;
    {
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = c.get_or_insert_with(HashMap::new);
        match map.get(&key) {
            Some(Slot::Ready(Some(img))) => return Some(img.clone()),
            Some(Slot::Ready(None)) => return before(map, &key),
            Some(Slot::Loading) => {
                g.paint_unfinished();
                return before(map, &key);
            }
            None => {}
        }
        was = before(map, &key);
        // A few dozen kept: previews come a handful at a time.
        if map.len() > 64 {
            map.retain(|_, s| matches!(s, Slot::Loading));
        }
        map.insert(key.clone(), Slot::Loading);
    }
    g.paint_unfinished();
    let _ = loader().lock().unwrap_or_else(|e| e.into_inner()).send(Job::File(key));
    was
}

/// The picture `key`'s file held before it last changed, for the same
/// place or one no bigger: what is drawn until the new one is made
/// ([`fitted`]). None once the file is gone.
fn before(map: &HashMap<Key, Slot>, key: &Key) -> Option<Arc<RenderImage>> {
    let (path, w, h, now) = key;
    if *h == 0 || now.is_none() {
        return None;
    }
    map.iter()
        .filter_map(|(k, slot)| match slot {
            Slot::Ready(Some(img)) if k.0 == *path && k.2 != 0 && k.3 != *now => Some((k.3, img)),
            _ => None,
        })
        .filter(|(_, img)| {
            let size = img.size(0);
            i32::from(size.width) as u32 <= *w && i32::from(size.height) as u32 <= *h
        })
        .max_by_key(|(at, img)| (*at, i32::from(img.size(0).width)))
        .map(|(_, img)| img.clone())
}

/// A picture from pixels already as the Interface Kit draws them, BGRA
/// (`w` × `h`: a captured screen's frame, shrunk), to draw as it is.
pub fn from_bgra(w: u32, h: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    Some(Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::from_raw(w, h, bgra)?)])))
}

/// The file at `path`, opened to be read, if it's a file of its own (not
/// a pipe or a device, which could keep whoever opens it waiting for
/// ever: it's opened without waiting, and looked at as opened) and,
/// where `id` says, the very file a notification came with (whatever has
/// its name since). What's read from it is that file's.
pub fn open_file(path: impl AsRef<Path>, id: Option<FileId>) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    let m = file.metadata().ok()?;
    (m.is_file() && id.is_none_or(|id| FileId::of_meta(&m) == id)).then_some(file)
}

/// The most a picture read from a file a notification named takes,
/// decoded (bytes): a 64 megapixel one.
pub const DECODED_MOST: u64 = 256 << 20;

/// The picture in `file`, by what it holds (not its name), if it takes
/// no more than [`DECODED_MOST`] decoded.
pub fn decode(file: std::fs::File) -> Option<image::DynamicImage> {
    decode_within(std::io::BufReader::new(file), DECODED_MOST)
}

/// The picture `r` holds if it takes no more than `most` bytes as it's
/// decoded and as straight RGBA too (what's made of it: four bytes a
/// pixel, whatever it holds, so a grey one takes four times what it did
/// decoded): both told by its header, before any of it is decoded.
pub fn decode_within(r: impl std::io::BufRead + std::io::Seek, most: u64) -> Option<image::DynamicImage> {
    decoded(image::ImageReader::new(r).with_guessed_format().ok()?, most)
}

/// The picture `bytes` hold where they are a PNG or a JPEG, and it takes no more than
/// `most` bytes as it's decoded and as straight RGBA (as [`decode_within`]). Which it is is
/// read from its first bytes before any decoder is made, and no other format's decoder is
/// ever given them, whatever the build has (the workspace's `image` has every one Rex and
/// Screenshot use): for bytes from somewhere else, an agent's pin's.
pub fn decode_only(bytes: &[u8], most: u64) -> Option<image::DynamicImage> {
    let format = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        image::ImageFormat::Png
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        image::ImageFormat::Jpeg
    } else {
        return None;
    };
    decoded(image::ImageReader::with_format(std::io::Cursor::new(bytes), format), most)
}

fn decoded<R: std::io::BufRead + std::io::Seek>(mut r: image::ImageReader<R>, most: u64) -> Option<image::DynamicImage> {
    use image::ImageDecoder as _;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(most);
    r.limits(limits);
    let decoder = r.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    let rgba = u64::from(w).checked_mul(u64::from(h)).and_then(|n| n.checked_mul(4));
    if decoder.total_bytes() > most || rgba.is_none_or(|b| b > most) {
        return None;
    }
    image::DynamicImage::from_decoder(decoder).ok()
}

/// A notification's picture file as it came, and the device pixels its
/// picture is to fill.
type NoteKey = (PathBuf, FileId, u32, u32);

/// A notification's picture, made: filling its place, and the whole of
/// it small (straight RGBA, [`CARRIED_MOST`] pixels at most on its long
/// side), from which what a drag of it carries is made ([`carried`]).
#[derive(Clone)]
struct NoteMade {
    shown: Arc<RenderImage>,
    whole: Arc<image::RgbaImage>,
}

enum NoteSlot {
    Loading,
    /// (None: not the file its notification came with any more, or not a
    /// picture that can be read.)
    Ready(Option<NoteMade>),
}

static NOTES: Mutex<Option<HashMap<NoteKey, NoteSlot>>> = Mutex::new(None);
/// How many are kept: a card's, at a scale or two.
const NOTES_KEPT: usize = 16;
/// The long side of the whole picture kept for a drag: what a drag
/// carries is 128 points at most, at 3× at most.
const CARRIED_MOST: u32 = 384;

/// A notification's picture, for a place it fills ([`covering`]).
pub enum Small {
    /// Being made: drawn again when it has been.
    Soon,
    Is(Arc<RenderImage>),
    /// Its file is gone, is another's now, or holds no picture.
    Not,
}

/// The picture in the file `path` that is `id` (the file a notification
/// came with), made to fill `place` device pixels: its middle, as wide
/// for its height as the place, resampled exactly (a texture pixel to a
/// device pixel). For what `g` is painting: [`Small::Soon`] while it's
/// made, on the pictures' thread, the drawing made again when it has
/// been. Nothing of the file is looked at here: kept by the path, the
/// file's identity and the place.
pub fn covering(g: &mut Painter, path: &Path, id: FileId, place: (u32, u32)) -> Small {
    let key: NoteKey = (path.to_owned(), id, place.0.max(1), place.1.max(1));
    {
        let mut c = NOTES.lock().unwrap_or_else(|e| e.into_inner());
        let map = c.get_or_insert_with(HashMap::new);
        match map.get(&key) {
            Some(NoteSlot::Ready(Some(made))) => return Small::Is(made.shown.clone()),
            Some(NoteSlot::Ready(None)) => return Small::Not,
            Some(NoteSlot::Loading) => {
                g.paint_unfinished();
                return Small::Soon;
            }
            None => {}
        }
        if map.len() >= NOTES_KEPT {
            map.retain(|_, s| matches!(s, NoteSlot::Loading));
        }
        map.insert(key.clone(), NoteSlot::Loading);
    }
    g.paint_unfinished();
    let _ = loader().lock().unwrap_or_else(|e| e.into_inner()).send(Job::Note(key));
    Small::Soon
}

/// What a drag of that picture carries under the pointer
/// ([`dnd::picture_of`](crate::dnd::picture_of): the picture itself,
/// small, a line round it as its notification's banner's drag has), for
/// a window at `scale`: from the picture [`covering`] made, so None
/// until it has shown.
pub fn carried(path: &Path, id: FileId, scale: f32) -> Option<DragImage> {
    let edge = olo_theme::tint(crate::theme::palette().panel_background, 1.25);
    let whole = {
        let c = NOTES.lock().unwrap_or_else(|e| e.into_inner());
        c.as_ref()?.iter().find_map(|(k, slot)| match slot {
            NoteSlot::Ready(Some(made)) if k.0 == path && k.1 == id => Some(made.whole.clone()),
            _ => None,
        })?
    };
    crate::dnd::picture_of(&whole, scale, edge)
}

/// [`covering`]'s picture, made.
fn make_covering(path: &Path, id: FileId, place: (u32, u32)) -> Option<NoteMade> {
    let img = decode(open_file(path, Some(id))?)?.into_rgba8();
    let (sw, sh) = (img.width(), img.height());
    if sw == 0 || sh == 0 {
        return None;
    }
    // Its middle, as wide for its height as the place.
    let want = place.0 as f32 / place.1 as f32;
    let (cw, ch) = if sw as f32 / sh as f32 > want { (((sh as f32 * want).round() as u32).clamp(1, sw), sh) } else { (sw, ((sw as f32 / want).round() as u32).clamp(1, sh)) };
    let mut middle = image::imageops::crop_imm(&img, (sw - cw) / 2, (sh - ch) / 2, cw, ch).to_image().into_raw();
    premultiply(&mut middle);
    let shown = resampled(&middle, (cw, ch), place)?;
    let whole = if sw.max(sh) > CARRIED_MOST {
        // (Its shape kept.)
        let k = CARRIED_MOST as f32 / sw.max(sh) as f32;
        image::imageops::thumbnail(&img, ((sw as f32 * k).round() as u32).max(1), ((sh as f32 * k).round() as u32).max(1))
    } else {
        img
    };
    Some(NoteMade { shown, whole: Arc::new(whole) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A notification's picture for its card: the middle of it, filling
    /// the place exactly and not squeezed into it (a wide screenshot in a
    /// square place shows its middle: here the seam between its red and
    /// blue halves, half of each); and only the file the notification
    /// came with: another given its name since makes none (the card then
    /// shows no picture, and hands nothing on).
    #[test]
    fn a_notes_picture_fills_its_place_from_the_file_it_came_with() {
        let dir = crate::test_dir::new("kit-covering-");
        let path = dir.path().join("screenshot1.png");
        image::RgbaImage::from_fn(400, 100, |x, _| if x < 200 { image::Rgba([255, 0, 0, 255]) } else { image::Rgba([0, 0, 255, 255]) }).save(&path).unwrap();
        let id = FileId::of(&path).unwrap();
        let made = make_covering(&path, id, (40, 40)).expect("made");
        assert_eq!(made.shown.size(0), olo_interface::size(olo_interface::DevicePixels(40), olo_interface::DevicePixels(40)));
        // (BGRA: red at its left edge, blue at its right.)
        let px = made.shown.as_bytes(0).unwrap();
        let at = |x: usize, y: usize| &px[(y * 40 + x) * 4..(y * 40 + x) * 4 + 4];
        assert_eq!((at(2, 20), at(37, 20)), (&[0, 0, 255, 255][..], &[255, 0, 0, 255][..]));
        // (The whole of it kept small, for what a drag carries.)
        assert_eq!((made.whole.width(), made.whole.height()), (384, 96));
        // Deleted, and another taken under its name.
        std::fs::rename(&path, dir.path().join("trashed.png")).unwrap();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 255, 0, 255])).save(&path).unwrap();
        assert!(make_covering(&path, id, (40, 40)).is_none());
    }
}
