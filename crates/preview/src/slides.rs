//! A Markdown document as the slides of a talk (Viewer's Present), with
//! what the speaker says over each.
//!
//! Slides split by Pandoc's rule: a rule (`---`, a blank line above it)
//! ends one, and a heading at the slide level starts one. The slide level
//! is the highest heading level followed by content somewhere in the
//! document (`slide-level: N` in the front matter says another), so an
//! ordinary document is a deck as it stands. A heading above that level
//! is a slide of its own, a section's title. Two breaks in a row are one.
//!
//! A slide's notes are its HTML comments, which every reading view hides.
//! `notes: paragraphs` in the front matter makes each paragraph a note
//! too. A comment that only sets something for another program (Marp's
//! `<!-- _class: lead -->`) is not a note.
//!
//! `advance: 15` has slides turn by themselves, each after so many
//! seconds (`2 min` for minutes), and `loop: yes` has the first follow the
//! last. A slide with `<!-- advance: 30 -->` on it has a time of its own.
//!
//! What a page of Logseq's opens with (`notes:: paragraphs`) is read as
//! front matter.

use std::path::Path;

pub use crate::doc::Pictures;
use crate::doc::{self, Block, Span};

/// Slides are laid out this tall, in units of their own, whatever the
/// display: a unit is a pixel on a 1080p television.
pub const HEIGHT: f32 = 1080.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Light,
    Dark,
}

/// What a deck's front matter says of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub title: Option<String>,
    /// The desktop's look when it names none.
    pub look: Option<Look>,
    /// Width to height.
    pub aspect: (u32, u32),
    pub slide_level: Option<u8>,
    /// How long the talk is to take.
    pub minutes: Option<u32>,
    /// How many seconds a slide shows before the next one does by itself.
    pub advance: Option<u32>,
    /// The first slide follows the last.
    pub repeats: Option<bool>,
    /// Paragraphs are notes too.
    pub paragraphs: bool,
    /// The font of its headings, and of everything else but code; Olo's
    /// when none is named. A deck that names one for its text alone has
    /// its headings in it too.
    pub title_font: Option<String>,
    pub body_font: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { title: None, look: None, aspect: (16, 9), slide_level: None, minutes: None, advance: None, repeats: None, paragraphs: false, title_font: None, body_font: None }
    }
}

impl Settings {
    fn read(front: &[(String, String)]) -> Settings {
        let mut s = Settings::default();
        for (key, value) in front {
            let word = value.to_ascii_lowercase();
            match key.to_ascii_lowercase().as_str() {
                "title" if !value.is_empty() => s.title = Some(value.clone()),
                "look" => {
                    s.look = match word.as_str() {
                        "light" => Some(Look::Light),
                        "dark" => Some(Look::Dark),
                        _ => None,
                    }
                }
                "aspect" => s.aspect = aspect(&word).unwrap_or(s.aspect),
                "slide-level" => s.slide_level = word.parse().ok().filter(|l| (1..=6).contains(l)),
                "title-font" if !value.is_empty() => s.title_font = Some(value.clone()),
                "body-font" if !value.is_empty() => s.body_font = Some(value.clone()),
                "duration" => s.minutes = minutes(&word),
                "advance" => s.advance = seconds(&word),
                "loop" => {
                    s.repeats = match word.as_str() {
                        "yes" | "true" | "on" => Some(true),
                        "no" | "false" | "off" => Some(false),
                        _ => None,
                    }
                }
                "notes" => s.paragraphs = word == "paragraphs",
                _ => {}
            }
        }
        s
    }

    pub fn names_fonts(&self) -> bool {
        self.title_font.is_some() || self.body_font.is_some()
    }

    /// Finds the fonts it names among `there` (every family there is), in
    /// whatever case they are written. Those that aren't there are left
    /// to Olo's, and returned.
    pub fn find_fonts(&mut self, there: &[String]) -> Vec<String> {
        let mut missing = Vec::new();
        for font in [&mut self.title_font, &mut self.body_font] {
            let Some(name) = font.take() else { continue };
            *font = there.iter().find(|f| f.eq_ignore_ascii_case(&name)).cloned();
            if font.is_none() && !missing.contains(&name) {
                missing.push(name);
            }
        }
        missing
    }

    /// A slide's width in its own units.
    pub fn width(&self) -> f32 {
        (HEIGHT * self.aspect.0 as f32 / self.aspect.1 as f32).round()
    }
}

