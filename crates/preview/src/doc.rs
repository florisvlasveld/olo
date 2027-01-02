//! Formatted documents (Markdown, Word, OpenDocument text and slides,
//! RTF, PowerPoint) as blocks of styled text, and spreadsheets (Excel,
//! OpenDocument, CSV) as tables. All read natively: `olo-richtext` for
//! Word, OpenDocument text and RTF, zip + XML for slides, calamine,
//! pulldown-cmark.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use olo_theme::Syntax;

use super::load::{Body, Image, Update, open_regular_file, read_document, reopen_regular_file};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: bool,
    /// Where a link goes (Markdown's; office documents' links have none).
    pub url: Option<String>,
}

/// How a table's column lines up its cells.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

/// A GitHub alert: a quote that starts `[!NOTE]` and the like.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Callout {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl Callout {
    pub fn title(self) -> &'static str {
        match self {
            Callout::Note => "Note",
            Callout::Tip => "Tip",
            Callout::Important => "Important",
            Callout::Warning => "Warning",
            Callout::Caution => "Caution",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Heading(u8, Vec<Span>),
    Para(Vec<Span>),
    /// A list item: nesting depth and its bullet, number or task box
    /// ("☐", "☑"); "" for a further paragraph of the item above.
    Item(u8, String, Vec<Span>),
    /// A block quote begins (a callout's, if it is one): what comes
    /// before its `QuoteEnd` is quoted. They nest.
    QuoteStart(Option<Callout>),
    QuoteEnd,
    /// Code: its lines, each line's token classes (byte ranges; none when
    /// its language is unknown), indented `depth` list levels.
    Code {
        lines: Vec<String>,
        tokens: Vec<Vec<(u32, u32, Syntax)>>,
        depth: u8,
    },
    /// Rows of cells, the first the header; each column's alignment.
    Table {
        align: Vec<Align>,
        rows: Vec<Row>,
    },
    /// A picture on its own (Markdown's, from beside the document), at
    /// most `MAX_PICTURE` wide.
    Picture {
        image: Image,
        alt: String,
    },
    /// A picture on a slide (`read_slides`): its file and its size in
    /// pixels, decoded when its slide is about to show.
    PictureFile {
        path: std::path::PathBuf,
        size: (u32, u32),
        alt: String,
    },
    Rule,
}

impl Block {
    /// A table of plain cells, lined up left.
    pub fn plain_table(rows: Vec<Vec<String>>) -> Block {
        let rows = rows.into_iter().map(|r| r.into_iter().map(|text| vec![Span { text, ..Default::default() }]).collect()).collect();
        Block::Table { align: Vec::new(), rows }
    }
}

/// A table's row: its cells, each its text.
pub type Row = Vec<Vec<Span>>;

/// Rows shown per sheet.
const MAX_ROWS: usize = 5000;
const MAX_COLS: usize = 200;
/// A Markdown document's pictures: at most this many, this wide (pixels).
const MAX_PICTURES: usize = 64;
const MAX_PICTURE: u32 = 2400;

// ---- Markdown -------------------------------------------------------------

pub fn markdown(path: &Path) -> Result<Update, String> {
    markdown_while(path, &AtomicBool::new(false))
}

pub(crate) fn markdown_while(path: &Path, cancel: &AtomicBool) -> Result<Update, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(std::io::ErrorKind::Interrupted.to_string());
    }
    let text = read_text(path)?;
    let blocks = parse_markdown_while(&text, path.parent(), cancel);
    Ok(Update::Body(Body::Rich { blocks, note: olo_kit_base::tr!("Markdown document").into() }))
}

pub(crate) fn read_text(path: &Path) -> Result<String, String> {
    let mut data = Vec::new();
    let (file, _) = open_regular_file(path)?;
    file.take(4 << 20).read_to_end(&mut data).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

pub fn parse_markdown(text: &str) -> Vec<Block> {
    parse_markdown_in(text, None)
}

/// A Markdown document as read: its blocks, and what the reading view
/// leaves out of them.
#[derive(Debug, Default, PartialEq)]
pub struct Markdown {
    /// Front matter's settings (`key: value` lines), in order.
    pub front: Vec<(String, String)>,
    pub blocks: Vec<Block>,
    /// The line of the file each block starts on, from 1.
    pub lines: Vec<usize>,
    /// Its HTML comments, each with the line it starts on.
    pub comments: Vec<(usize, String)>,
    /// For slides: every picture on this computer it names, there or not,
    /// and the size of each one that shows.
    pub pictures: Pictures,
}

/// Pictures a deck names, by their files. No size: there is none to show.
pub type Pictures = HashMap<std::path::PathBuf, Option<(u32, u32)>>;

/// Where YAML front matter ends in `text`, if it starts with some: `---`
/// alone on the first line, settings, then `---` or `...`. A first line
/// that isn't a setting (a heading under a deck's opening rule) makes it
/// none: the lines are the document's. `setting` reads a line.
fn front_matter(text: &str, setting: fn(&str) -> Option<(&str, &str)>) -> Option<(&str, usize)> {
    let start = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let mut lines = text[start..].split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let from = start + first.len();
    let mut at = from;
    let mut settings = false;
    for line in lines {
        if matches!(line.trim_end(), "---" | "...") {
            return settings.then_some((&text[from..at], at + line.len()));
        }
        if !settings {
            let t = line.trim_end();
            if t.starts_with('#') && !t.starts_with("##") && t.contains(':') {
                // (A YAML comment before the first setting.)
            } else if setting(t).is_some() {
                settings = true;
            } else {
                return None;
            }
        }
        at += line.len();
    }
    None
}

/// A front matter line's `key: value`, its quotes taken off; None for one
/// that is part of the value above it.
fn setting(line: &str) -> Option<(&str, &str)> {
    keyed(line, ":")
}

/// A page property as Logseq writes it, `key:: value`.
fn property(line: &str) -> Option<(&str, &str)> {
    keyed(line, "::")
}

fn either(line: &str) -> Option<(&str, &str)> {
    setting(line).or_else(|| property(line))
}

/// The properties a page of Logseq's opens with, no `---` around them, and
/// where they end.
fn properties(text: &str) -> Option<(&str, usize)> {
    let start = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let end = start + text[start..].split_inclusive('\n').take_while(|line| property(line.trim_end()).is_some()).map(str::len).sum::<usize>();
    (end > start).then(|| (&text[start..end], end))
}

fn keyed<'a>(line: &'a str, colons: &str) -> Option<(&'a str, &'a str)> {
    let (key, value) = line.split_once(colons)?;
    let word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    if key.is_empty() || !key.chars().all(word) || !(value.is_empty() || value.starts_with([' ', '\t'])) {
        return None;
    }
    let value = value.trim();
    let quoted = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q).and_then(|v| v.split_once(*q)).map(|(v, _)| v));
    Some((key, quoted.unwrap_or_else(|| value.split(" #").next().unwrap_or(value).trim_end())))
}

