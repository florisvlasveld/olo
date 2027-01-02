//! A PDF's pages and a PowerPoint deck's slides for a talk: a worker holds
//! the document open and draws the page asked for at the size a window
//! has for it, a texture pixel to a device pixel.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::{InterpreterCache, InterpreterSettings},
    hayro_syntax::Pdf,
    vello_cpu::color::palette::css::WHITE,
};
use olo_kit::RenderImage;
use olo_preview::{doc::Block, pptx};

/// The largest page drawn, in pixels a side (a GPU's texture).
const MOST: u32 = 8192;
/// Drawings kept: this page and its neighbours, for two windows.
const KEPT: usize = 10;

/// What is known of a page before it is drawn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Info {
    /// In points.
    pub size: (f32, f32),
    pub title: String,
    pub words: String,
    pub notes: Vec<Block>,
    /// Something on it moves, in PowerPoint.
    pub animated: bool,
}

/// A page drawn: its picture, and the colour its edges have, for the
/// bands beside it on a display of another shape.
#[derive(Clone)]
pub struct Drawn {
    pub image: Arc<RenderImage>,
    pub edge: [u8; 3],
}

/// A page and the device pixels it is drawn in.
pub type Ask = (usize, (u32, u32));

pub enum Told {
    Page(Ask, Drawn),
    /// A page's words, read after the talk has begun: a long PDF's take a
    /// while.
    Words(usize, String),
    /// A page that can't be drawn: it stays blank, and the talk goes on.
    Lost(usize),
}

/// The pages of an open document, and what has been drawn of them.
pub struct Pages {
    /// Which opening of a document this is: what is told of another is
    /// passed over.
    pub number: u64,
    pub infos: Vec<Info>,
    ask: mpsc::Sender<Ask>,
    asked: HashSet<Ask>,
    drawn: HashMap<Ask, Kept>,
    turn: u64,
}

struct Kept {
    /// When it was last wanted.
    at: u64,
    /// It is of the file as it was before a change: shown until the page
    /// has been drawn again.
    old: bool,
    drawn: Drawn,
}

impl Pages {
    /// The page as drawn, asked for if it hasn't been.
    pub fn page(&mut self, ask: Ask) -> Option<Drawn> {
        self.turn += 1;
        let kept = self.drawn.get_mut(&ask).map(|k| {
            k.at = self.turn;
            (k.drawn.clone(), k.old)
        });
        if !matches!(kept, Some((_, false))) && ask.0 < self.infos.len() && ask.1.0 > 0 && ask.1.1 > 0 && self.asked.insert(ask) {
            let _ = self.ask.send(ask);
        }
        kept.map(|(drawn, _)| drawn)
    }

    /// These pages take the place of `before`, whose drawings stand in
    /// until each has been drawn again.
    pub fn after(&mut self, before: Pages) {
        self.turn = before.turn;
        self.drawn = before.drawn.into_iter().map(|(ask, kept)| (ask, Kept { old: true, ..kept })).collect();
    }

    pub fn told(&mut self, told: Told) {
        match told {
            Told::Words(page, words) => {
                if let Some(info) = self.infos.get_mut(page) {
                    info.title = first_line(&words);
                    info.words = words;
                }
            }
            Told::Page(ask, drawn) => {
                self.asked.remove(&ask);
                self.turn += 1;
                self.drawn.insert(ask, Kept { at: self.turn, old: false, drawn });
                while self.drawn.len() > KEPT {
                    let Some(oldest) = self.drawn.iter().min_by_key(|(_, k)| k.at).map(|(ask, _)| *ask) else { return };
                    self.drawn.remove(&oldest);
                }
            }
            Told::Lost(page) => tracing::warn!("page {} couldn't be drawn", page + 1),
        }
    }
}

fn first_line(words: &str) -> String {
    words.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_owned()
}

/// The device pixels a page of `size` points takes in `room`, whole.
pub fn fitted(size: (f32, f32), room: (u32, u32)) -> (u32, u32) {
    let k = (room.0 as f32 / size.0.max(1.0)).min(room.1 as f32 / size.1.max(1.0));
    (((size.0 * k).round() as u32).clamp(1, MOST), ((size.1 * k).round() as u32).clamp(1, MOST))
}

/// Opens the document at `path` (on the caller's thread, a worker) and
/// starts drawing its pages for `send` until the [`Pages`] are let go.
pub fn open(path: &Path, send: impl Fn(u64, Told) + Send + 'static) -> Result<Pages, String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let send = move |told| send(number, told);
    let (ask, asked) = mpsc::channel();
    let (opened, open) = mpsc::channel();
    let (path, pdf): (PathBuf, bool) = (path.to_path_buf(), crate::is_pdf(path));
    std::thread::Builder::new()
        .name("viewer-present".into())
        .spawn(move || if pdf { draw_pdf(&path, &opened, &asked, send) } else { draw_deck(&path, &opened, &asked, send) })
        .map_err(|e| e.to_string())?;
    let infos: Vec<Info> = open.recv().map_err(|_| olo_kit::words::tr("This file can’t be read.").to_string())??;
    if infos.is_empty() {
        return Err(olo_kit::words::tr("This file has no slides.").into());
    }
    Ok(Pages { number, infos, ask, asked: HashSet::new(), drawn: HashMap::new(), turn: 0 })
}

