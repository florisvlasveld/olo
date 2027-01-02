//! A Markdown document's slides as a PDF, one to a page or each over its
//! notes on paper; and any deck as JSON (`olo-viewer --slides FILE`), so
//! an agent can read what a talk would show, and whether it fits, without
//! a window.

use std::{collections::HashMap, path::Path, path::PathBuf, sync::Arc};

use olo_preview::{
    doc,
    kit::slides::{Draw, Ink, Page, lay_out, lay_out_notes, palette},
    pptx,
    slides::{self, Deck, Look},
};
use olo_print::{Font, Item, Page as Sheet, Rgb};
use olo_theme::Palette;

/// Points to a slide unit where a slide has a page to itself: 16:9 is
/// PowerPoint's 13.33 by 7.5 inches.
const POINTS: f32 = 0.5;
/// Round the slide and its notes on paper.
const MARGIN: f32 = 54.0;
const NOTES: f32 = 12.0;

/// A laid out page set down on a sheet of paper.
struct Set<'a> {
    at: (f32, f32),
    k: f32,
    colours: &'a Palette,
    pictures: &'a mut HashMap<Arc<PathBuf>, Option<Arc<Vec<u8>>>>,
}

fn rgb(ink: Ink, colours: &Palette) -> Rgb {
    let [r, g, b, _] = ink.of(colours);
    [r, g, b]
}

impl Set<'_> {
    fn on(&self, x: f32, y: f32) -> (f32, f32) {
        (self.at.0 + x * self.k, self.at.1 + y * self.k)
    }

    fn rect(&self, r: &olo_preview::kit::slides::Rect, ink: Ink) -> Item {
        let (x, y) = self.on(r.x, r.y);
        Item::Rect { x, y, w: r.w * self.k, h: (r.h * self.k).max(0.4), color: rgb(ink, self.colours) }
    }

    /// What of `page` is between `from` and `to` (its units, down it).
    fn put(&mut self, page: &Page, from: f32, to: f32, items: &mut Vec<Item>) {
        let shown = |y: f32| y >= from && y < to;
        // (Grounds under the words on them.)
        for d in &page.draws {
            match d {
                Draw::Fill { rect, ink, .. } | Draw::Rule { rect, ink } => {
                    let mut r = *rect;
                    (r.y, r.h) = (rect.y.max(from), (rect.y + rect.h).min(to) - rect.y.max(from));
                    if r.h > 0.0 {
                        items.push(self.rect(&r, *ink));
                    }
                }
                Draw::Picture { rect, path } if shown(rect.y) => {
                    let data = self.pictures.entry(path.clone()).or_insert_with(|| doc::picture_to_print(path).map(Arc::new)).clone();
                    let (x, y) = self.on(rect.x, rect.y);
                    if let Some(data) = data {
                        items.push(Item::Image { x, y, w: rect.w * self.k, h: rect.h * self.k, data });
                    }
                }
                Draw::Bullet { at, radius, level, ink } if shown(at.1) => {
                    let (x, y) = self.on(at.0, at.1);
                    // The mark's own size in its type (a bullet is a third
                    // of an em across, its middle a third above the line).
                    let (mark, across) = [("•", 0.29), ("◦", 0.29), ("▪", 0.33)][level % 3];
                    let size = 2.0 * radius * self.k / across;
                    let advance = 0.38 * size;
                    items.push(Item::Text {
                        x: x - advance / 2.0,
                        y: y + 0.36 * size,
                        text: mark.into(),
                        font: Font::default(),
                        size,
                        color: rgb(*ink, self.colours),
                        width: advance,
                        underline: false,
                        strike: false,
                    });
                }
                Draw::Check { at, side, done } if shown(at.1) => {
                    let ((x, y), half, color) = (self.on(at.0, at.1), side * self.k / 2.0, rgb(Ink::Text, self.colours));
                    let corners = [(x - half, y - half), (x + half, y - half), (x + half, y + half), (x - half, y + half)];
                    let mut line = |from, to| items.push(Item::Line { from, to, width: (half * 0.14).max(0.4), color });
                    for i in 0..4 {
                        line(corners[i], corners[(i + 1) % 4]);
                    }
                    if *done {
                        line((x - half * 0.55, y), (x - half * 0.1, y + half * 0.5));
                        line((x - half * 0.1, y + half * 0.5), (x + half * 0.6, y - half * 0.5));
                    }
                }
                _ => {}
            }
        }
        page.words(|word| {
            if shown(word.baseline) {
                let (x, y) = self.on(word.x, word.baseline);
                let font = Font { bold: word.run.bold, italic: word.run.italic, mono: word.run.mono, family: word.run.family.as_ref().map(ToString::to_string).unwrap_or_default() };
                items.push(Item::Text {
                    x,
                    y,
                    text: word.text.to_owned(),
                    font,
                    size: word.size * self.k,
                    color: rgb(word.run.ink, self.colours),
                    width: word.width * self.k,
                    underline: false,
                    strike: word.run.strike,
                });
            }
        });
    }
}