/// What a Markdown parse is in the middle of.
#[derive(Default)]
struct Md<'a> {
    blocks: Vec<Block>,
    /// Where each block starts in the text, and the one being read.
    starts: Vec<usize>,
    at: usize,
    spans: Vec<Span>,
    style: Span,
    /// Open lists: the next number, if ordered.
    lists: Vec<Option<u64>>,
    /// The open item's mark, until its first paragraph takes it.
    mark: Option<String>,
    quotes: usize,
    code: Option<(String, String)>,
    table: Option<(Vec<Align>, Vec<Row>)>,
    cell: Vec<Span>,
    /// An image's address and its alt text so far.
    image: Option<(String, String)>,
    /// Inside an HTML comment (it may run over several events): where it
    /// starts and what it says so far.
    comment: Option<(usize, String)>,
    comments: Vec<(usize, String)>,
    /// Where the document is: its pictures are found from here.
    dir: Option<&'a Path>,
    pictures: usize,
    /// Pictures stay files (`Block::PictureFile`), and what each was when
    /// the document was last read.
    files: Option<&'a Pictures>,
    named: Pictures,
}

impl Md<'_> {
    fn add(&mut self, block: Block) {
        self.blocks.push(block);
        self.starts.push(self.at);
    }

    /// The text so far as a paragraph (or a list item's, or the rest of
    /// one).
    fn flush(&mut self) {
        if self.spans.iter().all(|s| s.text.trim().is_empty()) {
            self.spans.clear();
            return;
        }
        // No break or space at either end.
        while self.spans.last().is_some_and(|s| s.text.trim().is_empty()) {
            self.spans.pop();
        }
        let mut s = std::mem::take(&mut self.spans);
        if let Some(first) = s.first_mut() {
            first.text = first.text.trim_start().to_owned();
        }
        if let Some(last) = s.last_mut() {
            last.text = last.text.trim_end().to_owned();
        }
        let block = match self.lists.len() {
            0 => Block::Para(s),
            n => Block::Item(n as u8 - 1, self.mark.take().unwrap_or_default(), s),
        };
        self.add(block);
    }

    fn push(&mut self, text: &str) {
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(text);
        } else if self.table.is_some() {
            self.cell.push(Span { text: text.to_owned(), ..self.style.clone() });
        } else {
            self.spans.push(Span { text: text.to_owned(), ..self.style.clone() });
        }
    }

    /// An image ends: a picture of its own if it is beside the document
    /// and can be read, else its alt text, quietly.
    fn image(&mut self, url: &str, alt: String) {
        if let Some(before) = self.files {
            if self.table.is_none()
                && let Some(path) = self.dir.and_then(|d| local(d, url))
            {
                // (There but not to be read, as while another program
                // writes it: it is as it was.)
                let size = picture_size(&path).or_else(|| before.get(&path).copied().flatten().filter(|_| path.exists()));
                self.named.insert(path.clone(), size);
                if let Some(size) = size {
                    self.flush();
                    self.add(Block::PictureFile { path, size, alt });
                    return;
                }
            }
        } else if let Some(path) = self.dir.and_then(|d| local(d, url))
            && self.pictures < MAX_PICTURES
            && self.table.is_none()
            && let Some(image) = picture(&path)
        {
            self.pictures += 1;
            self.flush();
            self.add(Block::Picture { image, alt });
            return;
        }
        if !alt.trim().is_empty() {
            let span = Span { text: alt, italic: true, ..self.style.clone() };
            if self.table.is_some() { self.cell.push(span) } else { self.spans.push(span) }
        }
    }

    /// Raw HTML (at `at` in the text): its text kept, tags dropped,
    /// comments kept apart; `<br>` breaks the line and `<img>` is an
    /// image.
    fn html(&mut self, html: &str, at: usize) {
        let mut rest = html;
        while !rest.is_empty() {
            if let Some((start, mut said)) = self.comment.take() {
                match rest.find("-->") {
                    Some(i) => {
                        said.push_str(&rest[..i]);
                        self.comments.push((start, said));
                        rest = &rest[i + 3..];
                    }
                    None => {
                        said.push_str(rest);
                        self.comment = Some((start, said));
                        return;
                    }
                }
                continue;
            }
            match rest.find('<') {
                Some(i) => {
                    let text = &rest[..i];
                    if !text.trim().is_empty() {
                        self.push(&entities(text));
                    }
                    rest = &rest[i..];
                    if rest.starts_with("<!--") {
                        self.comment = Some((at + html.len() - rest.len(), String::new()));
                        rest = &rest[4..];
                        continue;
                    }
                    let end = rest.find('>').map_or(rest.len(), |e| e + 1);
                    let tag = &rest[..end];
                    let name: String = tag.trim_start_matches(['<', '/']).chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
                    match name.as_str() {
                        "br" => self.push("\n"),
                        "img" => {
                            let url = attribute(tag, "src").unwrap_or_default();
                            self.image(&url, attribute(tag, "alt").unwrap_or_default());
                        }
                        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "details" | "summary" if tag.starts_with("</") => self.flush(),
                        _ => {}
                    }
                    rest = &rest[end..];
                }
                None => {
                    if !rest.trim().is_empty() {
                        self.push(&entities(rest));
                    }
                    return;
                }
            }
        }
    }
}

/// `url` as a file beside `dir`, if it is one (never a web address).
fn local(dir: &Path, url: &str) -> Option<std::path::PathBuf> {
    let url = url.trim();
    if url.is_empty() || url.contains("://") && !url.starts_with("file://") || url.starts_with("data:") {
        return None;
    }
    let url = url.trim_start_matches("file://");
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let path = Path::new(url);
    Some(if path.is_absolute() { path.to_owned() } else { dir.join(path) })
}