/// A number and what follows it: `20 min`.
fn number(value: &str) -> Option<(u32, &str)> {
    let digits = value.find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len());
    let (number, unit) = value.split_at(digits);
    Some((number.parse().ok()?, unit.trim()))
}

/// `20`, or `20 min` and the like: ten hours at most.
fn minutes(value: &str) -> Option<u32> {
    number(value).filter(|(n, unit)| (1..=600).contains(n) && (unit.is_empty() || unit.starts_with('m'))).map(|(n, _)| n)
}

/// `15`, `15 s` or `2 min`, in seconds: a day at most.
pub fn seconds(value: &str) -> Option<u32> {
    let (n, unit) = number(value.trim())?;
    let each = match unit {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        _ => return None,
    };
    n.checked_mul(each).filter(|n| (1..=86_400).contains(n))
}

/// `4:3` and the like. No wider than 4 to 1, nor taller.
fn aspect(value: &str) -> Option<(u32, u32)> {
    let (w, h) = value.split_once(':')?;
    let (w, h) = (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?);
    (w > 0 && h > 0 && w <= 1000 && h <= 1000 && w <= 4 * h && h <= 4 * w).then_some((w, h))
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Slide {
    /// Its first heading, or its first words; empty for one with none.
    pub title: String,
    pub blocks: Vec<Block>,
    pub notes: Vec<Block>,
    /// The line of the file it starts on, from 1.
    pub line: usize,
    /// It opens the deck or a part of it: its heading is above the level
    /// that starts slides, so with a line or two under it (who gives the
    /// talk, and when) it is a title.
    pub part: bool,
    /// Its own `advance`, over the deck's.
    pub advance: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Deck {
    pub settings: Settings,
    pub slides: Vec<Slide>,
    /// The heading level that starts a slide.
    pub level: u8,
    /// Its sections are all on one slide, text being right under its only
    /// title: the level their headings are, which would part them.
    pub sections: Option<u8>,
    /// The pictures it names, whether or not there is one to show.
    pub pictures: Pictures,
    /// The line each block of the document starts on, in order, for the
    /// slide of what a reading view shows ([`Deck::at_block`]).
    blocks: Vec<usize>,
}

/// Whether the file at `path` is Markdown by its name: what Present makes
/// slides of.
pub fn presents(path: &Path) -> bool {
    // (Those StyledEdit writes Markdown under.)
    const NAMES: [&str; 10] = ["md", "markdown", "mdown", "mkd", "mkdn", "mdwn", "mdtxt", "mdtext", "mdx", "ronn"];
    path.extension().is_some_and(|e| NAMES.iter().any(|md| e.eq_ignore_ascii_case(md)))
}

/// The slides of the Markdown document at `path`, headings starting them
/// at `level`; for None at the level the document says, or by Pandoc's
/// rule.
pub fn read(path: &Path, level: Option<u8>) -> Result<Deck, String> {
    read_again(path, level, &Pictures::default())
}

/// [`read`] of a document that shows already. A picture that can't be
/// read just now is as it was `before` ([`Deck::pictures`]).
pub fn read_again(path: &Path, level: Option<u8>, before: &Pictures) -> Result<Deck, String> {
    Ok(parse_over(&doc::read_text(path)?, path.parent(), level, before))
}

/// The slides `text` makes, its pictures found from `dir`.
pub fn parse(text: &str, dir: Option<&Path>, level: Option<u8>) -> Deck {
    parse_over(text, dir, level, &Pictures::default())
}

fn parse_over(text: &str, dir: Option<&Path>, level: Option<u8>, before: &Pictures) -> Deck {
    let read = doc::read_slides(text, dir, before);
    let settings = Settings::read(&read.front);
    let level = level.or(settings.slide_level).unwrap_or_else(|| slide_level(&read.blocks));
    let mut slides = split(read.blocks, &read.lines, level);
    for (i, slide) in slides.iter_mut().enumerate() {
        slide.title = title(&slide.blocks);
        slide.part = i == 0 || matches!(slide.blocks.first(), Some((_, Block::Heading(l, _))) if *l < level);
    }
    let sections = if settings.slide_level.is_none() { sections(&slides, level) } else { None };
    // Each note with its line, so a slide's come in the order written.
    let mut notes: Vec<Vec<(usize, Vec<Block>)>> = vec![Vec::new(); slides.len()];
    if settings.paragraphs {
        for (slide, notes) in slides.iter_mut().zip(&mut notes) {
            take_paragraphs(slide, notes);
        }
    }
    for (line, said) in read.comments {
        if slides.is_empty() {
            continue;
        }
        let of = slides.partition_point(|s| s.line <= line).saturating_sub(1);
        if setting_only(&said) {
            slides[of].advance = said.lines().find_map(advance).or(slides[of].advance);
            continue;
        }
        notes[of].push((line, doc::parse_markdown(&unindented(&said))));
    }
    for (slide, mut notes) in slides.iter_mut().zip(notes) {
        notes.sort_by_key(|(line, _)| *line);
        slide.notes = notes.into_iter().flat_map(|(_, blocks)| blocks).collect();
    }
    Deck {
        settings,
        slides: slides.into_iter().map(|s| Slide { line: s.line, title: s.title, blocks: s.blocks.into_iter().map(|(_, b)| b).collect(), notes: s.notes, part: s.part, advance: s.advance }).collect(),
        level,
        sections,
        pictures: read.pictures,
        blocks: read.lines,
    }
}

/// A slide being made: its blocks keep their lines.
#[derive(Default)]
struct Making {
    title: String,
    blocks: Vec<(usize, Block)>,
    notes: Vec<Block>,
    line: usize,
    part: bool,
    advance: Option<u32>,
}

/// The highest heading level followed by content (not a heading, a rule
/// or the document's end) somewhere in `blocks`; every heading's when
/// none is.
fn slide_level(blocks: &[Block]) -> u8 {
    blocks
        .windows(2)
        .filter_map(|pair| match pair {
            [Block::Heading(level, _), next] if !matches!(next, Block::Heading(..) | Block::Rule) => Some(*level),
            _ => None,
        })
        .min()
        .unwrap_or(6)
}

/// The level of the sections under the document's only heading at `level`,
/// when two or more of them are on one slide ([`Deck::sections`]).
fn sections(slides: &[Making], level: u8) -> Option<u8> {
    let headings = |slide: &Making| {
        let mut quotes = 0usize;
        let mut levels = Vec::new();
        for (_, block) in &slide.blocks {
            match block {
                Block::QuoteStart(_) => quotes += 1,
                Block::QuoteEnd => quotes = quotes.saturating_sub(1),
                Block::Heading(l, _) if quotes == 0 => levels.push(*l),
                _ => {}
            }
        }
        levels
    };
    let on: Vec<Vec<u8>> = slides.iter().map(headings).collect();
    if on.iter().flatten().filter(|l| **l <= level).count() != 1 {
        return None;
    }
    on.iter().find_map(|levels| {
        let under = levels.iter().copied().filter(|l| *l > level).min()?;
        (levels.iter().filter(|l| **l == under).count() > 1).then_some(under)
    })
}

fn split(blocks: Vec<Block>, lines: &[usize], level: u8) -> Vec<Making> {
    // What the rules part first, each from its rule's line.
    let mut parts: Vec<(usize, Vec<(usize, Block)>)> = vec![(1, Vec::new())];
    let mut quotes = 0usize;
    for (block, line) in blocks.into_iter().zip(lines.iter().copied()) {
        match block {
            Block::Rule if quotes == 0 => parts.push((line, Vec::new())),
            block => {
                match block {
                    Block::QuoteStart(_) => quotes += 1,
                    Block::QuoteEnd => quotes = quotes.saturating_sub(1),
                    _ => {}
                }
                if let Some((_, part)) = parts.last_mut() {
                    part.push((line, block));
                }
            }
        }
    }
    let ruled = parts.len() > 1;
    let mut slides = Vec::new();
    for (start, part) in parts {
        if part.is_empty() {
            continue;
        }
        // A title and its subtitle between two rules are one slide: the
        // rules say so, whatever levels they are.
        let whole = ruled && subtitled(&part);
        let mut now = Making { line: start, ..Default::default() };
        let mut quotes = 0usize;
        for (line, block) in part {
            match &block {
                Block::QuoteStart(_) => quotes += 1,
                Block::QuoteEnd => quotes = quotes.saturating_sub(1),
                Block::Heading(l, _) if quotes == 0 && *l <= level && !whole && !now.blocks.is_empty() => {
                    slides.push(std::mem::replace(&mut now, Making { line, ..Default::default() }));
                }
                _ => {}
            }
            now.blocks.push((line, block));
        }
        slides.push(now);
    }
    slides
}

/// Nothing but headings, each deeper than the one above it.
fn subtitled(part: &[(usize, Block)]) -> bool {
    let mut above = 0;
    part.iter().all(|(_, b)| match b {
        Block::Heading(l, _) if *l > above => {
            above = *l;
            true
        }
        _ => false,
    })
}

/// Moves the slide's own paragraphs (not a quote's or a list's) to its
/// notes.
fn take_paragraphs(slide: &mut Making, notes: &mut Vec<(usize, Vec<Block>)>) {
    let mut quotes = 0usize;
    for (line, block) in std::mem::take(&mut slide.blocks) {
        match block {
            Block::QuoteStart(_) => quotes += 1,
            Block::QuoteEnd => quotes = quotes.saturating_sub(1),
            _ => {}
        }
        if quotes == 0 && matches!(block, Block::Para(_)) {
            notes.push((line, vec![block]));
        } else {
            slide.blocks.push((line, block));
        }
    }
}

/// A comment's lines moved to the margin together, so that notes indented
/// under their `<!--` aren't read as code.
fn unindented(text: &str) -> String {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let indent = |l: &str| l.len() - l.trim_start_matches([' ', '\t']).len();
    let by = rest.lines().filter(|l| !l.trim().is_empty()).map(indent).min().unwrap_or(0);
    let mut out = first.trim_start().to_owned();
    for line in rest.lines() {
        out.push('\n');
        out.push_str(line.get(by..).unwrap_or(""));
    }
    out
}

/// What a line of a comment sets a slide's own time to.
fn advance(line: &str) -> Option<u32> {
    line.split_once(':').filter(|(key, _)| key.trim() == "advance").and_then(|(_, value)| seconds(value))
}

/// Whether a comment only sets something: the slide's time, or, for
/// another program, Marp's directives and `fit`, and the checkers' that
/// people keep in Markdown.
fn setting_only(comment: &str) -> bool {
    const MARP: [&str; 24] = [
        "marp",
        "theme",
        "style",
        "headingDivider",
        "size",
        "math",
        "title",
        "author",
        "description",
        "keywords",
        "url",
        "image",
        "lang",
        "transition",
        "paginate",
        "header",
        "footer",
        "class",
        "color",
        "backgroundColor",
        "backgroundImage",
        "backgroundPosition",
        "backgroundRepeat",
        "backgroundSize",
    ];
    let text = comment.trim();
    if text.is_empty() || text == "fit" || text.starts_with("prettier-ignore") || text.starts_with("markdownlint-") {
        return true;
    }
    let mut any = false;
    comment.lines().filter(|l| !l.trim().is_empty()).all(|line| {
        // (Indented under a directive: more of its value.)
        if any && line.starts_with([' ', '\t']) {
            return true;
        }
        any = advance(line).is_some() || line.trim().split_once(':').is_some_and(|(key, _)| MARP.contains(&key.trim_start_matches(['_', '$'])));
        any
    })
}

fn plain(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title(blocks: &[(usize, Block)]) -> String {
    let heading = blocks.iter().find_map(|(_, b)| match b {
        Block::Heading(_, spans) => Some(plain(spans)).filter(|t| !t.is_empty()),
        _ => None,
    });
    let first = || {
        blocks.iter().find_map(|(_, b)| match b {
            Block::Para(spans) | Block::Item(_, _, spans) => Some(plain(spans)),
            Block::PictureFile { alt, .. } | Block::Picture { alt, .. } => Some(alt.trim().to_owned()),
            _ => None,
        })
    };
    let title = heading.or_else(first).unwrap_or_default();
    match title.char_indices().nth(80) {
        Some((at, _)) => format!("{}…", title[..at].trim_end()),
        None => title,
    }
}

/// What `blocks` say, a line a block: what an agent reads of a slide or
/// its notes.
pub fn words(blocks: &[Block]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            Block::Heading(_, spans) | Block::Para(spans) => lines.push(plain(spans)),
            Block::Item(depth, mark, spans) => {
                let indent = "  ".repeat(*depth as usize);
                lines.push(if mark.is_empty() { format!("{indent}  {}", plain(spans)) } else { format!("{indent}{mark} {}", plain(spans)) });
            }
            Block::QuoteStart(Some(callout)) => lines.push(callout.title().to_owned()),
            Block::Code { lines: code, .. } => lines.extend(code.iter().cloned()),
            Block::Table { rows, .. } => lines.extend(rows.iter().map(|row| row.iter().map(|cell| plain(cell)).collect::<Vec<_>>().join("\t"))),
            Block::Picture { alt, .. } | Block::PictureFile { alt, .. } => lines.push(alt.trim().to_owned()),
            Block::QuoteStart(None) | Block::QuoteEnd | Block::Rule => {}
        }
    }
    lines.retain(|l| !l.trim().is_empty());
    lines.join("\n")
}

impl Deck {
    /// The slide line `line` of the file is on, from 0.
    pub fn at_line(&self, line: usize) -> usize {
        self.slides.partition_point(|s| s.line <= line).saturating_sub(1)
    }

    /// The slide block `i` of the document, as its reading view has them,
    /// is on.
    pub fn at_block(&self, i: usize) -> usize {
        self.blocks.get(i).map_or(self.slides.len().saturating_sub(1), |line| self.at_line(*line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(deck: &Deck) -> Vec<&str> {
        deck.slides.iter().map(|s| s.title.as_str()).collect()
    }

    fn notes(deck: &Deck) -> Vec<String> {
        deck.slides.iter().map(|s| words(&s.notes)).collect()
    }

    #[test]
    fn an_ordinary_document_is_a_deck_at_its_slide_level() {
        let mut deck = parse(
            "---\ntitle: \"Olo: a talk\"\nlook: dark # the room is dark\naspect: 4:3\nduration: 20 min\nbody-font: noto serif\ntitle-font: Gone\n---\n\n# Olo\n\n<!-- Say hello. -->\n\n## Why\n\n- fast\n- light\n\n<!--\n  Two **reasons**:\n\n  - one\n  - two\n-->\n\n### Detail\n\nMore.\n\n## How\n\nWith kits.\n\n# Part two\n\n## Last\n\nBye.\n",
            None,
            None,
        );
        assert_eq!(titles(&deck), ["Olo", "Why", "How", "Part two", "Last"]);
        assert_eq!(notes(&deck), ["Say hello.", "Two reasons:\n• one\n• two", "", "", ""]);
        assert_eq!(words(&deck.slides[1].blocks), "Why\n• fast\n• light\nDetail\nMore.");
        assert_eq!((deck.settings.title.as_deref(), deck.settings.look, deck.settings.width()), (Some("Olo: a talk"), Some(Look::Dark), 1440.0));
        assert_eq!((deck.settings.minutes, deck.settings.find_fonts(&["Noto Sans".into(), "Noto Serif".into()])), (Some(20), vec!["Gone".to_owned()]));
        assert_eq!((deck.settings.title_font.as_deref(), deck.settings.body_font.as_deref()), (None, Some("Noto Serif")));
        assert_eq!(deck.slides.iter().map(|s| s.part).collect::<Vec<_>>(), [true, false, false, true, false]);
        // The caret's line names its slide: in the front matter the
        // first, on a slide's last line that one.
        assert_eq!([1, 10, 13, 14, 29, 31].map(|l| deck.at_line(l)), [0, 0, 0, 1, 1, 2]);
    }

    #[test]
    fn decks_written_for_deckset_and_marp_split_as_they_do_there() {
        // Deckset: rules, a heading under each, a title with a subtitle.
        let deckset =
            parse("# Title\n\n## With a subtitle\n\n---\n\n## First\n\ntext\n\n---\n\n## Second\n\n### And more\n\ntext\n\n---\n\n![](https://example.com/a.png)\n\nJust words\n", None, None);
        assert_eq!(titles(&deckset), ["Title", "First", "Second", "Just words"]);
        // Marp: front matter, directives that are no notes, notes that
        // are, and rules with no blank line under them.
        let marp = parse(
            "---\nmarp: true\ntheme: default\n---\n<!-- _class: lead -->\n# Hello <!-- fit -->\n<!-- Smile: they can see you. -->\n\n---\n# Agenda\n- one\n\n<!--\npaginate: true\nstyle: |\n  h1 { color: red }\n-->\n\n---\n\n---\n# End\ntext\n",
            None,
            None,
        );
        assert_eq!(titles(&marp), ["Hello", "Agenda", "End"]);
        assert_eq!(notes(&marp), ["Smile: they can see you.", "", ""]);
    }

    #[test]
    fn the_front_matter_says_the_level_and_whose_the_paragraphs_are() {
        let text = "slide-level: 1\nnotes: paragraphs\n---\n\n# One\n\nSpoken first.\n\n- shown\n\n<!-- Then this. -->\n\nAnd last.\n\n## Under one\n\n> Quoted, shown\n\n# Two\n";
        let deck = parse(&format!("---\n{text}"), None, None);
        assert_eq!(titles(&deck), ["One", "Two"]);
        assert_eq!(notes(&deck), ["Spoken first.\nThen this.\nAnd last.", ""]);
        assert_eq!(words(&deck.slides[0].blocks), "One\n• shown\nUnder one\nQuoted, shown");
        // As Logseq writes a page's properties, with `---` and without.
        let page = text.replacen(": ", ":: ", 2);
        for page in [format!("---\n{page}"), page.replacen("---\n", "", 1)] {
            let page = parse(&page, None, None);
            assert_eq!((titles(&page), notes(&page)), (titles(&deck), notes(&deck)));
        }
    }

    #[test]
    fn rules_and_headings_that_are_no_breaks() {
        // In code and in a quote nothing breaks; a deck that opens with a
        // rule has no front matter; headings alone are a slide each.
        assert_eq!(titles(&parse("# A\n\n```\n---\n# not one\n```\n\n> # quoted\n>\n> ---\n>\n> text\n", None, None)), ["A"]);
        assert_eq!(titles(&parse("---\n# A\ntext\n\n---\n# B\ntext\n", None, None)), ["A", "B"]);
        assert_eq!(titles(&parse("# A\n\n## B\n\n# C\n", None, None)), ["A", "B", "C"]);
        assert!(parse("", None, None).slides.is_empty() && parse("---\n\n---\n", None, None).slides.is_empty());
    }
    /// A title with a line under it, then sections: Pandoc's rule has all
    /// of it on one slide, and the person is asked. A file that says its
    /// own level isn't asked about, and what is chosen wins over it.
    #[test]
    fn sections_left_on_one_slide_are_said_and_can_be_parted() {
        let text = "# Autumn update\n\nWhat the team did\n\n## Shipped\n\n- search\n\n### Detail\n\nmore\n\n## Learned\n\n- links\n";
        let whole = parse(text, None, None);
        assert_eq!((titles(&whole), whole.level, whole.sections), (vec!["Autumn update"], 1, Some(2)));
        let parted = parse(text, None, whole.sections);
        assert_eq!((titles(&parted), parted.level, parted.sections), (vec!["Autumn update", "Shipped", "Learned"], 2, None));
        let own = format!("---\nslide-level: 1\n---\n{text}");
        assert_eq!((parse(&own, None, None).slides.len(), parse(&own, None, None).sections), (1, None));
        assert_eq!(parse(&own, None, Some(2)).slides.len(), 3);
        // Parted already, by its rules or by more headings of the level:
        // nothing to ask.
        assert_eq!(parse("# Talk\n\nHello\n\n---\n\n## One\n\na\n\n---\n\n## Two\n\nb\n", None, None).sections, None);
        assert_eq!(parse("# One\n\na\n\n## x\n\n## y\n\n# Two\n\nb\n", None, None).sections, None);
    }

    /// A file can say how long its slides show. Words that only look
    /// like a setting stay the speaker's note.
    #[test]
    fn slides_can_have_a_time() {
        let deck = parse("---\nadvance: 2 min\nloop: yes\n---\n# One\n\n# Two\n\n<!-- advance: 5 -->\n\n<!-- Smile. -->\n\n# Three\n\n<!-- advance: the slide when they laugh -->\n", None, None);
        assert_eq!((deck.settings.advance, deck.settings.repeats), (Some(120), Some(true)));
        assert_eq!(deck.slides.iter().map(|s| s.advance).collect::<Vec<_>>(), [None, Some(5), None]);
        assert_eq!(notes(&deck), ["", "Smile.", "advance: the slide when they laugh"]);
        for (said, seconds) in [("15", Some(15)), ("15 s", Some(15)), ("90sec", Some(90)), ("0", None), ("2 hours", None), ("90000", None), ("soon", None)] {
            assert_eq!(parse(&format!("---\nadvance: {said}\n---\n# A\n"), None, None).settings.advance, seconds, "{said}");
        }
    }
}
