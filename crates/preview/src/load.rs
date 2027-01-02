//! Reading a file for Quick Look, on a worker thread. Every format is
//! decoded here, in process: no helper programs.

use std::{
    fs::{File, Metadata},
    io::{self, BufRead, BufReader, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{archive, doc, media, pdf, text};
use olo_kit_base::files::{self as fs, Kind};
use resvg::usvg::{self, ImageHrefResolver, ImageKind};
use sha2::{Digest, Sha256};

use crate::{Bitmap, Item, edit::Leaf};

/// Largest image side kept for display, in pixels. Bigger images are
/// scaled down as they are decoded (a 48-megapixel photo would otherwise
/// cost 200 MB of texture for no visible gain).
pub const MAX_IMAGE: u32 = 3200;
/// The same for a zoomable view (Viewer): GPUs' usual texture limit, so
/// most photos are shown pixel for pixel at 100%.
pub const MAX_ZOOMABLE: u32 = 8192;

pub type Image = Arc<Bitmap>;

/// Join the description and count with the separator used in the window's language.
pub(crate) fn counted(kind: &str, count: &str) -> String {
    use olo_kit_base::words;
    words::fill(words::tr_keyed("List join: {}, {}", "{}, {}"), &[&kind, &count])
}

/// What a preview shows.
pub enum Body {
    /// `full` is the picture's own size in pixels (the image may have
    /// been scaled down to fit a texture).
    Image {
        image: Image,
        full: [f32; 2],
        note: String,
    },
    /// A PDF: pages arrive one by one (`Update::Page`).
    /// `want` asks the worker to render a page (it answers with
    /// `Update::Page`).
    Pages {
        pages: Vec<Option<Image>>,
        page_size: (f32, f32),
        note: String,
        want: std::sync::mpsc::Sender<usize>,
        /// Every page is shown, one under another, scrolled through (a
        /// presentation's slides); else the first (a PDF's: its pages
        /// are the Viewer's).
        every: bool,
        /// Each page's words, for agents (a slide's text; empty: none
        /// said).
        words: Vec<String>,
        /// Requested pixels for the next render. Slides pack the width
        /// in the high half and height in the low half. A PDF takes the
        /// long side. Zero leaves the size to the loader.
        px: Arc<std::sync::atomic::AtomicU64>,
    },
    Text(text::Text),
    /// Formatted documents: Markdown, Word, OpenDocument, PowerPoint.
    Rich {
        blocks: Vec<doc::Block>,
        note: String,
    },
    /// Spreadsheets and CSV: each sheet's rows.
    Table {
        sheets: Vec<(String, crate::table::Rows)>,
        /// The note explains the search limit when a CSV or TSV has more rows.
        limited: bool,
        note: String,
    },
    /// Folders and archives.
    Listing {
        items: Vec<archive::Item>,
        note: String,
    },
    Media(media::Media),
    Font {
        data: Arc<Vec<u8>>,
        note: String,
    },
    /// Nothing more to show than the icon and facts.
    Card {
        note: String,
    },
}

/// A picture and the file version that supplied its pixels.
pub struct FilePicture {
    pub image: Image,
    pub full: [f32; 2],
    pub note: String,
    pub source: PictureStamp,
    /// The decoder's format and original pixels before resizing. An SVG has its own drawing size.
    pub raster: Option<(String, [u32; 2])>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PictureStamp {
    pub(crate) leaf: Leaf,
    file: fs::Identity,
    changed: (i64, i64),
    linked_images: Option<[u8; 32]>,
}

impl PictureStamp {
    /// The file the picture was read from, as it was then.
    pub fn file(&self) -> fs::Identity {
        self.file
    }
}

pub enum Update {
    Body(Body),
    Picture(FilePicture),
    /// PDF page `n` (0-based) is ready.
    Page(usize, Image),
    /// Syntax colouring for the text already shown.
    Highlighted(text::Text),
    Failed(String),
}

pub type Send<'a> = &'a mut dyn FnMut(Update);

/// Load `entry`, posting what is found to `send` (several times for
/// documents that stream in). Stops early once `cancel` is set.
/// What a view wants of pictures: their longest side at most (the
/// views resample them exactly to the size they're shown at).
#[derive(Clone, Copy, Debug)]
pub struct Want {
    pub max_image: u32,
}

/// Whether `entry` is shown as a picture (`load`'s choice: a drawing by
/// its name, else a picture by its kind), without reading it: its
/// window's menus are a picture's, shown or not.
pub fn shown_as_picture(entry: &Item) -> bool {
    let ext = entry.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    !entry.is_dir && (matches!(ext.as_str(), "svg" | "svgz") || entry.kind == Kind::Image)
}

pub fn load(entry: &Item, want: Want, cancel: &Arc<AtomicBool>, send: Send) {
    let Want { max_image } = want;
    let ext = entry.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let name = entry.name.to_lowercase();
    let result = if entry.is_dir {
        archive::folder(&entry.path, cancel).map(Update::Body)
    } else {
        match (entry.kind, ext.as_str()) {
            (_, "svg" | "svgz") => svg(&entry.path, max_image / 2),
            (_, "pdf") => return pdf::load(&entry.path, cancel, send),
            (_, "pptx" | "ppsx" | "potx") => return crate::pptx::load(&entry.path, cancel, send),
            _ if crate::slides::presents(&entry.path) => doc::markdown_while(&entry.path, cancel),
            (_, "docx" | "odt" | "rtf" | "odp") => doc::office_while(&entry.path, &ext, cancel),
            (_, "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "csv" | "tsv") => doc::table(&entry.path, &ext),
            (_, "ttf" | "otf" | "ttc" | "otc") => font(&entry.path),
            (Kind::Image, _) => image(&entry.path, max_image),
            (Kind::Audio, _) | (_, "opus" | "aiff" | "aif" | "caf" | "alac" | "wma" | "mka") => media::audio(&entry.path),
            (Kind::Video, _) => media::video(&entry.path, cancel),
            (Kind::Archive, _) | (_, "jar" | "apk" | "epub" | "whl" | "crate") => archive::archive(&entry.path, &name, cancel),
            _ => {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                match open_text(&entry.path) {
                    Ok(Some(reader)) => return text::load_from(&entry.path, reader, cancel, send),
                    Ok(None) => Ok(Update::Body(Body::Card { note: entry.kind.display_name().into() })),
                    Err(why) => Err(why),
                }
            }
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    send(result.unwrap_or_else(Update::Failed));
}

const TEXT_PROBE_BYTES: usize = 8192;

/// Keep the opened file and the bytes inspected so the loader reads the
/// same text even if the name is replaced.
fn open_text(path: &Path) -> Result<Option<BufReader<File>>, String> {
    let Ok((file, _)) = open_regular_file(path) else { return Ok(None) };
    let mut reader = BufReader::with_capacity(TEXT_PROBE_BYTES, file);
    let prefix = reader.fill_buf().map_err(|e| io_failure(path, &e))?;
    // What was read can end partway through a UTF-8 character: a full
    // buffer, a read cut short (a network file system's), or a file that
    // ends in one (shown with U+FFFD, as any text is).
    let text = !prefix.contains(&0)
        && match std::str::from_utf8(prefix) {
            Ok(_) => true,
            Err(e) => e.error_len().is_none(),
        };
    Ok(text.then_some(reader))
}

pub fn color_image(rgba: image::RgbaImage) -> Image {
    let size = [rgba.width() as usize, rgba.height() as usize];
    Arc::new(Bitmap::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// The most of a drawing's XML (an SVGZ's as it unpacks too) or a font
/// read to show it: past this it's too big to show, said so, rather than
/// held whole by the window showing it (review, 2026-11-28).
const DRAWING_LIMIT: u64 = 64 << 20;
const FONT_LIMIT: u64 = 64 << 20;

/// Open `path` and check that the resulting descriptor is a regular file.
pub(crate) fn open_regular_file(path: &Path) -> Result<(File, Metadata), String> {
    open_held_regular_file(path).map(|(file, metadata, _)| (file, metadata))
}

/// [`open_regular_file`], and the entry it opened, held for the readers
/// that come after of that same file (a player's, through
/// [`crate::input::Input::held`]).
pub(crate) fn open_held_regular_file(path: &Path) -> Result<(File, Metadata, File), String> {
    let failure = |e: io::Error| if e.kind() == io::ErrorKind::Unsupported { e.to_string() } else { io_failure(path, &e) };
    let (entry, metadata) = regular_entry(path).map_err(failure)?;
    Ok((reopen_regular_file(&entry).map_err(failure)?, metadata, entry))
}

pub(crate) fn open_regular_file_io(path: &Path) -> io::Result<(File, Metadata)> {
    // Keep the entry alive until we have a readable handle to that same inode.
    let (entry, metadata) = regular_entry(path)?;
    Ok((reopen_regular_file(&entry)?, metadata))
}

/// The regular file at `path`, held but not opened for reading: O_PATH
/// resolves the name without invoking a device's open routine.
/// [`reopen_regular_file`] reads it.
pub(crate) fn regular_entry(path: &Path) -> io::Result<(File, Metadata)> {
    let entry = File::options().read(true).custom_flags(libc::O_PATH).open(path)?;
    let metadata = entry.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, olo_kit_base::words::tr("This isn’t a file that can be shown.")));
    }
    Ok((entry, metadata))
}

/// Open a verified, still-held regular file with a fresh read position.
pub(crate) fn reopen_regular_file(file: &File) -> io::Result<File> {
    File::options().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// A snapshot for a decoder that needs the whole document as a slice.
/// Large files stay on disk in a private copy. Mapping the original
/// would let a writer truncating it crash the decoder.
pub enum DocumentBytes {
    Memory(Vec<u8>),
    Disk(memmap2::Mmap),
}

impl AsRef<[u8]> for DocumentBytes {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::Disk(map) => map,
        }
    }
}

/// Read through one regular file descriptor. Viewer gets its identity
/// before reading so it can track changes while the PDF opens.
pub fn read_document(path: &Path, found: impl FnOnce(Metadata), cancelled: impl Fn() -> bool) -> Result<(DocumentBytes, fs::Identity), String> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    const MEMORY: u64 = 64 << 20;
    let (mut file, meta) = open_regular_file(path)?;
    let id = fs::Identity::of(&meta);
    found(meta);
    // Some virtual files report zero even when they contain data.
    let limit = if id.size == 0 { isize::MAX as u64 } else { id.size };
    let mut read = || -> io::Result<DocumentBytes> {
        if limit > isize::MAX as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut bytes = Vec::new();
        let mut copy = None;
        let mut read = 0;
        loop {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut part = Read::by_ref(&mut file).take((limit - read + 1).min(4 << 20));
            let n = if (1..=MEMORY).contains(&id.size) || (id.size == 0 && read < MEMORY) {
                part.read_to_end(&mut bytes)? as u64
            } else {
                if copy.is_none() {
                    let mut draft = olo_xdg::scratch_file()?;
                    draft.set_permissions(std::fs::Permissions::from_mode(0o400))?;
                    draft.write_all(&bytes)?;
                    bytes = Vec::new();
                    copy = Some(draft);
                }
                io::copy(&mut part, copy.as_mut().unwrap())?
            };
            read += n;
            if read > limit || (id.size == 0 && file.metadata()?.len() != 0) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if n == 0 {
                break;
            }
        }
        if fs::Identity::of(&file.metadata()?) != id {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let Some(copy) = copy else { return Ok(DocumentBytes::Memory(bytes)) };
        let meta = copy.metadata()?;
        if !meta.is_file() || meta.nlink() != 0 || meta.mode() & 0o377 != 0 || meta.len() != read {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: scratch_file creates an unnamed O_TMPFILE. Nothing
        // else has the descriptor. Its only writer closes here and the
        // kernel frees the file with the last mapping, or on error.
        unsafe { memmap2::Mmap::map(&copy) }.map(DocumentBytes::Disk)
    };
    read().map(|bytes| (bytes, id)).map_err(|e| io_failure(path, &e))
}

/// The opened, nonempty file expected by image, drawing and font decoders.
fn open_file(path: &Path) -> Result<File, String> {
    let (file, metadata) = open_regular_file(path)?;
    if metadata.len() == 0 {
        return Err(olo_kit_base::words::tr("This file is empty.").to_owned());
    }
    Ok(file)
}

/// What `from` holds, `limit` bytes at most: None past that (the first
/// byte over it is as far as it's read).
fn read_capped(from: impl Read, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    from.take(limit.saturating_add(1)).read_to_end(&mut out)?;
    Ok((out.len() as u64 <= limit).then_some(out))
}

/// Whether the picture decoder tells `path`'s format by its name's
/// extension only (a TGA has no mark of its own; a Telegram sticker is
/// gzipped Lottie): decoded by name, the rest by the file opened.
fn told_by_name(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("tga") || e.eq_ignore_ascii_case("tgs"))
}

/// What's said of a file that couldn't be read, by why, in plain words:
/// gone, not the person's to read, or else unreadable (the error itself
/// to the log).
pub(crate) fn io_failure(path: &Path, e: &std::io::Error) -> String {
    use olo_kit_base::words::tr;
    use std::io::ErrorKind;
    tracing::info!("preview {}: {e}", path.display());
    match e.kind() {
        ErrorKind::NotFound => tr("This file is no longer there."),
        ErrorKind::PermissionDenied => tr("You don’t have permission to open this file."),
        _ => tr("This file can’t be read."),
    }
    .to_owned()
}

/// What's said of an image the decoder couldn't show, from what it
/// said (`error`, to the log), in plain words, never its own (which can
/// be its structs: "This image can't be read (Format error decoding Png:
/// ChunkType {...", cut off there: QA, 2026-11-28): the file gone or not
/// the person's to read as it was opened (the decoder's own open said
/// so: the file isn't opened again to ask, which could wait on a FIFO put
/// there since, or say what another file is), a kind of image that can't
/// be read, one too big, or (whatever else stopped it) a damaged file.
fn image_failure(path: &Path, error: &str) -> String {
    use olo_kit_base::words::tr;
    tracing::info!("image {}: {error}", path.display());
    let e = error.to_lowercase();
    let said = if e.contains("no such file") {
        tr("This file is no longer there.")
    } else if e.contains("permission denied") {
        tr("You don’t have permission to open this file.")
    // (The image crate's words for a format it has no decoder for, or
    // can't tell.)
    } else if ["not supported", "unsupported", "could not be determined", "not recognized"].iter().any(|w| e.contains(w)) {
        tr("This kind of image can’t be shown.")
    } else if e.contains("limit") || e.contains("too large") || e.contains("memory") {
        tr("This image is too big to show.")
    } else {
        tr("This image file is damaged and can’t be opened.")
    };
    said.to_owned()
}

/// A turn replaces the final entry, even when it is a link. Hold that
/// entry at open. For a link, check it again after opening its target.
fn open_picture(path: &Path) -> Result<(File, Leaf), String> {
    let failure = |e: io::Error| io_failure(path, &e);
    let entry = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path).map_err(failure)?;
    let meta = entry.metadata().map_err(failure)?;
    let id = fs::Identity::of(&meta);
    if meta.is_symlink() {
        let file = open_file(path)?;
        if Leaf::at(path).ok() != Some(Leaf::Link(id)) {
            return Err(picture_changed(path));
        }
        return Ok((file, Leaf::Link(id)));
    }
    if !meta.is_file() {
        return Err(olo_kit_base::words::tr("This isn’t a file that can be shown.").to_owned());
    }
    if meta.len() == 0 {
        return Err(olo_kit_base::words::tr("This file is empty.").to_owned());
    }
    Ok((reopen_regular_file(&entry).map_err(failure)?, Leaf::File(id)))
}

fn picture_stamp(file: &File, path: &Path, leaf: Leaf) -> Result<PictureStamp, String> {
    let meta = file.metadata().map_err(|e| io_failure(path, &e))?;
    let file = fs::Identity::of(&meta);
    if matches!(leaf, Leaf::File(id) if id != file) {
        return Err(picture_changed(path));
    }
    Ok(PictureStamp { leaf, file, changed: (meta.ctime(), meta.ctime_nsec()), linked_images: None })
}

fn check_picture_stamp(file: &File, path: &Path, before: PictureStamp) -> Result<(), String> {
    if picture_stamp(file, path, before.leaf)? != before {
        return Err(picture_changed(path));
    }
    Ok(())
}

fn picture_changed(path: &Path) -> String {
    io_failure(path, &std::io::Error::new(std::io::ErrorKind::InvalidData, "picture changed while reading"))
}

/// Read a second copy only for a picture that benefits from more pixels.
#[cfg(feature = "kit")]
pub(crate) fn sharper(path: &Path, drawing: bool) -> Option<FilePicture> {
    let loaded = if drawing { svg(path, MAX_ZOOMABLE / 2) } else { image(path, MAX_ZOOMABLE) };
    match loaded.ok()? {
        Update::Picture(picture) => Some(picture),
        _ => None,
    }
}

fn image(path: &Path, max: u32) -> Result<Update, String> {
    image_from(open_picture(path)?, path, max)
}

/// Decode the same GIF whose file identity the caller checked.
#[cfg(feature = "kit")]
pub(crate) fn recording_gif(file: File, metadata: &Metadata, path: &Path) -> Result<Update, String> {
    image_from((file, Leaf::File(fs::Identity::of(metadata))), path, MAX_ZOOMABLE)
}

fn image_from((file, leaf): (File, Leaf), path: &Path, max: u32) -> Result<Update, String> {
    let source = picture_stamp(&file, path, leaf)?;
    let name = if told_by_name(path) { path } else { Path::new("") };
    // (A photo wider than sRGB kept in Display P3: shown whole in a window
    // drawing in P3, Viewer's; converted as drawn in any other.)
    let (img, kind, p3) = olo_images::open_wide_file(&file, name).map_err(|e| image_failure(path, &e))?;
    check_picture_stamp(&file, path, source)?;
    drop(file);
    let (w, h) = (img.width(), img.height());
    let img = if w.max(h) > max { img.resize(max, max, image::imageops::FilterType::Triangle) } else { img };
    let size = [img.width() as usize, img.height() as usize];
    let image = Arc::new(Bitmap::from_rgba_unmultiplied(size, img.to_rgba8().as_raw()).in_p3(p3));
    Ok(Update::Picture(FilePicture { image, full: [w as f32, h as f32], note: format!("{kind} image, {w} × {h}"), source, raster: Some((kind, [w, h])) }))
}

fn svg(path: &Path, max: u32) -> Result<Update, String> {
    use olo_kit_base::words::tr;
    let too_big = || tr("This drawing is too big to show.").to_owned();
    let (file, leaf) = open_picture(path)?;
    let source = picture_stamp(&file, path, leaf)?;
    let data = read_capped(&file, DRAWING_LIMIT).map_err(|e| io_failure(path, &e))?.ok_or_else(too_big)?;
    check_picture_stamp(&file, path, source)?;
    // (Said plainly, as the rest; the decompressor's and the parser's own
    // words to the log. Unpacked no further than the limit too.)
    let data = if data.starts_with(&[0x1f, 0x8b]) {
        read_capped(flate2::read::GzDecoder::new(&data[..]), DRAWING_LIMIT)
            .map_err(|e| {
                tracing::info!("drawing {}: {e}", path.display());
                tr("This drawing is damaged and can’t be opened.").to_owned()
            })?
            .ok_or_else(too_big)?
    } else {
        data
    };
    let linked_images = Mutex::new(Ok(None));
    let mut opt = usvg::Options {
        resources_dir: path.parent().map(Path::to_owned),
        image_href_resolver: ImageHrefResolver {
            resolve_string: Box::new(|href, opts| {
                // Resolving a linked drawing can parse it in turn.
                let resolved = resolve_linked_image(href, opts);
                let mut stamps = linked_images.lock().unwrap();
                match resolved {
                    Ok(image) => {
                        if let Ok(stamp) = &mut *stamps {
                            record_linked_image(stamp.get_or_insert_with(Sha256::new), href, image.as_ref().map(|image| image.bytes.as_slice()));
                        }
                        image.map(|image| image.kind)
                    }
                    Err(why) => {
                        if stamps.is_ok() {
                            *stamps = Err(why);
                        }
                        None
                    }
                }
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    opt.fontdb = crate::pptx::system_fonts();
    let tree = usvg::Tree::from_data(&data, &opt);
    drop(opt);
    let source = PictureStamp { linked_images: linked_images.into_inner().unwrap()?.map(|stamp| stamp.finalize().into()), ..source };
    let tree = tree.map_err(|e| {
        tracing::info!("drawing {}: {e}", path.display());
        tr("This drawing can’t be read.").to_owned()
    })?;
    let size = tree.size();
    // Render crisp at up to `max` px on the long side.
    let k = (max as f32 / size.width().max(size.height())).min(8.0);
    let (w, h) = ((size.width() * k).ceil() as u32, (size.height() * k).ceil() as u32);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w.max(1), h.max(1)).ok_or_else(|| tr("This drawing is empty.").to_owned())?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(k, k), &mut pixmap.as_mut());
    let image = Arc::new(Bitmap::from_rgba_premultiplied([pixmap.width() as usize, pixmap.height() as usize], pixmap.take()));
    Ok(Update::Picture(FilePicture { image, full: [size.width(), size.height()], note: format!("SVG drawing, {} × {}", size.width().round(), size.height().round()), source, raster: None }))
}

struct LinkedImage {
    kind: ImageKind,
    bytes: Arc<Vec<u8>>,
}

fn resolve_linked_image(href: &str, opts: &usvg::Options<'_>) -> Result<Option<LinkedImage>, String> {
    let path = opts.get_abs_path(Path::new(href));
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else { return Ok(None) };
    let Ok((file, leaf)) = open_picture(&path) else { return Ok(None) };
    let Ok(before) = picture_stamp(&file, &path, leaf) else { return Ok(None) };
    let bytes = read_capped(&file, before.file.size);
    check_picture_stamp(&file, &path, before)?;
    let bytes = match bytes {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Err(picture_changed(&path)),
        Err(e) => {
            io_failure(&path, &e);
            return Ok(None);
        }
    };
    // Like usvg's string resolver, a drawing is identified by its suffix.
    // Other supported images are identified by the bytes in the open file.
    let mime = if extension.eq_ignore_ascii_case("svg") || extension.eq_ignore_ascii_case("svgz") {
        "image/svg+xml"
    } else {
        match image::guess_format(&bytes) {
            Ok(image::ImageFormat::Png) => "image/png",
            Ok(image::ImageFormat::Jpeg) => "image/jpeg",
            Ok(image::ImageFormat::Gif) => "image/gif",
            Ok(image::ImageFormat::WebP) => "image/webp",
            _ => return Ok(None),
        }
    };
    let bytes = Arc::new(bytes);
    Ok((opts.image_href_resolver.resolve_data)(mime, bytes.clone(), opts).map(|kind| LinkedImage { kind, bytes }))
}

fn record_linked_image(stamp: &mut Sha256, href: &str, bytes: Option<&[u8]>) {
    stamp.update((href.len() as u64).to_le_bytes());
    stamp.update(href.as_bytes());
    stamp.update([u8::from(bytes.is_some())]);
    if let Some(bytes) = bytes {
        stamp.update((bytes.len() as u64).to_le_bytes());
        stamp.update(bytes);
    }
}

fn font(path: &Path) -> Result<Update, String> {
    let data = read_capped(open_file(path)?, FONT_LIMIT).map_err(|e| io_failure(path, &e))?.ok_or_else(|| olo_kit_base::words::tr("This font is too big to show.").to_owned())?;
    let face = ttf_parser::Face::parse(&data, 0).map_err(|e| {
        tracing::info!("font {}: {e}", path.display());
        olo_kit_base::words::tr("This font can’t be read.").to_owned()
    })?;
    let name = face
        .names()
        .into_iter()
        .filter(|n| n.name_id == ttf_parser::name_id::FULL_NAME && n.is_unicode())
        .find_map(|n| n.to_string())
        .unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    let glyphs = olo_kit_base::words::grouped_count(u64::from(face.number_of_glyphs()), "1 glyph", "{n} glyphs");
    let note = counted(&name, &glyphs);
    Ok(Update::Body(Body::Font { data: Arc::new(data), note }))
}

/// Facts about an item for its footer when nothing else says more.
pub fn summary(e: &Item) -> String {
    if e.is_dir { e.kind.display_name().into() } else { format!("{}, {}", e.kind.display_name(), fs::format_size(e.size)) }
}

#[cfg(test)]
pub(crate) fn lighting_drawing(input: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32">
             <defs>
               <filter id="light" filterUnits="userSpaceOnUse" x="0" y="0" width="64" height="32" color-interpolation-filters="sRGB">
                 <feFlood flood-color="white" result="flat"/>
                 <feDiffuseLighting in="{input}" surfaceScale="6" diffuseConstant="1" lighting-color="white">
                   <feDistantLight azimuth="30" elevation="45"/>
                 </feDiffuseLighting>
               </filter>
             </defs>
             <path filter="url(#light)" fill="white" d="M12 5h18v4H17v7h9v4h-9v7h-5z M36 5h16v4H41v6h9v4h-9v8h-5z"/>
           </svg>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_look_translates_file_descriptions_but_keeps_names_and_codecs() {
        crate::test_language::in_language("de", || {
            let preview = |path: &Path| {
                let mut body = None;
                load(&Item::stat(path).unwrap(), Want { max_image: 256 }, &Arc::new(AtomicBool::new(false)), &mut |update| {
                    if let Update::Body(item) = update {
                        body = Some(item);
                    }
                });
                body.unwrap()
            };
            let dir = tempfile::tempdir().unwrap();
            // One silent mono sample at 8 kHz.
            let wav = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
            let file = dir.path().join("Open, Audio.wav");
            std::fs::write(&file, wav).unwrap();
            let Body::Media(audio) = preview(&file) else { panic!() };
            assert_eq!(audio.title, "Open, Audio");
            assert_eq!(audio.note, "WAV-Audio");

            let zip = dir.path().join("Files.zip");
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&zip).unwrap());
            writer.start_file("Open, Audio.wav", zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut writer, wav).unwrap();
            writer.finish().unwrap();
            let Body::Listing { items, note } = preview(&zip) else { panic!() };
            assert_eq!(items[0].name, "Open, Audio.wav");
            assert_eq!(note, "Zip-Archiv, 1 Objekt, 46 Byte entpackt");

            let font = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fonts/NotoSans[wght].ttf");
            let Body::Font { note, .. } = preview(&font) else { panic!() };
            assert!(note.starts_with("Noto Sans") && note.ends_with(" Glyphen"), "{note}");
        });
    }

    #[test]
    fn preview_workers_return_for_named_pipes_without_writers() {
        use std::{
            ffi::CString,
            process::Command,
            time::{Duration, Instant},
        };

        const ROOT: &str = "OLO_PREVIEW_FIFO_TEST_ROOT";
        const CASE: &str = "OLO_PREVIEW_FIFO_TEST_CASE";
        if let Some(root) = std::env::var_os(ROOT) {
            let case = std::env::var(CASE).unwrap();
            let path = Path::new(&root).join(&case);
            let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `name` is a NUL-terminated path in the test's scratch directory.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let cancel = Arc::new(AtomicBool::new(false));
            let mut updates = Vec::new();
            match case.as_str() {
                "direct.txt" => {
                    text::load(&path, &cancel, &mut |u| updates.push(u));
                    assert!(matches!(updates.as_slice(), [Update::Failed(_)]));
                }
                "playback.mp4" => assert!(crate::input::Input::file(&path).open().is_err()),
                "edit.png" => {
                    let (send, recv) = std::sync::mpsc::channel();
                    let mut editor = crate::edit::Editor::new(path, (8, 8), move |event| send.send(event).unwrap());
                    editor.push(crate::edit::Op::Resize { w: 4, h: 4 });
                    assert!(matches!(recv.recv().unwrap(), crate::edit::EditEvent::Failed(_)));
                }
                "archive.part2.rar" => {
                    let first = path.with_file_name("archive.part1.rar");
                    archive::tests::write_first_rar_volume(&first);
                    let item = Item::stat(&first).unwrap();
                    assert_eq!(item.kind, Kind::Archive);
                    load(&item, Want { max_image: 256 }, &cancel, &mut |u| updates.push(u));
                    assert!(matches!(updates.as_slice(), [Update::Body(Body::Card { note })] if note.starts_with("Archive (")));
                }
                _ => {
                    let mut item = Item::stat(&path).unwrap();
                    item.kind = match case.as_str() {
                        "preview.mp3" => Kind::Audio,
                        "preview.mp4" | "preview.mkv" => Kind::Video,
                        "preview.zip" => Kind::Archive,
                        _ => item.kind,
                    };
                    load(&item, Want { max_image: 256 }, &cancel, &mut |u| updates.push(u));
                    if matches!(case.as_str(), "preview.txt" | "extensionless" | "preview.zip") {
                        assert!(matches!(updates.as_slice(), [Update::Body(Body::Card { .. })]));
                    } else {
                        assert!(matches!(updates.as_slice(), [Update::Failed(_)]));
                    }
                }
            }
            return;
        }

        let scratch = tempfile::tempdir().unwrap();
        let cases = [
            "preview.txt",
            "extensionless",
            "direct.txt",
            "preview.pdf",
            "preview.pptx",
            "preview.md",
            "preview.docx",
            "preview.odp",
            "preview.csv",
            "preview.tsv",
            "preview.xlsx",
            "preview.zip",
            "preview.mp3",
            "preview.mp4",
            "preview.mkv",
            "playback.mp4",
            "edit.png",
            "archive.part2.rar",
        ];
        let mut children = cases.map(|case| {
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "load::tests::preview_workers_return_for_named_pipes_without_writers", "--nocapture"])
                .env(ROOT, scratch.path())
                .env(CASE, case)
                .spawn()
                .unwrap();
            (case, child)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut failures = Vec::new();
        for (case, child) in &mut children {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    if !status.success() {
                        failures.push(format!("{case}: {status}"));
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    child.wait().unwrap();
                    failures.push(format!("{case}: did not finish opening the pipe"));
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join(", "));
    }

    #[test]
    fn the_open_reader_survives_unlink_and_reports_path_errors() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("table.csv");
        let link = dir.path().join("link.csv");
        std::fs::write(&path, b"a,b\n1,2\n").unwrap();
        symlink(&path, &link).unwrap();
        let (mut file, metadata) = open_regular_file_io(&link).unwrap();
        let mut first = [0];
        file.read_exact(&mut first).unwrap();
        assert_eq!(first, [b'a']);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(open_regular_file_io(&link).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(open_regular_file_io(&path).unwrap_err().kind(), io::ErrorKind::NotFound);
        std::fs::write(&path, b"replacement").unwrap();
        let mut again = String::new();
        reopen_regular_file(&file).unwrap().read_to_string(&mut again).unwrap();
        assert_eq!(again, "a,b\n1,2\n");
        assert_eq!(metadata.len(), again.len() as u64);
        let mut rest = String::new();
        file.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, ",b\n1,2\n");

        // SAFETY: geteuid takes no arguments and only reports our user ID.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(open_regular_file_io(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
    }

    /// An empty file, and one whose bytes end partway through a UTF-8
    /// character (a read cut short, a file cut short), are text; bytes
    /// with a NUL among them are not. The cut character went to the card
    /// for a file it couldn't show.
    #[test]
    fn a_preview_tells_empty_and_cut_text_from_binary_data() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.txt");
        let link = dir.path().join("linked.txt");
        let cut = dir.path().join("cut.txt");
        let script = dir.path().join("backup.sh");
        let binary = dir.path().join("binary.unknown");
        File::create(&empty).unwrap();
        std::os::unix::fs::symlink(&empty, &link).unwrap();
        std::fs::write(&cut, b"caf\xc3").unwrap();
        std::fs::write(&script, "echo done\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(&binary, b"words\0more").unwrap();
        let preview = |path: &Path| {
            let mut updates = Vec::new();
            let item = Item::stat(path).unwrap();
            load(&item, Want { max_image: 256 }, &Arc::new(AtomicBool::new(false)), &mut |u| updates.push(u));
            updates
        };
        for path in [empty, link] {
            assert!(matches!(preview(&path).as_slice(), [Update::Body(Body::Text(t))] if t.lines.is_empty()));
        }
        assert!(matches!(preview(&cut).as_slice(), [Update::Body(Body::Text(t))] if t.lines == ["caf\u{FFFD}"]), "the cut character wasn't shown as text");
        assert!(matches!(preview(&binary).as_slice(), [Update::Body(Body::Card { .. })]));
        assert!(matches!(preview(&script).first(), Some(Update::Body(Body::Text(t))) if t.lines == ["echo done"]), "a script that can be run isn't shown as text");
    }

    #[test]
    fn preview_descriptions_follow_the_language_but_the_words_in_the_file_do_not() {
        crate::test_language::in_language("de", || {
            let dir = tempfile::tempdir().unwrap();
            let check = |name: &str, expected: &str, first: &str, updates: usize| {
                let item = Item::stat(&dir.path().join(name)).unwrap();
                let mut seen = 0;
                load(&item, Want { max_image: 256 }, &Arc::new(AtomicBool::new(false)), &mut |update| {
                    match update {
                        Update::Body(Body::Text(t)) | Update::Highlighted(t) => {
                            assert_eq!(t.note, expected);
                            assert_eq!(t.lines[0], first);
                        }
                        Update::Body(Body::Pages { note, words, .. }) => {
                            assert_eq!(note, expected);
                            assert!(words[0].contains(first));
                        }
                        Update::Failed(why) => panic!("{name}: {why}"),
                        _ => panic!("unexpected preview for {name}"),
                    }
                    seen += 1;
                });
                assert_eq!(seen, updates, "{name}");
            };
            std::fs::write(dir.path().join("one.txt"), "Plain Text\n").unwrap();
            check("one.txt", "Reiner Text, 1 Zeile", "Plain Text", 1);
            std::fs::write(dir.path().join("many.txt"), "\n".repeat(100_001)).unwrap();
            check("many.txt", "Reiner Text, 100000 Zeilen (Anfang angezeigt)", "", 1);
            std::fs::write(dir.path().join("code.rs"), "// Open\nfn main() {}\n").unwrap();
            check("code.rs", "Rust-Quelltext, 2 Zeilen", "// Open", 2);
            crate::pptx::tests::deck(&dir.path().join("report.pptx"));
            check("report.pptx", "PowerPoint-Präsentation, 3 Folien", "Quarterly review", 1);
            olo_kit_base::words::set("fr");
            check("one.txt", "Texte brut, 1 ligne", "Plain Text", 1);
        });
    }

    #[test]
    fn the_text_loader_keeps_the_probe_bytes_and_reads_the_opened_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let original = format!("{}é", "x".repeat(TEXT_PROBE_BYTES - 1));
        std::fs::write(&path, format!("{original}\nafter the probe\n")).unwrap();
        let reader = open_text(&path).unwrap().expect("the probe accepted the split UTF-8 character");
        std::fs::rename(&path, dir.path().join("original.txt")).unwrap();
        std::fs::write(&path, "replacement text").unwrap();

        let mut updates = Vec::new();
        text::load_from(&path, reader, &Arc::new(AtomicBool::new(false)), &mut |u| updates.push(u));
        let [Update::Body(Body::Text(text))] = updates.as_slice() else { panic!("the opened file did not load as text") };
        assert_eq!(text.lines, [original, "after the probe".to_owned()]);
    }

    #[test]
    fn a_named_picture_is_decoded_from_the_file_that_was_opened() {
        let dir = tempfile::tempdir().unwrap();
        let name = dir.path().join("picture.tga");
        let replacement = dir.path().join("other.tga");
        image::RgbImage::from_pixel(12, 8, image::Rgb([220, 0, 0])).save(&name).unwrap();
        image::RgbImage::from_pixel(8, 12, image::Rgb([0, 220, 0])).save(&replacement).unwrap();
        let original = Leaf::at(&name).unwrap();
        let opened = open_picture(&name).unwrap();
        std::fs::rename(&replacement, &name).unwrap();

        let Update::Picture(FilePicture { image, full, source, .. }) = image_from(opened, &name, 100).unwrap() else { panic!("the picture wasn't decoded") };
        assert_eq!(source.leaf, original);
        assert_eq!(full, [12., 8.]);
        assert_eq!(&image.rgba[..4], &[220, 0, 0, 255]);
    }

    #[test]
    fn a_linked_svg_is_matched_by_its_lighting_input() {
        let dir = tempfile::tempdir().unwrap();
        let drawing = dir.path().join("drawing.svg");
        std::fs::write(
            &drawing,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="64" height="32">
             <image xlink:href="page.svg" width="64" height="32"/>
           </svg>"#,
        )
        .unwrap();
        let linked = dir.path().join("page.svg");
        let save = |input| std::fs::write(&linked, lighting_drawing(input)).unwrap();
        let decode = |max| {
            let Update::Picture(picture) = svg(&drawing, max).unwrap() else { panic!("the drawing was not loaded") };
            picture
        };
        save("SourceGraphic");
        let original = decode(64);
        assert!(original.source == decode(128).source);
        save("flat");
        let replacement = decode(64);
        assert_eq!(original.full, replacement.full);
        assert_eq!(original.image.size, replacement.image.size);
        assert!(original.image.rgba != replacement.image.rgba, "the filter input should change the rendered pixels");
        assert!(original.source != replacement.source, "the different lighting inputs must have different stamps");
    }

    /// What's read to show a drawing or a font stops at its limit: an
    /// SVGZ unpacking past it is too big, as is a file past it; under
    /// it, whole. A picture is decoded from the file opened, a TGA by
    /// its name.
    #[test]
    fn reads_stop_at_their_limit() {
        use std::io::Write as _;
        assert_eq!(read_capped(&[7u8; 100][..], 100).unwrap().map(|v| v.len()), Some(100));
        assert_eq!(read_capped(&[7u8; 100][..], u64::MAX).unwrap().map(|v| v.len()), Some(100));
        assert_eq!(read_capped(&[7u8; 101][..], 100).unwrap(), None);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(&[b' '; 10_000]).unwrap();
        let packed = gz.finish().unwrap();
        assert!(packed.len() < 200);
        assert_eq!(read_capped(flate2::read::GzDecoder::new(&packed[..]), 1000).unwrap(), None);
        assert_eq!(read_capped(flate2::read::GzDecoder::new(&packed[..]), 10_000).unwrap().map(|v| v.len()), Some(10_000));
        assert!(told_by_name(std::path::Path::new("/f/old.TGA")) && !told_by_name(std::path::Path::new("/f/a.png")));
    }

    /// An image that can't be shown is said to be so in plain words, by
    /// why: never the decoder's own (its structs and all); a drawing and
    /// a font too; what isn't a file with something in it is said so
    /// before anything opens it.
    #[test]
    fn images_that_cant_be_shown_say_why_plainly() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let write = |name: &str, bytes: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };
        let failed = |r: Result<Update, String>| match r {
            Err(e) => e,
            Ok(_) => panic!("it was shown"),
        };
        // The QA's corrupt.png: a PNG's signature, then nothing a PNG has.
        let damaged = failed(image(&write("corrupt.png", b"\x89PNG\r\n\x1a\nthis is not a real png file at all"), 512));
        assert_eq!(damaged, "This image file is damaged and can’t be opened.");
        assert_eq!(failed(image(&write("zero.png", b""), 512)), "This file is empty.");
        // (No picture's signature, a name no decoder knows.)
        assert_eq!(failed(image(&write("words.xyz", b"plain words, not a picture"), 512)), "This kind of image can’t be shown.");
        assert_eq!(failed(image(&dir.join("gone.png"), 512)), "This file is no longer there.");
        // Not a file (a folder, a FIFO, a device): said so, not opened.
        std::fs::create_dir(dir.join("folder.png")).unwrap();
        assert_eq!(failed(image(&dir.join("folder.png"), 512)), "This isn’t a file that can be shown.");
        // (A device: as a FIFO would be, whose open would wait.)
        assert_eq!(failed(image(Path::new("/dev/null"), 512)), "This isn’t a file that can be shown.");
        // Not the person's to read (as root, it is).
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let shut = write("shut.png", b"\x89PNG\r\n\x1a\nx");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::metadata(&shut).unwrap().uid() != 0 {
            assert_eq!(failed(image(&shut, 512)), "You don’t have permission to open this file.");
        }
        // A damaged drawing, compressed or not, and a font.
        assert_eq!(failed(svg(&write("broken.svgz", b"\x1f\x8b\x08\x00 not gzip at all"), 512)), "This drawing is damaged and can’t be opened.");
        assert_eq!(failed(svg(&write("broken.svg", b"<svg"), 512)), "This drawing can’t be read.");
        assert_eq!(failed(font(&write("broken.ttf", b"not a font"))), "This font can’t be read.");
        for said in [damaged, failed(image(&write("half.jpg", b"\xff\xd8\xff\xe0 cut short"), 512))] {
            assert!(!said.contains('{') && !said.contains("ChunkType") && !said.contains("Format error") && !said.contains('\''), "{said}");
        }
    }
}