/// A picture from `path`, at most `MAX_PICTURE` wide.
fn picture(path: &Path) -> Option<Image> {
    let (file, _) = open_regular_file(path).ok()?;
    let (img, _) = olo_images::open_file(&file, path).ok()?;
    let img = if img.width() > MAX_PICTURE {
        let h = (img.height() as u64 * MAX_PICTURE as u64 / img.width() as u64).max(1) as u32;
        img.resize_exact(MAX_PICTURE, h, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    Some(super::load::color_image(img.to_rgba8()))
}

/// The size of the picture at `path` as it shows (turned as it says),
/// from its head where the format has it there.
fn picture_size(path: &Path) -> Option<(u32, u32)> {
    use image::{ImageDecoder as _, metadata::Orientation};
    let (file, _) = open_regular_file(path).ok()?;
    let head = || {
        let mut decoder = image::ImageReader::new(BufReader::new(file.try_clone().ok()?)).with_guessed_format().ok()?.into_decoder().ok()?;
        let (w, h) = decoder.dimensions();
        let turned = matches!(decoder.orientation().ok()?, Orientation::Rotate90 | Orientation::Rotate270 | Orientation::Rotate90FlipH | Orientation::Rotate270FlipH);
        Some(if turned { (h, w) } else { (w, h) })
    };
    let size = head().or_else(|| {
        let file = open_regular_file(path).ok()?.0;
        olo_images::open_file(&file, path).ok().map(|(img, _)| (img.width(), img.height()))
    });
    size.filter(|(w, h)| *w > 0 && *h > 0)
}

/// The picture at `path` for a page of a PDF: its file's bytes where a
/// PDF takes them as they are, else as a PNG, turned as it shows.
pub fn picture_to_print(path: &Path) -> Option<Vec<u8>> {
    use image::ImageDecoder as _;
    let file = open_regular_file(path).ok()?.0;
    let reader = image::ImageReader::new(BufReader::new(file.try_clone().ok()?)).with_guessed_format().ok()?;
    let plain = matches!(reader.format(), Some(image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::Gif | image::ImageFormat::WebP))
        && reader.into_decoder().is_ok_and(|mut d| d.orientation().is_ok_and(|o| o == image::metadata::Orientation::NoTransforms));
    if plain {
        return std::fs::read(path).ok();
    }
    let (img, _) = olo_images::open_file(&file, path).ok()?;
    let mut png = std::io::Cursor::new(Vec::new());
    img.to_rgba8().write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some(png.into_inner())
}

/// An HTML tag's attribute (quoted either way, or bare).
fn attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        let before = lower[..at].chars().last();
        if !before.is_some_and(char::is_whitespace) {
            continue;
        }
        let after = tag[from..].trim_start();
        let Some(value) = after.strip_prefix('=') else { continue };
        let value = value.trim_start();
        let v = match value.chars().next() {
            Some(q @ ('"' | '\'')) => value[1..].split(q).next().unwrap_or(""),
            _ => value.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or(""),
        };
        return Some(entities(v));
    }
    None
}

/// HTML's common entities, decoded.
fn entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    s.replace("&nbsp;", "\u{a0}").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&apos;", "'").replace("&amp;", "&")
}

/// Markdown (CommonMark with GitHub's tables, task lists, strikethrough
/// and alerts, and typographer's quotes and dashes) as blocks; pictures
/// are read from `dir`, the document's folder.
pub fn parse_markdown_in(text: &str, dir: Option<&Path>) -> Vec<Block> {
    parse_markdown_while(text, dir, &AtomicBool::new(false))
}

fn parse_markdown_while(text: &str, dir: Option<&Path>, cancel: &AtomicBool) -> Vec<Block> {
    read(text, dir, None, cancel).blocks
}

/// `parse_markdown_in` for slides: what the reading view leaves out too
/// (front matter, comments, each block's line), and pictures as files.
/// `key:: value` is a setting here. The reading view shows such lines, as
/// text they may be. A picture that can't be read just now is as it was
/// `before`.
pub fn read_slides(text: &str, dir: Option<&Path>, before: &Pictures) -> Markdown {
    read(text, dir, Some(before), &AtomicBool::new(false))
}