/// The deck's slides as a PDF. With `notes`, each is at the top of a sheet
/// of the paper people use here with its notes under it, going on to more
/// sheets where they are long.
pub fn pdf(mut deck: Deck, notes: bool) -> Result<Vec<u8>, String> {
    super::fonts::settle(&mut deck.settings);
    let colours = palette(deck.settings.look.unwrap_or(Look::Light));
    let paper_colours = Palette::light();
    let paper = olo_print::local_paper();
    let mut pictures = HashMap::new();
    let mut sheets = Vec::new();
    for slide in &deck.slides {
        let page = lay_out(slide, &deck.settings);
        let (k, at) = if notes { ((paper.width - 2.0 * MARGIN) / page.w, (MARGIN, MARGIN)) } else { (POINTS, (0.0, 0.0)) };
        let mut set = Set { at, k, colours: &colours, pictures: &mut pictures };
        let whole = olo_preview::kit::slides::Rect { x: 0.0, y: 0.0, w: page.w, h: page.h };
        let mut items = vec![set.rect(&whole, Ink::Paper)];
        set.put(&page, f32::MIN, f32::MAX, &mut items);
        if !notes {
            sheets.push(Sheet { width: page.w * k, height: page.h * k, items });
            continue;
        }
        let line = |from: (f32, f32), to: (f32, f32)| Item::Line { from, to, width: 0.5, color: rgb(Ink::Dim, &paper_colours) };
        let (right, foot) = (at.0 + page.w * k, at.1 + page.h * k);
        items.extend([line(at, (right, at.1)), line((right, at.1), (right, foot)), line((right, foot), (at.0, foot)), line((at.0, foot), at)]);
        let said = lay_out_notes(&slide.notes, paper.width - 2.0 * MARGIN, NOTES);
        let (mut from, mut top) = (0.0, foot + MARGIN / 2.0);
        loop {
            // (Down to the last line that is whole above the margin.)
            let room = from + paper.height - MARGIN - top;
            let to = if said.h <= room { f32::MAX } else { room - NOTES };
            Set { at: (MARGIN, top - from), k: 1.0, colours: &paper_colours, pictures: &mut pictures }.put(&said, from, to, &mut items);
            sheets.push(Sheet { width: paper.width, height: paper.height, items: std::mem::take(&mut items) });
            if to == f32::MAX {
                break;
            }
            (from, top) = (to, MARGIN);
        }
    }
    let title = deck.settings.title.clone().or_else(|| deck.slides.first().map(|s| s.title.clone())).unwrap_or_default();
    olo_print::pdf(&sheets, &title)
}

/// The deck at `path` as JSON: what `olo-viewer --slides FILE` prints.
/// `slide_level` is the heading level that starts a slide, and `sections`
/// one that would part a document whose sections are all on one slide
/// (`--slide-level N`, `level` here, or `slide-level: N` in the file).
pub fn json(path: &Path, level: Option<u8>) -> Result<serde_json::Value, String> {
    if slides::presents(path) {
        let mut deck = slides::read(path, level)?;
        let missing = super::fonts::settle(&mut deck.settings);
        let shown: Vec<_> = deck
            .slides
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let page = lay_out(s, &deck.settings);
                serde_json::json!({ "slide": i + 1, "line": s.line, "title": s.title, "words": slides::words(&s.blocks), "notes": slides::words(&s.notes), "layout": page.layout, "fits": page.fits, "advance": s.advance.or(deck.settings.advance) })
            })
            .collect();
        let look = deck.settings.look.map(|l| if l == Look::Dark { "dark" } else { "light" });
        return Ok(
            serde_json::json!({ "title": deck.settings.title, "aspect": format!("{}:{}", deck.settings.aspect.0, deck.settings.aspect.1), "look": look, "minutes": deck.settings.minutes, "loop": deck.settings.repeats, "slide_level": deck.level, "sections": deck.sections,
            "title_font": deck.settings.title_font, "body_font": deck.settings.body_font, "missing_fonts": missing, "slides": shown }),
        );
    }
    let shown: Vec<_> = if crate::is_pdf(path) {
        super::pages::pdf_words(path)?.into_iter().enumerate().map(|(i, words)| serde_json::json!({ "slide": i + 1, "title": words.lines().next(), "words": words, "fits": true })).collect()
    } else {
        let mut deck = pptx::Deck::open(path)?;
        (0..deck.len())
            .map(|i| {
                let words = deck.words(i);
                let notes = slides::words(&deck.notes(i));
                serde_json::json!({ "slide": i + 1, "title": words.lines().next(), "words": words, "notes": notes, "animated": deck.animates(i), "fits": true })
            })
            .collect()
    };
    Ok(serde_json::json!({ "title": null, "slides": shown }))
}