type Opened = mpsc::Sender<Result<Vec<Info>, String>>;

fn draw_deck(path: &Path, opened: &Opened, asked: &mpsc::Receiver<Ask>, send: impl Fn(Told)) {
    let mut deck = match pptx::Deck::open(path) {
        Ok(deck) => deck,
        Err(e) => return drop(opened.send(Err(e))),
    };
    let infos = (0..deck.len())
        .map(|i| {
            let words = deck.words(i);
            Info { size: deck.size, title: first_line(&words), words, notes: deck.notes(i), animated: deck.animates(i) }
        })
        .collect();
    let _ = opened.send(Ok(infos));
    serve(
        asked,
        &send,
        || None,
        |(page, (w, h))| {
            let made = deck.render_to(page, w, h)?;
            olo_kit::pictures::from_bgra(made.size[0] as u32, made.size[1] as u32, made.to_bgra_unmultiplied())
        },
    );
}

fn draw_pdf(path: &Path, opened: &Opened, asked: &mpsc::Receiver<Ask>, send: impl Fn(Told)) {
    let pdf = match read_pdf(path) {
        Ok(pdf) => pdf,
        Err(e) => return drop(opened.send(Err(e))),
    };
    let (cache, texts, settings) = (RenderCache::new(), InterpreterCache::new(), InterpreterSettings::default());
    let _ = opened.send(Ok(pdf.pages().iter().map(|page| Info { size: page.render_dimensions(), ..Default::default() }).collect()));
    let mut unread = pdf.pages().iter().enumerate();
    let mut read = || unread.next().map(|(i, page)| Told::Words(i, crate::pdftext::read(page, &texts).string.trim().to_owned()));
    serve(asked, &send, &mut read, |(page, (w, h))| {
        let page = pdf.pages().get(page)?;
        let (pw, ph) = page.render_dimensions();
        let scales = PixmapSettings { x_scale: w as f32 / pw.max(1.0), y_scale: h as f32 / ph.max(1.0), bg_color: WHITE };
        let drawn = hayro::render(page, &cache, &settings, &RenderSettings::default(), &scales);
        let mut pixels = drawn.data_as_u8_slice().to_vec();
        for p in pixels.as_chunks_mut::<4>().0 {
            *p = [p[2], p[1], p[0], 255];
        }
        olo_kit::pictures::from_bgra(drawn.width().into(), drawn.height().into(), pixels)
    });
}

/// The words of each page of the PDF at `path`.
pub fn pdf_words(path: &Path) -> Result<Vec<String>, String> {
    let pdf = read_pdf(path)?;
    let texts = InterpreterCache::new();
    Ok(pdf.pages().iter().map(|page| crate::pdftext::read(page, &texts).string.trim().to_owned()).collect())
}

fn read_pdf(path: &Path) -> Result<Pdf, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Pdf::new(bytes).map_err(|_| olo_kit::words::tr("This PDF can't be read.").to_string())
}

/// Draws what is asked for, the newest first (the slide on the wall
/// before the next one's small picture), until nobody asks. With nothing
/// asked for, what `idle` still has to tell.
fn serve(asked: &mpsc::Receiver<Ask>, send: &impl Fn(Told), mut idle: impl FnMut() -> Option<Told>, mut draw: impl FnMut(Ask) -> Option<Arc<RenderImage>>) {
    let mut waiting: Vec<Ask> = Vec::new();
    loop {
        if waiting.is_empty() {
            match asked.try_recv() {
                Ok(ask) => waiting.push(ask),
                Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => match idle() {
                    Some(told) => {
                        send(told);
                        continue;
                    }
                    None => match asked.recv() {
                        Ok(ask) => waiting.push(ask),
                        Err(_) => return,
                    },
                },
            }
        }
        waiting.extend(asked.try_iter());
        let Some(ask) = waiting.pop() else { continue };
        match draw(ask) {
            Some(image) => {
                let edge = edge(&image);
                send(Told::Page(ask, Drawn { image, edge }));
            }
            None => send(Told::Lost(ask.0)),
        }
    }
}

/// The colour along a picture's four sides where they have one; else
/// black, as a film's bands are.
fn edge(image: &RenderImage) -> [u8; 3] {
    let size = image.size(0);
    let (w, h) = (i32::from(size.width).max(1) as usize, i32::from(size.height).max(1) as usize);
    let Some(bgra) = image.as_bytes(0) else { return [0; 3] };
    let at = |x: usize, y: usize| bgra.get((y * w + x) * 4..).and_then(|p| p.first_chunk::<3>()).copied().unwrap_or_default();
    let first = at(0, 0);
    let near = |p: [u8; 3]| p.iter().zip(first).all(|(a, b)| a.abs_diff(b) <= 6);
    // (A point in sixteen: a footer's hair line across a corner is no
    // other colour.)
    let sides = (0..w).step_by(16).flat_map(|x| [(x, 0), (x, h - 1)]).chain((0..h).step_by(16).flat_map(|y| [(0, y), (w - 1, y)]));
    let (same, all) = sides.fold((0, 0), |(same, all), (x, y)| (same + usize::from(near(at(x, y))), all + 1));
    if same * 10 >= all * 9 { [first[2], first[1], first[0]] } else { [0; 3] }
}