fn read(text: &str, dir: Option<&Path>, files: Option<&Pictures>, cancel: &AtomicBool) -> Markdown {
    use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
    // (Read here, not by the parser: it takes `---` and settings anywhere
    // in a document for front matter, a slide of a deck among them.)
    let found = if files.is_some() { front_matter(text, either).or_else(|| properties(text)) } else { front_matter(text, setting) };
    let (front, body) = found.unwrap_or(("", 0));
    let front = front.lines().filter_map(either).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
    let mut md = Md { dir, files, ..Default::default() };
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_SMART_PUNCTUATION | Options::ENABLE_GFM;
    if cancel.load(Ordering::Relaxed) {
        return Markdown::default();
    }
    for (ev, range) in Parser::new_ext(&text[body..], options).into_offset_iter() {
        if cancel.load(Ordering::Relaxed) {
            return Markdown::default();
        }
        // (What came before ends as this starts: it keeps its own place.)
        if let Event::Start(Tag::Heading { .. } | Tag::List(_) | Tag::Item | Tag::BlockQuote(_) | Tag::CodeBlock(_) | Tag::Table(_) | Tag::Paragraph | Tag::HtmlBlock) | Event::Rule = &ev {
            md.flush();
            md.at = range.start;
        }
        match ev {
            Event::End(TagEnd::Heading(level)) => {
                let s = std::mem::take(&mut md.spans);
                md.add(Block::Heading(level as u8, s));
            }
            Event::Start(Tag::List(start)) => md.lists.push(start),
            Event::End(TagEnd::List(_)) => {
                md.flush();
                md.lists.pop();
            }
            Event::Start(Tag::Item) => {
                md.mark = Some(match md.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}.", *n - 1)
                    }
                    _ => ["•", "◦", "▪"][(md.lists.len().max(1) - 1) % 3].into(),
                });
            }
            Event::End(TagEnd::Item | TagEnd::Paragraph | TagEnd::HtmlBlock) => md.flush(),
            Event::TaskListMarker(done) => md.mark = Some(if done { "☑" } else { "☐" }.into()),
            Event::Start(Tag::BlockQuote(kind)) => {
                md.quotes += 1;
                md.add(Block::QuoteStart(kind.map(|k| match k {
                    BlockQuoteKind::Note => Callout::Note,
                    BlockQuoteKind::Tip => Callout::Tip,
                    BlockQuoteKind::Important => Callout::Important,
                    BlockQuoteKind::Warning => Callout::Warning,
                    BlockQuoteKind::Caution => Callout::Caution,
                })));
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                md.flush();
                md.quotes = md.quotes.saturating_sub(1);
                md.add(Block::QuoteEnd);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split([' ', ',', '{']).next().unwrap_or("").to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                md.code = Some((lang, String::new()));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, c)) = md.code.take() {
                    let (lines, tokens) = super::text::fenced_while(&lang, c.trim_end_matches('\n'), cancel);
                    let depth = md.lists.len() as u8;
                    md.add(Block::Code { lines, tokens, depth });
                }
            }
            Event::Start(Tag::Table(align)) => {
                let align = align
                    .iter()
                    .map(|a| match a {
                        pulldown_cmark::Alignment::Center => Align::Center,
                        pulldown_cmark::Alignment::Right => Align::Right,
                        _ => Align::Left,
                    })
                    .collect();
                md.table = Some((align, Vec::new()));
            }
            Event::End(TagEnd::Table) => {
                if let Some((align, rows)) = md.table.take() {
                    md.add(Block::Table { align, rows });
                }
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                if let Some((_, rows)) = &mut md.table {
                    rows.push(Vec::new());
                }
            }
            Event::End(TagEnd::TableCell) => {
                let cell = std::mem::take(&mut md.cell);
                if let Some(row) = md.table.as_mut().and_then(|t| t.1.last_mut()) {
                    row.push(cell);
                }
            }
            Event::Start(Tag::Emphasis) => md.style.italic = true,
            Event::End(TagEnd::Emphasis) => md.style.italic = false,
            Event::Start(Tag::Strong) => md.style.bold = true,
            Event::End(TagEnd::Strong) => md.style.bold = false,
            Event::Start(Tag::Strikethrough) => md.style.strike = true,
            Event::End(TagEnd::Strikethrough) => md.style.strike = false,
            Event::Start(Tag::Link { dest_url, .. }) => {
                md.style.link = true;
                md.style.url = Some(dest_url.to_string());
            }
            Event::End(TagEnd::Link) => {
                md.style.link = false;
                md.style.url = None;
            }
            Event::Start(Tag::Image { dest_url, .. }) => md.image = Some((dest_url.to_string(), String::new())),
            Event::End(TagEnd::Image) => {
                if let Some((url, alt)) = md.image.take() {
                    md.image(&url, alt);
                }
            }
            Event::Text(t) => match &mut md.code {
                Some((_, c)) => c.push_str(&t),
                None => md.push(&t),
            },
            Event::Code(t) => {
                if let Some((_, alt)) = &mut md.image {
                    alt.push_str(&t);
                } else {
                    let span = Span { text: t.to_string(), code: true, ..md.style.clone() };
                    if md.table.is_some() { md.cell.push(span) } else { md.spans.push(span) }
                }
            }
            Event::InlineHtml(t) | Event::Html(t) => md.html(&t, range.start),
            Event::SoftBreak => md.push(" "),
            Event::HardBreak => md.push("\n"),
            Event::Rule => md.add(Block::Rule),
            _ => {}
        }
    }
    md.flush();
    // (Offsets rise block by block and comment by comment, so each is
    // counted on from the one before.)
    let line_of = |offsets: &mut dyn Iterator<Item = usize>| {
        let (mut line, mut upto) = (1, 0);
        offsets
            .map(|at| {
                let at = at + body;
                if at >= upto {
                    line += text.as_bytes()[upto..at].iter().filter(|b| **b == b'\n').count();
                    upto = at;
                }
                line
            })
            .collect::<Vec<usize>>()
    };
    let lines = line_of(&mut md.starts.iter().copied());
    let comment_lines = line_of(&mut md.comments.iter().map(|c| c.0));
    let comments = comment_lines.into_iter().zip(md.comments).map(|(line, (_, said))| (line, said)).collect();
    Markdown { front, blocks: md.blocks, lines, comments, pictures: md.named }
}

// ---- Office documents -----------------------------------------------------

/// Simplified XML events: local names only.
enum X {
    Start(String, Vec<(String, String)>),
    End(String),
    Text(String),
}

fn xml_events(xml: &str) -> Vec<X> {
    use quick_xml::events::Event;
    let mut r = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    let attrs = |e: &quick_xml::events::BytesStart| {
        e.attributes()
            .flatten()
            .map(|a| {
                let k = a.key.local_name().as_ref().to_owned();
                let v = a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map(|v| v.into_owned()).unwrap_or_default();
                (k, v)
            })
            .collect::<Vec<_>>()
    };
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => out.push(X::Start(e.local_name().as_ref().to_owned(), attrs(&e))),
            Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_owned();
                out.push(X::Start(name.clone(), attrs(&e)));
                out.push(X::End(name));
            }
            Ok(Event::End(e)) => out.push(X::End(e.local_name().as_ref().to_owned())),
            Ok(Event::Text(t)) => out.push(X::Text(t.xml10_content().into_owned())),
            Ok(Event::CData(t)) => out.push(X::Text(AsRef::<str>::as_ref(&t).to_owned())),
            Ok(Event::GeneralRef(r)) => {
                let s = match r.resolve_char_ref() {
                    Ok(Some(c)) => c.to_string(),
                    _ => match r.xml10_content().as_ref() {
                        "amp" => "&".into(),
                        "lt" => "<".into(),
                        "gt" => ">".into(),
                        "quot" => "\"".into(),
                        "apos" => "'".into(),
                        _ => String::new(),
                    },
                };
                out.push(X::Text(s));
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn zip_text(z: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<String> {
    let mut f = z.by_name(name).ok()?;
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    Some(s)
}

pub fn office(path: &Path, ext: &str) -> Result<Update, String> {
    office_while(path, ext, &std::sync::atomic::AtomicBool::new(false))
}

pub(crate) fn office_while(path: &Path, ext: &str, cancel: &std::sync::atomic::AtomicBool) -> Result<Update, String> {
    let unreadable = || "This document can't be read.".to_string();
    if let Some(kind) = match ext {
        "docx" => Some(olo_kit_base::words::tr_keyed("Word Document", "Word document")),
        "odt" => Some(olo_kit_base::words::tr_keyed("OpenDocument Text", "OpenDocument text")),
        "rtf" => Some(olo_kit_base::words::tr_keyed("Rich Text Document", "Rich Text document")),
        _ => None,
    } {
        let (bytes, _) = read_document(path, |_| {}, || cancel.load(std::sync::atomic::Ordering::Relaxed))?;
        let doc = olo_richtext::read_bytes(path, bytes.as_ref()).map_err(|_| unreadable())?;
        return Ok(Update::Body(Body::Rich { blocks: rich(doc), note: kind.into() }));
    }
    let (file, _) = open_regular_file(path)?;
    let mut z = zip::ZipArchive::new(file).map_err(|_| unreadable())?;
    // (A PowerPoint presentation is drawn, slide by slide: `pptx`.)
    let blocks = odf(&zip_text(&mut z, "content.xml").ok_or_else(unreadable)?, true);
    Ok(Update::Body(Body::Rich { blocks, note: olo_kit_base::tr!("OpenDocument presentation").into() }))
}

/// A word processor's document as blocks: headings, paragraphs, lists
/// (numbered as they count), quotations, code and tables. Empty
/// paragraphs are spacing, left out. Pictures aren't shown, and one in
/// the text never runs the words on its two sides together.
pub fn rich(doc: olo_richtext::Document) -> Vec<Block> {
    use olo_richtext as rt;
    // (Pictures in a row, between text that ends and starts with no
    // space, are one plain space: in a link, when both sides are in it.)
    let spans = |spans: &[rt::Span]| -> Vec<Span> {
        let mut out: Vec<Span> = Vec::new();
        let mut pictured = false;
        let mut before: Option<&rt::Span> = None;
        for s in spans {
            if s.picture.is_some() {
                pictured = true;
                continue;
            }
            let Some(first) = s.text.chars().next() else { continue };
            if std::mem::take(&mut pictured)
                && let Some(b) = before
                && b.text.chars().next_back().is_some_and(|c| !c.is_whitespace())
                && !first.is_whitespace()
            {
                let url = b.link.clone().filter(|_| b.link == s.link);
                out.push(Span { text: " ".into(), link: url.is_some(), url, ..Default::default() });
            }
            // Show tabs as four spaces, as the plain text preview does.
            let text = s.text.replace('\t', "    ");
            out.push(Span { text, bold: s.bold, italic: s.italic, code: s.monospace, strike: s.strike, link: s.link.is_some(), url: s.link.clone() });
            before = Some(s);
        }
        out
    };
    let mut blocks = Vec::new();
    let mut quoted = false;
    // Each list level's count so far (a list ends at anything else).
    let mut counts = [0u32; 9];
    for p in &doc.paragraphs {
        let empty = p.table.is_none() && p.spans.iter().all(|s| s.text.trim().is_empty());
        if empty {
            continue;
        }
        if quoted && p.kind != rt::Kind::Quote {
            blocks.push(Block::QuoteEnd);
            quoted = false;
        }
        if p.list.is_none() {
            counts = [0; 9];
        }
        if let Some(t) = &p.table {
            let columns = t.columns();
            let rows = t
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| {
                            // (Its paragraphs a space apart. One with no
                            // text shown, a picture's or an empty one,
                            // is spacing and is left out, as outside a
                            // table.)
                            let mut out: Vec<Span> = Vec::new();
                            for cp in cell {
                                let part = spans(&cp.spans);
                                if part.iter().all(|s| s.text.trim().is_empty()) {
                                    continue;
                                }
                                if !out.is_empty() {
                                    out.push(Span { text: " ".into(), ..Default::default() });
                                }
                                out.extend(part);
                            }
                            out
                        })
                        .collect()
                })
                .collect();
            blocks.push(Block::Table { align: vec![Align::Left; columns], rows });
            continue;
        }
        let text = spans(&p.spans);
        if let Some(l) = p.list {
            let level = (l.level as usize).min(8);
            if l.numbered {
                counts[level] += 1;
            }
            counts[level + 1..].iter_mut().for_each(|c| *c = 0);
            let marker = if l.numbered { format!("{}.", counts[level]) } else { "•".into() };
            blocks.push(Block::Item(level as u8, marker, text));
            continue;
        }
        match p.kind {
            rt::Kind::Title | rt::Kind::Heading1 => blocks.push(Block::Heading(1, text)),
            rt::Kind::Heading2 => blocks.push(Block::Heading(2, text)),
            rt::Kind::Heading3 => blocks.push(Block::Heading(3, text)),
            rt::Kind::Quote => {
                if !quoted {
                    blocks.push(Block::QuoteStart(None));
                    quoted = true;
                }
                blocks.push(Block::Para(text));
            }
            rt::Kind::Code => {
                // One block for neighbouring lines of code.
                let line: String = text.iter().map(|s| s.text.as_str()).collect();
                match blocks.last_mut() {
                    Some(Block::Code { lines, tokens, .. }) => {
                        lines.push(line);
                        tokens.push(Vec::new());
                    }
                    _ => blocks.push(Block::Code { lines: vec![line], tokens: vec![Vec::new()], depth: 0 }),
                }
            }
            rt::Kind::Body => blocks.push(Block::Para(text)),
        }
    }
    if quoted {
        blocks.push(Block::QuoteEnd);
    }
    blocks
}

fn odf(xml: &str, slides: bool) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    let (mut depth, mut in_par, mut heading, mut slide) = (0u8, 0, 0u8, 0);
    let mut in_body = false;
    let mut table: Option<Vec<Vec<String>>> = None;
    let mut cell: Option<String> = None;
    for ev in xml_events(xml) {
        match ev {
            X::Start(n, a) => match n.as_str() {
                "body" => in_body = true,
                "page" if slides => {
                    slide += 1;
                    let name = attr(&a, "name").filter(|n| !n.starts_with("page")).map(str::to_owned);
                    blocks.push(Block::Heading(2, vec![Span { text: name.unwrap_or(format!("Slide {slide}")), ..Default::default() }]));
                }
                "list" => depth += 1,
                "p" => {
                    in_par += 1;
                    heading = 0;
                    spans.clear();
                }
                "h" => {
                    in_par += 1;
                    heading = attr(&a, "outline-level").and_then(|l| l.parse().ok()).unwrap_or(1u8).clamp(1, 6);
                    spans.clear();
                }
                "s" => spans.push(Span { text: " ".repeat(attr(&a, "c").and_then(|c| c.parse().ok()).unwrap_or(1)), ..Default::default() }),
                "tab" => spans.push(Span { text: "    ".into(), ..Default::default() }),
                "line-break" => spans.push(Span { text: "\n".into(), ..Default::default() }),
                "table" => table = Some(Vec::new()),
                "table-row" => {
                    if let Some(t) = &mut table {
                        t.push(Vec::new());
                    }
                }
                "table-cell" => cell = Some(String::new()),
                _ => {}
            },
            X::End(n) => match n.as_str() {
                "list" => depth = depth.saturating_sub(1),
                "p" | "h" => {
                    in_par -= 1;
                    let s = std::mem::take(&mut spans);
                    if let Some(c) = &mut cell {
                        if !c.is_empty() {
                            c.push(' ');
                        }
                        c.push_str(&s.iter().map(|s| s.text.as_str()).collect::<String>());
                    } else if s.iter().all(|s| s.text.trim().is_empty()) && n == "p" {
                        // Empty paragraphs are spacing; skip.
                    } else if n == "h" {
                        blocks.push(Block::Heading(heading, s));
                    } else if depth > 0 {
                        blocks.push(Block::Item(depth - 1, "•".into(), s));
                    } else {
                        blocks.push(Block::Para(s));
                    }
                }
                "table-cell" => {
                    if let (Some(c), Some(row)) = (cell.take(), table.as_mut().and_then(|t| t.last_mut())) {
                        row.push(c);
                    }
                }
                "table" => {
                    if let Some(t) = table.take() {
                        blocks.push(Block::plain_table(t));
                    }
                }
                _ => {}
            },
            X::Text(t) if in_body && in_par > 0 => spans.push(Span { text: t, ..Default::default() }),
            X::Text(_) => {}
        }
    }
    blocks
}

// ---- Spreadsheets ---------------------------------------------------------

pub fn table(path: &Path, ext: &str) -> Result<Update, String> {
    let (file, _) = open_regular_file(path)?;
    if ext == "csv" || ext == "tsv" {
        let mut file = BufReader::with_capacity(4096, file);
        let delimiter = if ext == "tsv" { b'\t' } else { sniff_delimiter(file.fill_buf().map_err(|e| super::load::io_failure(path, &e))?) };
        let mut rdr = csv::ReaderBuilder::new().has_headers(false).flexible(true).delimiter(delimiter).from_reader(file);
        let mut rows = Vec::new();
        let mut total = 0;
        // (A field that isn't UTF-8, a Latin-1 file's accented letter, is
        // shown with U+FFFD for its byte, as text is. A read that fails
        // partway fails the table: what came before isn't all of it.)
        for r in rdr.byte_records() {
            let r = r.map_err(|e| {
                let e = match e.into_kind() {
                    csv::ErrorKind::Io(e) => e,
                    _ => std::io::ErrorKind::InvalidData.into(),
                };
                super::load::io_failure(path, &e)
            })?;
            total += 1;
            if rows.len() < MAX_ROWS {
                rows.push(r.iter().take(MAX_COLS).map(|f| String::from_utf8_lossy(f).into_owned()).collect());
            }
        }
        // (Its header, if it has one, isn't a row.)
        let header = usize::from(super::table::looks_like_header(&rows));
        let count = olo_kit_base::words::grouped_count((total - header) as u64, "1 row", "{n} rows");
        let limited = rows.len() < total;
        let note = if limited {
            let shown = olo_kit_base::numbers::integer((rows.len() - header) as u64);
            olo_kit_base::tr!("Only the first {} of {} are shown and searched.", shown, count)
        } else {
            olo_kit_base::tr!("{} table, {}", if ext == "tsv" { "TSV" } else { "CSV" }, count)
        };
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        return Ok(Update::Body(Body::Table { sheets: vec![(name, std::sync::Arc::new(rows))], limited, note }));
    }
    use calamine::{Data, Reader};
    let mut wb = workbook(path, file).map_err(|e| format!("This spreadsheet can't be read ({e})."))?;
    let mut sheets = Vec::new();
    for name in wb.sheet_names() {
        let Ok(range) = wb.worksheet_range(&name) else { continue };
        let rows: Vec<Vec<String>> = range
            .rows()
            .take(MAX_ROWS)
            .map(|r| {
                r.iter()
                    .take(MAX_COLS)
                    .map(|c| match c {
                        Data::Empty => String::new(),
                        Data::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", *f as i64),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .collect();
        sheets.push((name, std::sync::Arc::new(rows)));
    }
    let n = sheets.len();
    let kind = match ext {
        "ods" => "OpenDocument spreadsheet",
        _ => "Excel spreadsheet",
    };
    let count = olo_kit_base::words::count(n as u64, "1 sheet", "{n} sheets");
    let note = super::load::counted(olo_kit_base::words::tr(kind), &count);
    Ok(Update::Body(Body::Table { sheets, limited: false, note }))
}

/// Follow Calamine's extension rules and try its usual formats for an unknown suffix.
fn workbook(path: &Path, file: File) -> Result<calamine::Sheets<BufReader<File>>, calamine::Error> {
    use calamine::{Error, Ods, Reader, Sheets, Xls, Xlsb, Xlsx};
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("xls" | "xla") => Xls::new(BufReader::new(file)).map(Sheets::Xls).map_err(Error::Xls),
        Some("xlsx" | "xlsm" | "xlam") => Xlsx::new(BufReader::new(file)).map(Sheets::Xlsx).map_err(Error::Xlsx),
        Some("xlsb") => Xlsb::new(BufReader::new(file)).map(Sheets::Xlsb).map_err(Error::Xlsb),
        Some("ods") => Ods::new(BufReader::new(file)).map(Sheets::Ods).map_err(Error::Ods),
        _ => {
            let reader = || reopen_regular_file(&file).ok().map(BufReader::new);
            reader()
                .and_then(|r| Xls::new(r).ok())
                .map(Sheets::Xls)
                .or_else(|| reader().and_then(|r| Xlsx::new(r).ok()).map(Sheets::Xlsx))
                .or_else(|| reader().and_then(|r| Xlsb::new(r).ok()).map(Sheets::Xlsb))
                .or_else(|| Ods::new(BufReader::new(file)).ok().map(Sheets::Ods))
                .ok_or(Error::Msg("Cannot detect file format"))
        }
    }
}

/// Comma unless the first line has more semicolons or tabs.
fn sniff_delimiter(bytes: &[u8]) -> u8 {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let count = |c: u8| line.iter().filter(|&&b| b == c).count();
    b",;\t".iter().copied().max_by_key(|&c| count(c)).filter(|&c| count(c) > 0).unwrap_or(b',')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimited_previews_keep_the_sniffed_rows_and_allow_empty_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("names.csv");
        let link = dir.path().join("linked.csv");
        std::fs::write(&path, b"Name;Count\n\"From; outside\";2\n").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let Update::Body(Body::Table { sheets, .. }) = table(&link, "csv").unwrap() else { panic!("expected a table") };
        assert_eq!(sheets[0].1.as_slice(), [["Name", "Count"], ["From; outside", "2"]]);
        File::create(&path).unwrap();
        let Update::Body(Body::Table { sheets, .. }) = table(&link, "csv").unwrap() else { panic!("expected an empty table") };
        assert!(sheets[0].1.is_empty());
    }

    /// A row that isn't UTF-8 (a Latin-1 file's accented letter) is
    /// shown with U+FFFD for its byte, and the rows after it are shown
    /// too. The table stopped there, and was counted as whole.
    #[test]
    fn a_table_shows_every_row_after_one_that_isnt_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin.csv");
        std::fs::write(&path, b"a,b\n\xe9t\xe9,c\nd,e\n").unwrap();
        let Update::Body(Body::Table { sheets, note, .. }) = table(&path, "csv").unwrap() else { panic!("expected a table") };
        assert_eq!(sheets[0].1.as_slice(), [["a", "b"], ["\u{FFFD}t\u{FFFD}", "c"], ["d", "e"]]);
        assert_eq!(note, "CSV table, 3 rows");
    }

    #[test]
    fn a_long_csv_says_how_many_rows_can_be_searched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("totals.csv");
        let csv = format!("Name,Count\n{}Last,2\n", "First,1\n".repeat(MAX_ROWS - 1));
        std::fs::write(&path, csv).unwrap();
        let Update::Body(Body::Table { sheets, note, limited: true }) = table(&path, "csv").unwrap() else { panic!("expected a limited table") };
        assert_eq!(sheets[0].1.len(), MAX_ROWS);
        assert_eq!(note, "Only the first 4,999 of 5,000 rows are shown and searched.");
    }

    #[test]
    fn the_spreadsheet_probe_starts_each_format_at_the_beginning() {
        crate::test_language::in_language("de", check_spreadsheet_preview);
    }

    fn check_spreadsheet_preview() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("table.ods");
        let link = dir.path().join("table.ODS");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("mimetype", options).unwrap();
        zip.write_all(b"application/vnd.oasis.opendocument.spreadsheet").unwrap();
        zip.start_file("META-INF/manifest.xml", options).unwrap();
        zip.write_all(
            br#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2">
<manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/>
<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#,
        )
        .unwrap();
        zip.start_file("content.xml", options).unwrap();
        zip.write_all(br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
<office:body><office:spreadsheet><table:table table:name="Sheet1"><table:table-row><table:table-cell office:value-type="string"><text:p>Entry</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#).unwrap();
        zip.finish().unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();

        for path in [path, link] {
            let Update::Body(Body::Table { sheets, note, .. }) = table(&path, "ods").unwrap() else { panic!("expected a spreadsheet") };
            assert_eq!(note, "OpenDocument-Tabelle, 1 Blatt");
            assert_eq!(sheets[0].0, "Sheet1");
            assert_eq!(sheets[0].1.as_slice(), [["Entry"]]);
        }
    }

    fn plain(s: &[Span]) -> String {
        s.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn markdown_blocks() {
        let b = parse_markdown("# Title\n\nSome **bold** text.\n\n- one\n- two\n  1. nested\n\n```\ncode\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        assert!(matches!(&b[0], Block::Heading(1, s) if plain(s) == "Title"));
        assert!(matches!(&b[1], Block::Para(s) if s.iter().any(|s| s.bold && s.text == "bold")));
        assert!(matches!(&b[2], Block::Item(0, m, s) if m == "•" && plain(s) == "one"));
        assert!(b.iter().any(|x| matches!(x, Block::Item(1, m, s) if m == "1." && plain(s) == "nested")));
        assert!(b.iter().any(|x| matches!(x, Block::Code { lines, .. } if lines == &vec!["code".to_string()])));
        assert!(b.iter().any(|x| matches!(x, Block::Table { rows, .. } if rows.len() == 2 && plain(&rows[1][1]) == "2")));
    }

    #[test]
    fn markdown_details() {
        let b = parse_markdown(
            "1. First\n\n   More of it.\n\n   ```rust\n   fn x() {}\n   ```\n\n> [!WARNING]\n> Careful\n\n| l | c | r |\n|:--|:-:|--:|\n| *a* | `b` | [c](https://c.example) |\n\n<!-- hidden\nstill -->\n<p>Hi<br>there &amp; you</p>\n\n- [x] done\n\n![Logo](https://example.com/logo.png)\n",
        );
        assert!(matches!(&b[0], Block::Item(0, m, s) if m == "1." && plain(s) == "First"));
        // A further paragraph of the item, and its code, stay in it.
        assert!(matches!(&b[1], Block::Item(0, m, s) if m.is_empty() && plain(s) == "More of it."));
        assert!(matches!(&b[2], Block::Code { depth: 1, tokens, .. } if !tokens.is_empty()));
        assert!(matches!(b[3], Block::QuoteStart(Some(Callout::Warning))));
        assert!(matches!(&b[4], Block::Para(s) if plain(s) == "Careful"));
        assert!(matches!(b[5], Block::QuoteEnd));
        let Block::Table { align, rows } = &b[6] else { panic!("{:?}", b[6]) };
        assert_eq!(align, &[Align::Left, Align::Center, Align::Right]);
        assert!(rows[1][0][0].italic && rows[1][1][0].code);
        assert_eq!(rows[1][2][0].url.as_deref(), Some("https://c.example"));
        // The comment goes; the paragraph's text stays, broken where it said.
        assert!(matches!(&b[7], Block::Para(s) if plain(s) == "Hi\nthere & you"), "{:?}", b[7]);
        assert!(matches!(&b[8], Block::Item(0, m, s) if m == "☑" && plain(s) == "done"));
        // A picture from the web isn't fetched: its alt text shows.
        assert!(matches!(&b[9], Block::Para(s) if s[0].italic && plain(s) == "Logo"));
        // Typographer's quotes.
        assert!(matches!(&parse_markdown("\"Quoted\" -- it's")[0], Block::Para(s) if plain(s) == "“Quoted” – it’s"));
    }

    #[test]
    fn markdown_pictures() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        image::RgbaImage::from_pixel(4, 3, image::Rgba([200, 10, 10, 255])).save(dir.join("a.png")).unwrap();
        let b = parse_markdown_in("Before ![A](a.png) after\n\n<img src=\"./a.png\" alt='B'>\n", Some(dir));
        assert!(matches!(&b[0], Block::Para(s) if plain(s) == "Before"));
        assert!(matches!(&b[1], Block::Picture { image, alt, .. } if image.size == [4, 3] && alt == "A"));
        assert!(matches!(&b[2], Block::Para(s) if plain(s) == "after"));
        assert!(matches!(&b[3], Block::Picture { alt, .. } if alt == "B"));
    }

    #[test]
    fn word_documents() {
        use olo_richtext as rt;
        let text = |t: &str| vec![rt::Span::default().with_text(t)];
        let para = |kind, t: &str| rt::Paragraph { kind, spans: text(t), ..Default::default() };
        let item = |numbered, level, t: &str| rt::Paragraph { list: Some(rt::List { numbered, level }), spans: text(t), ..Default::default() };
        let doc = rt::Document {
            paragraphs: vec![
                para(rt::Kind::Heading1, "Report"),
                rt::Paragraph { spans: vec![rt::Span { bold: true, ..rt::Span::default().with_text("Bold") }, rt::Span::default().with_text(" & plain")], ..Default::default() },
                para(rt::Kind::Body, ""),
                item(true, 0, "one"),
                item(true, 1, "one.one"),
                item(false, 0, "aside"),
                item(true, 0, "two"),
                para(rt::Kind::Quote, "Quoted"),
                para(rt::Kind::Code, "let a = 1;"),
                para(rt::Kind::Code, "let b = 2;"),
                rt::Paragraph {
                    table: Some(rt::Table {
                        header: true,
                        rows: vec![vec![vec![para(rt::Kind::Body, "A")], vec![para(rt::Kind::Body, "B")]], vec![vec![para(rt::Kind::Body, "1")], vec![para(rt::Kind::Body, "2")]]],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let b = rich(rt::read_docx(&rt::write_docx(&doc).unwrap()).unwrap());
        assert!(matches!(&b[0], Block::Heading(1, s) if plain(s) == "Report"));
        assert!(matches!(&b[1], Block::Para(s) if s[0].bold && plain(s) == "Bold & plain"));
        // (The empty paragraph is spacing.)
        assert!(matches!(&b[2], Block::Item(0, m, s) if m == "1." && plain(s) == "one"));
        assert!(matches!(&b[3], Block::Item(1, m, _) if m == "1."));
        assert!(matches!(&b[4], Block::Item(0, m, _) if m == "•"));
        assert!(matches!(&b[5], Block::Item(0, m, _) if m == "2."));
        assert!(matches!(&b[6], Block::QuoteStart(None)));
        assert!(matches!(&b[8], Block::QuoteEnd));
        assert!(matches!(&b[9], Block::Code { lines, .. } if lines.len() == 2));
        assert!(matches!(&b[10], Block::Table { rows, .. } if rows.len() == 2 && plain(&rows[1][1]) == "2"));
    }

    #[test]
    fn a_rich_text_tab_leaves_space_before_the_formatted_word() {
        let doc = olo_richtext::read_rtf(br"{\rtf1\ansi Price\tab {\b Total}}").unwrap();
        let b = rich(doc);
        let Block::Para(text) = &b[0] else { panic!("the paragraph is missing") };
        assert_eq!(plain(text), "Price    Total");
        assert!(text.last().is_some_and(|s| s.bold && s.text == "Total"));
    }

    /// A picture in a Word, OpenDocument or Rich Text document's text
    /// isn't shown, and leaves the words on its two sides apart: "10", a
    /// picture and "20" read "10 20" in a heading, a list's item, a
    /// quote, bold text, a cell and code too, and in a link the space is
    /// the link's. A space the text has already, on either side, isn't
    /// doubled, and a paragraph of a picture alone adds nothing: in a
    /// cell, neither it nor an empty paragraph adds a second space.
    #[test]
    fn pictures_in_word_text_keep_words_apart() {
        use olo_richtext as rt;
        let picture = || rt::Span { picture: Some(rt::Picture { data: b"\x89PNG\r\n\x1a\n".to_vec(), width: 8.0, height: 8.0, alt: "A dot".into() }), ..Default::default() };
        let text = |t: &str| rt::Span::default().with_text(t);
        let para = |spans| rt::Paragraph { spans, ..Default::default() };
        let between = || vec![text("10"), picture(), text("20")];
        let url = || Some("https://example.com/".to_owned());
        let linked = |s: rt::Span| rt::Span { link: url(), ..s };
        let doc = rt::Document {
            paragraphs: vec![
                para(between()),
                para(vec![text("symbol "), picture(), text(" means")]),
                para(vec![text("a "), picture(), text("bc"), picture(), text(" d")]),
                para(vec![picture(), rt::Span { bold: true, ..picture() }]),
                para(between().into_iter().map(linked).collect()),
                rt::Paragraph {
                    table: Some(rt::Table {
                        rows: vec![vec![vec![para(between())], vec![para(vec![text("Cell 10")]), para(vec![picture()]), para(Vec::new()), para(vec![text("20")])]]],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                rt::Paragraph { kind: rt::Kind::Code, ..para(between()) },
                rt::Paragraph { kind: rt::Kind::Heading1, ..para(between()) },
                rt::Paragraph { list: Some(rt::List { numbered: true, level: 0 }), ..para(between()) },
                rt::Paragraph { list: Some(rt::List { numbered: false, level: 1 }), ..para(between()) },
                rt::Paragraph { kind: rt::Kind::Quote, ..para(between()) },
                para(between().into_iter().map(|s| rt::Span { bold: true, ..s }).collect()),
            ],
            ..Default::default()
        };
        for (format, b) in [
            ("Word", rich(rt::read_docx(&rt::write_docx(&doc).unwrap()).unwrap())),
            ("OpenDocument", rich(rt::read_odt(&rt::write_odt(&doc).unwrap()).unwrap())),
            ("Rich Text", rich(rt::read_rtf(&rt::write_rtf(&doc).unwrap()).unwrap())),
        ] {
            let ten_twenty = |block: &Block| matches!(block, Block::Para(s) | Block::Heading(1, s) | Block::Item(_, _, s) if plain(s) == "10 20");
            assert_eq!(b.len(), 13, "{format}: {b:?}");
            assert!(ten_twenty(&b[0]), "{format}: {:?}", b[0]);
            assert!(matches!(&b[1], Block::Para(s) if plain(s) == "symbol  means"), "{format}: {:?}", b[1]);
            assert!(matches!(&b[2], Block::Para(s) if plain(s) == "a bc d"), "{format}: {:?}", b[2]);
            assert!(matches!(&b[3], Block::Para(s) if plain(s) == "10 20" && s.iter().all(|s| s.link && s.url == url())), "{format}: {:?}", b[3]);
            assert!(matches!(&b[4], Block::Table { rows, .. } if plain(&rows[0][0]) == "10 20" && plain(&rows[0][1]) == "Cell 10 20"), "{format}: {:?}", b[4]);
            assert!(matches!(&b[5], Block::Code { lines, .. } if *lines == ["10 20"]), "{format}: {:?}", b[5]);
            assert!(matches!(&b[6], Block::Heading(1, _)) && ten_twenty(&b[6]), "{format}: {:?}", b[6]);
            assert!(matches!(&b[7], Block::Item(0, m, _) if m == "1.") && ten_twenty(&b[7]), "{format}: {:?}", b[7]);
            assert!(matches!(&b[8], Block::Item(1, m, _) if m == "•") && ten_twenty(&b[8]), "{format}: {:?}", b[8]);
            assert!(matches!((&b[9], &b[11]), (Block::QuoteStart(None), Block::QuoteEnd)) && ten_twenty(&b[10]), "{format}: {:?}", &b[9..12]);
            assert!(matches!(&b[12], Block::Para(s) if plain(s) == "10 20" && s.iter().filter(|s| !s.text.trim().is_empty()).all(|s| s.bold)), "{format}: {:?}", b[12]);
        }
    }
}
