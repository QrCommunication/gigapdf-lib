//! Compat bridge: the unified [`Document`](crate::model::Document) model lowered
//! onto the flat [`ConvPage`] IR every existing exporter already consumes.
//!
//! This is the **fallback** path for model epic #74 Phase 1: it guarantees that
//! the moment the model exists, *every* `ConvPage`-based exporter (DOCX, ODT,
//! PPTX, XLSX, HTML, and the [`PdfBuilder`](super::build::PdfBuilder) PDF path)
//! works on it with zero regression. Full-fidelity, structure-aware exporters
//! land later; here the goal is **correct but simple**.
//!
//! For `model → PDF` specifically, [`pdf_from_model_rich`] is the shipping
//! route (semantic HTML → the engine's HTML→PDF renderer: embedded fonts, full
//! Unicode, images); [`pdf_from_model`] is the dependency-free compat fallback.
//!
//! ## Mapping
//!
//! Coordinates are **top-down points, origin top-left** — the same convention
//! every `ConvPage` consumer expects (the PDF→top-down flip is done at the model
//! boundary, not here).
//!
//! - **Absolute blocks** ([`Block::frame`] = `Some`): placed at their frame.
//!   `TextBox`/`Paragraph`/`Heading` → [`PlacedText`], `Image` → [`PlacedImage`],
//!   `Shape` → [`PlacedShape`].
//! - **Flow blocks** (`frame = None`): laid out top-to-bottom inside the
//!   [`Section`](crate::model::Section) geometry minus its margins, advancing the
//!   pen by each line's height (`size_pt × line-height`), paginating onto fresh
//!   pages when the column is full.
//! - **[`Sheet`](crate::model::Sheet) block** → one [`ConvPage`] per sheet, cell
//!   text on a column grid keyed by the sheet's `col_widths`.
//! - **[`Slide`](crate::model::Slide) block** → one [`ConvPage`] per slide, its
//!   shapes/placeholders placed at their frames.

use crate::content::vector::PathSeg;
use crate::convert::style::{Generic, TextStyle};
use crate::convert::{ConvPage, PlacedImage, PlacedShape, PlacedText};
use crate::model::{
    Block, BlockKind, Blockquote, CharStyle, Document, Heading, ImageRef, Inline, LineHeight, List,
    ListMarker, PageGeometry, Paragraph, Rect, ResourceTable, Shape, Sheet, Slide, Table, TextBox,
};

/// Default column width (points) for grid cells whose sheet omits a width.
const DEFAULT_COL_WIDTH: f64 = 72.0;
/// Minimum line advance (points) so empty/zero-size runs still progress.
const MIN_LINE_HEIGHT: f64 = 4.0;

/// Map a model [`CharStyle`] to the exporters' [`TextStyle`] (family, generic
/// class, bold/italic, colour). Size is carried separately on [`PlacedText`].
fn text_style(cs: &CharStyle) -> TextStyle {
    let family = if cs.family.trim().is_empty() {
        match cs.generic {
            Generic::Serif => "Times New Roman",
            Generic::Mono => "Courier New",
            Generic::Sans => "Helvetica",
        }
        .to_string()
    } else {
        cs.family.clone()
    };
    TextStyle {
        family,
        generic: cs.generic,
        bold: cs.bold,
        font_weight: cs.font_weight,
        italic: cs.italic,
        color: cs.color,
        background: cs.background,
    }
}

/// Concatenate a paragraph's inline runs into a single plain-text string.
/// Line breaks become spaces, links contribute their children's text — enough
/// for the compat fallback (full inline fidelity is a later structured pass).
fn paragraph_text(para: &Paragraph) -> String {
    let mut out = String::new();
    collect_inline_text(&para.runs, &mut out);
    out
}

fn collect_inline_text(runs: &[Inline], out: &mut String) {
    for run in runs {
        match run {
            Inline::Run(r) => out.push_str(&r.text),
            Inline::LineBreak => out.push(' '),
            Inline::Image(_) => {}
            Inline::Link { children, .. } => collect_inline_text(children, out),
            Inline::CommentRef { .. } => {}
            // A note anchor has no text of its own (body in `Document::footnotes`).
            Inline::FootnoteRef { .. } => {}
        }
    }
}

/// Every [`Inline::Image`] of a run list, in order (recursing into links) — the
/// counterpart of [`collect_inline_text`] for the rasters the text pass skips.
fn collect_inline_images<'m>(runs: &'m [Inline], out: &mut Vec<&'m ImageRef>) {
    for run in runs {
        match run {
            Inline::Image(img) => out.push(img),
            Inline::Link { children, .. } => collect_inline_images(children, out),
            _ => {}
        }
    }
}

/// The dominant character style of a paragraph: the first text run's style, or a
/// default when the paragraph holds no styled run.
fn paragraph_char_style(para: &Paragraph) -> CharStyle {
    fn first(runs: &[Inline]) -> Option<&CharStyle> {
        for run in runs {
            match run {
                Inline::Run(r) => return Some(&r.style),
                Inline::Link { children, .. } => {
                    if let Some(s) = first(children) {
                        return Some(s);
                    }
                }
                _ => {}
            }
        }
        None
    }
    first(&para.runs).cloned().unwrap_or_default()
}

/// Resolve the effective font size for a char style, falling back to a sane
/// body size when the model leaves it at `0.0`.
fn effective_size(cs: &CharStyle) -> f64 {
    if cs.size_pt > 0.5 {
        cs.size_pt
    } else {
        11.0
    }
}

/// Line advance (points) for a char style: `size × line-height multiple`.
fn line_advance(cs: &CharStyle, line_height: LineHeight) -> f64 {
    let size = effective_size(cs);
    let h = match line_height {
        LineHeight::Normal => size * 1.2,
        LineHeight::Multiple(m) => size * m.max(0.1),
        LineHeight::Points(p) => p.max(MIN_LINE_HEIGHT),
    };
    h.max(MIN_LINE_HEIGHT)
}

/// The ordinal/bullet prefix of every item of `list` (one entry per item, in
/// order). Ordinals run **per nesting level**: a deeper run keeps its own
/// 1-based sequence and resets once a shallower item advances — how word
/// processors number multi-level lists. Level-0 ordinals seed from the list's
/// [`start`](List::start) (so a one-item list carved out of a longer numbered
/// flow keeps its real number — the Office importers pin each numbered
/// paragraph's ordinal there); every ordinal carries the list's
/// [suffix](List::suffix) (`.` by default, `)` for `1)`-style sources).
fn list_prefixes(list: &List) -> Vec<String> {
    // level → last emitted ordinal at that level.
    let mut counters: std::collections::BTreeMap<u8, usize> = std::collections::BTreeMap::new();
    list.items
        .iter()
        .map(|item| {
            // Per-depth style when the list carries real multi-level
            // definitions (`List::levels`, from `numbering.xml` / an ODF
            // list-style); the table-wide marker/suffix otherwise, so
            // level-less lists render exactly as before. The ordinal
            // `marker_prefix` (a `"("` for `(a)`-style templates) opens
            // every ordered marker.
            let level_style = list.levels.get(item.level as usize);
            let (marker, s) = match level_style {
                Some(ls) => (ls.marker, ls.suffix.unwrap_or('.')),
                None => (list.marker, list.suffix()),
            };
            if let ListMarker::Bullet(c) = marker {
                return format!("{c} ");
            }
            counters.retain(|&l, _| l <= item.level);
            let seed = match level_style {
                Some(ls) => ls.start.max(1) as usize - 1,
                None if item.level == 0 => list.start.max(1) as usize - 1,
                None => 0,
            };
            let n = counters.entry(item.level).or_insert(seed);
            *n += 1;
            let n = *n;
            let p = list.marker_prefix.as_deref().unwrap_or("");
            match marker {
                ListMarker::Bullet(_) => unreachable!("handled above"),
                ListMarker::Decimal => format!("{p}{n}{s} "),
                ListMarker::LowerAlpha => format!("{p}{}{s} ", alpha(n, false)),
                ListMarker::UpperAlpha => format!("{p}{}{s} ", alpha(n, true)),
                ListMarker::LowerRoman => format!("{p}{}{s} ", roman(n).to_lowercase()),
                ListMarker::UpperRoman => format!("{p}{}{s} ", roman(n)),
            }
        })
        .collect()
}

/// Spreadsheet-style letters for `n` (1→A, 26→Z, 27→AA), upper or lower case.
fn alpha(mut n: usize, upper: bool) -> String {
    let base = if upper { b'A' } else { b'a' };
    let mut buf = Vec::new();
    while n > 0 {
        n -= 1;
        buf.push(base + (n % 26) as u8);
        n /= 26;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

/// Uppercase Roman numerals for `1..=3999` (else decimal as a graceful cap).
fn roman(mut n: usize) -> String {
    const TABLE: [(usize, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if !(1..=3999).contains(&n) {
        return n.to_string();
    }
    let mut out = String::new();
    for (v, s) in TABLE {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

/// A top-to-bottom flow layouter over one section's content column. Emits
/// [`PlacedText`] lines and paginates onto fresh [`ConvPage`]s when the column
/// fills. Absolute blocks bypass the pen and are placed at their frame.
struct Flow<'a> {
    geometry: PageGeometry,
    /// Completed pages plus the page currently being filled (last element).
    pages: Vec<ConvPage>,
    /// Pen position (top-down points) on the current page.
    y: f64,
    /// Left edge of the content column.
    left: f64,
    /// Bottom limit of the content column (pen must stay above this).
    bottom: f64,
    /// Image blobs referenced by the model's [`ImageRef`]s, so placements carry
    /// the real bytes instead of an empty payload.
    res: &'a ResourceTable,
}

impl<'a> Flow<'a> {
    fn new(geometry: PageGeometry, res: &'a ResourceTable) -> Self {
        let m = geometry.margins;
        let bottom = geometry.height - m.bottom;
        let mut flow = Flow {
            geometry,
            pages: Vec::new(),
            y: m.top,
            left: m.left,
            bottom,
            res,
        };
        flow.push_page();
        flow
    }

    fn push_page(&mut self) {
        self.pages.push(ConvPage {
            width: self.geometry.width,
            height: self.geometry.height,
            ..ConvPage::default()
        });
        self.y = self.geometry.margins.top;
    }

    /// Index of the page currently being filled.
    fn cur(&self) -> usize {
        self.pages.len() - 1
    }

    /// Ensure a line of `advance` points fits; start a new page if not.
    fn ensure_room(&mut self, advance: f64) {
        if self.y + advance > self.bottom && self.y > self.geometry.margins.top {
            self.push_page();
        }
    }

    /// Place one flowed text line at the pen and advance.
    fn emit_line(&mut self, indent: f64, text: &str, cs: &CharStyle, line_height: LineHeight) {
        let advance = line_advance(cs, line_height);
        self.ensure_room(advance);
        let page = self.cur();
        let size = effective_size(cs);
        let x = self.left + indent;
        let width = (self.bottom_right() - x).max(0.0);
        let y = self.y;
        if !text.is_empty() {
            self.pages[page].texts.push(PlacedText {
                text: text.to_string(),
                x,
                y,
                width,
                height: size,
                style: text_style(cs),
            });
        }
        self.y += advance;
    }

    /// Right edge of the content column.
    fn bottom_right(&self) -> f64 {
        self.geometry.width - self.geometry.margins.right
    }

    /// Lay out a list of flow/absolute blocks at the given extra left `indent`.
    fn layout_blocks(&mut self, blocks: &[Block], indent: f64) {
        for block in blocks {
            self.layout_block(block, indent);
        }
    }

    fn layout_block(&mut self, block: &Block, indent: f64) {
        if let Some(frame) = block.frame {
            self.place_absolute(block, frame);
            return;
        }
        match &block.kind {
            BlockKind::Paragraph(p) => self.flow_paragraph(p, indent),
            BlockKind::Heading(h) => self.flow_heading(h, indent),
            BlockKind::List(l) => self.flow_list(l, indent),
            BlockKind::Table(t) => self.flow_table(t, indent),
            BlockKind::TextBox(tb) => self.layout_blocks(&tb.blocks, indent),
            BlockKind::CodeBlock(cb) => self.flow_code(cb, indent),
            BlockKind::Blockquote(bq) => {
                // A quote flows its blocks at a deeper left indent.
                self.layout_blocks(&bq.blocks, indent + 18.0);
            }
            BlockKind::HorizontalRule => self.flow_rule(indent),
            BlockKind::Image(img) => self.flow_image(img, indent),
            BlockKind::Shape(_) => {
                // No frame ⇒ no geometry to flow a vector into; skipped in the
                // compat fallback (kept by the structured exporters later).
            }
            BlockKind::Sheet(_) | BlockKind::Slide(_) => {
                // Sheets/slides are page-replacing and handled at the document
                // level (one ConvPage per sheet/slide), never inside a flow.
            }
        }
    }

    /// Flow a frameless image at the pen: sized from its intrinsic pixel
    /// dimensions (1px = 1pt), scaled down to fit the content column when
    /// oversized, advancing the pen by the placed height. A dangling resource
    /// id or an undecodable blob is skipped — there is no geometry to reserve.
    fn flow_image(&mut self, img: &ImageRef, indent: f64) {
        let Some(resource) = self.res.images.get(&img.resource) else {
            return;
        };
        let Some(prep) = crate::content::image::prepare_image(&resource.bytes) else {
            return;
        };
        let max_w = (self.bottom_right() - self.left - indent).max(1.0);
        let max_h = (self.bottom - self.geometry.margins.top).max(1.0);
        let (w, h) = (
            f64::from(prep.width).max(1.0),
            f64::from(prep.height).max(1.0),
        );
        let scale = (max_w / w).min(max_h / h).min(1.0);
        let (w, h) = (w * scale, h * scale);
        self.ensure_room(h);
        let page = self.cur();
        let frame = Rect::new(self.left + indent, self.y, w, h);
        place_image(&mut self.pages[page], img, frame, self.res);
        self.y += h;
    }

    /// Flow a code block: each source line emitted verbatim in a monospace style.
    fn flow_code(&mut self, code: &crate::model::CodeBlock, indent: f64) {
        let cs = CharStyle {
            generic: Generic::Mono,
            size_pt: 10.0,
            ..CharStyle::default()
        };
        for line in code.code.split('\n') {
            self.emit_line(indent, line, &cs, LineHeight::Normal);
        }
    }

    /// Flow a horizontal rule: a thin full-width stroke at the current pen.
    fn flow_rule(&mut self, indent: f64) {
        self.ensure_room(MIN_LINE_HEIGHT);
        let page = self.cur();
        let x = self.left + indent;
        let w = (self.bottom_right() - x).max(1.0);
        let y = self.y + MIN_LINE_HEIGHT / 2.0;
        self.pages[page].shapes.push(PlacedShape {
            x,
            y,
            width: w,
            height: 0.0,
            segments: vec![PathSeg::Move(x, y), PathSeg::Line(x + w, y)],
            fill: None,
            stroke: Some([0.6, 0.6, 0.6]),
            stroke_width: 1.0,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
        });
        self.y += MIN_LINE_HEIGHT;
    }

    fn flow_paragraph(&mut self, para: &Paragraph, indent: f64) {
        let cs = paragraph_char_style(para);
        let text = paragraph_text(para);
        self.y += para.style.space_before_pt.max(0.0);
        let total_indent = indent + para.style.indent_left_pt.max(0.0);
        self.emit_line(total_indent, &text, &cs, para.style.line_height);
        // Inline images ride on their own line below the text (the compat flow
        // has no font metrics to split a run around a raster); each advances
        // the pen by its own placed height.
        let mut inline_images = Vec::new();
        collect_inline_images(&para.runs, &mut inline_images);
        for img in inline_images {
            self.flow_image(img, total_indent);
        }
        self.y += para.style.space_after_pt.max(0.0);
    }

    fn flow_heading(&mut self, heading: &Heading, indent: f64) {
        // A heading is a styled paragraph; flow it the same way.
        self.flow_paragraph(&heading.para, indent);
    }

    fn flow_list(&mut self, list: &List, indent: f64) {
        let prefixes = list_prefixes(list);
        for (i, item) in list.items.iter().enumerate() {
            let prefix = prefixes[i].clone();
            let item_indent = indent + f64::from(item.level) * 18.0;
            // Render the first paragraph prefixed with the bullet/ordinal; any
            // remaining blocks of the item flow underneath at the item indent.
            let mut blocks = item.blocks.iter();
            if let Some(first) = blocks.next() {
                match &first.kind {
                    BlockKind::Paragraph(p) if first.frame.is_none() => {
                        let cs = paragraph_char_style(p);
                        let text = format!("{prefix}{}", paragraph_text(p));
                        self.y += p.style.space_before_pt.max(0.0);
                        self.emit_line(item_indent, &text, &cs, p.style.line_height);
                        self.y += p.style.space_after_pt.max(0.0);
                    }
                    _ => self.layout_block(first, item_indent),
                }
            } else {
                // Empty item: still emit the marker so the structure is visible.
                self.emit_line(
                    item_indent,
                    prefix.trim_end(),
                    &CharStyle::default(),
                    LineHeight::Normal,
                );
            }
            for block in blocks {
                self.layout_block(block, item_indent);
            }
        }
    }

    fn flow_table(&mut self, table: &Table, indent: f64) {
        let offsets = column_offsets(&table.col_widths, indent);
        for row in &table.rows {
            let mut max_advance = MIN_LINE_HEIGHT;
            // Pre-compute the row advance from the tallest cell's first run.
            for cell in &row.cells {
                if let Some(cs) = first_cell_style(&cell.blocks) {
                    max_advance = max_advance.max(line_advance(&cs, LineHeight::Normal));
                }
            }
            self.ensure_room(max_advance);
            let page = self.cur();
            let y = self.y;
            for (ci, cell) in row.cells.iter().enumerate() {
                let text = cell_text(&cell.blocks);
                if text.is_empty() {
                    continue;
                }
                let cs = first_cell_style(&cell.blocks).unwrap_or_default();
                let x = self.left + offsets.get(ci).copied().unwrap_or(indent);
                let width = column_width(&table.col_widths, ci);
                self.pages[page].texts.push(PlacedText {
                    text,
                    x,
                    y,
                    width,
                    height: effective_size(&cs),
                    style: text_style(&cs),
                });
            }
            // Advance even for an all-empty row so it occupies grid space.
            self.y += row.height.unwrap_or(max_advance).max(MIN_LINE_HEIGHT);
        }
    }

    /// Place an absolutely-positioned block at `frame` (top-down points).
    fn place_absolute(&mut self, block: &Block, frame: Rect) {
        let page = self.cur();
        match &block.kind {
            BlockKind::Image(img) => place_image(&mut self.pages[page], img, frame, self.res),
            BlockKind::Shape(shape) => place_shape(&mut self.pages[page], shape, frame),
            BlockKind::Paragraph(p) => place_text_block(&mut self.pages[page], &p_text(p), frame),
            BlockKind::Heading(h) => {
                place_text_block(&mut self.pages[page], &p_text(&h.para), frame)
            }
            BlockKind::TextBox(tb) => place_text_box(&mut self.pages[page], tb, frame),
            BlockKind::List(l) => place_list_box(&mut self.pages[page], l, frame),
            BlockKind::Table(t) => place_table_box(&mut self.pages[page], t, frame),
            BlockKind::CodeBlock(cb) => place_code_box(&mut self.pages[page], cb, frame),
            BlockKind::Blockquote(bq) => place_quote_box(&mut self.pages[page], bq, frame),
            BlockKind::HorizontalRule => place_rule(&mut self.pages[page], frame),
            BlockKind::Sheet(_) | BlockKind::Slide(_) => {
                // Page-replacing kinds are never nested as absolute boxes.
            }
        }
    }
}

/// (text, char-style) of a paragraph, bundled for absolute placement.
struct ParaText {
    text: String,
    style: CharStyle,
}

fn p_text(para: &Paragraph) -> ParaText {
    ParaText {
        text: paragraph_text(para),
        style: paragraph_char_style(para),
    }
}

/// First text run's style found within a list of blocks (depth-first).
fn first_cell_style(blocks: &[Block]) -> Option<CharStyle> {
    for block in blocks {
        match &block.kind {
            BlockKind::Paragraph(p) => {
                let cs = paragraph_char_style(p);
                return Some(cs);
            }
            BlockKind::Heading(h) => return Some(paragraph_char_style(&h.para)),
            BlockKind::TextBox(tb) => {
                if let Some(cs) = first_cell_style(&tb.blocks) {
                    return Some(cs);
                }
            }
            _ => {}
        }
    }
    None
}

/// Flatten a cell's block content into a single line of text.
fn cell_text(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match &block.kind {
            BlockKind::Paragraph(p) => parts.push(paragraph_text(p)),
            BlockKind::Heading(h) => parts.push(paragraph_text(&h.para)),
            BlockKind::TextBox(tb) => parts.push(cell_text(&tb.blocks)),
            BlockKind::List(l) => {
                let prefixes = list_prefixes(l);
                for (i, item) in l.items.iter().enumerate() {
                    parts.push(format!("{}{}", prefixes[i], cell_text(&item.blocks)));
                }
            }
            _ => {}
        }
    }
    parts.retain(|s| !s.is_empty());
    parts.join(" ")
}

/// Left offset (relative to the column start) of each table column.
fn column_offsets(col_widths: &[f64], start: f64) -> Vec<f64> {
    let mut offsets = Vec::with_capacity(col_widths.len());
    let mut acc = start;
    for w in col_widths {
        offsets.push(acc);
        acc += if *w > 0.0 { *w } else { DEFAULT_COL_WIDTH };
    }
    offsets
}

/// Width of column `index`, defaulting when unspecified.
fn column_width(col_widths: &[f64], index: usize) -> f64 {
    match col_widths.get(index) {
        Some(w) if *w > 0.0 => *w,
        _ => DEFAULT_COL_WIDTH,
    }
}

/// Place an image at `frame`, resolving the actual blob through the model's
/// [`ResourceTable`]. The bytes ride as stored (PNG, JPEG, …) — every consumer
/// sniffs the magic ([`pdf_from_model`] re-embeds through
/// [`prepare_image`](crate::content::image::prepare_image)); a dangling
/// resource id still records the placement box with an empty payload so the
/// geometry survives. Skipped entirely when zero-sized.
fn place_image(page: &mut ConvPage, img: &ImageRef, frame: Rect, res: &ResourceTable) {
    if frame.w <= 0.0 || frame.h <= 0.0 {
        return;
    }
    let png = res
        .images
        .get(&img.resource)
        .map(|r| r.bytes.clone())
        .unwrap_or_default();
    page.images.push(PlacedImage {
        png,
        x: frame.x,
        y: frame.y,
        width: frame.w,
        height: frame.h,
    });
}

/// Place a vector shape at `frame`, translating its path into top-down points
/// offset by the frame origin.
fn place_shape(page: &mut ConvPage, shape: &Shape, frame: Rect) {
    let segments: Vec<PathSeg> = shape
        .segments
        .iter()
        .map(|seg| translate_seg(*seg, frame.x, frame.y))
        .collect();
    page.shapes.push(PlacedShape {
        x: frame.x,
        y: frame.y,
        width: frame.w,
        height: frame.h,
        segments,
        fill: shape.fill,
        stroke: shape.stroke,
        stroke_width: shape.stroke_width,
        fill_alpha: shape.fill_alpha.unwrap_or(1.0),
        stroke_alpha: shape.stroke_alpha.unwrap_or(1.0),
        dash: shape.dash.clone(),
        dash_phase: shape.dash_phase.unwrap_or(0.0),
    });
}

/// Offset a path segment by `(dx, dy)` (segments are stored frame-relative).
fn translate_seg(seg: PathSeg, dx: f64, dy: f64) -> PathSeg {
    match seg {
        PathSeg::Move(x, y) => PathSeg::Move(x + dx, y + dy),
        PathSeg::Line(x, y) => PathSeg::Line(x + dx, y + dy),
        PathSeg::Cubic(x1, y1, x2, y2, x3, y3) => {
            PathSeg::Cubic(x1 + dx, y1 + dy, x2 + dx, y2 + dy, x3 + dx, y3 + dy)
        }
        PathSeg::Close => PathSeg::Close,
    }
}

/// Place a single paragraph/heading text run anchored at `frame`'s top-left.
fn place_text_block(page: &mut ConvPage, pt: &ParaText, frame: Rect) {
    if pt.text.is_empty() {
        return;
    }
    page.texts.push(PlacedText {
        text: pt.text.clone(),
        x: frame.x,
        y: frame.y,
        width: frame.w,
        height: effective_size(&pt.style),
        style: text_style(&pt.style),
    });
}

/// Place a text box's blocks stacked from `frame`'s top-left, advancing per line.
fn place_text_box(page: &mut ConvPage, tb: &TextBox, frame: Rect) {
    let mut y = frame.y;
    place_blocks_at(page, &tb.blocks, frame.x, &mut y, frame.w, 0.0);
}

/// Place a list at `frame`, one line per item with its bullet/ordinal prefix.
fn place_list_box(page: &mut ConvPage, list: &List, frame: Rect) {
    let mut y = frame.y;
    let prefixes = list_prefixes(list);
    for (i, item) in list.items.iter().enumerate() {
        let prefix = &prefixes[i];
        let indent = f64::from(item.level) * 18.0;
        let text = format!("{prefix}{}", cell_text(&item.blocks));
        let cs = first_cell_style(&item.blocks).unwrap_or_default();
        if !text.is_empty() {
            page.texts.push(PlacedText {
                text,
                x: frame.x + indent,
                y,
                width: (frame.w - indent).max(0.0),
                height: effective_size(&cs),
                style: text_style(&cs),
            });
        }
        y += line_advance(&cs, LineHeight::Normal);
    }
}

/// Place a table at `frame` as a grid of cell text.
fn place_table_box(page: &mut ConvPage, table: &Table, frame: Rect) {
    let offsets = column_offsets(&table.col_widths, 0.0);
    let mut y = frame.y;
    for row in &table.rows {
        let mut advance = MIN_LINE_HEIGHT;
        for cell in &row.cells {
            if let Some(cs) = first_cell_style(&cell.blocks) {
                advance = advance.max(line_advance(&cs, LineHeight::Normal));
            }
        }
        for (ci, cell) in row.cells.iter().enumerate() {
            let text = cell_text(&cell.blocks);
            if text.is_empty() {
                continue;
            }
            let cs = first_cell_style(&cell.blocks).unwrap_or_default();
            page.texts.push(PlacedText {
                text,
                x: frame.x + offsets.get(ci).copied().unwrap_or(0.0),
                y,
                width: column_width(&table.col_widths, ci),
                height: effective_size(&cs),
                style: text_style(&cs),
            });
        }
        y += row.height.unwrap_or(advance).max(MIN_LINE_HEIGHT);
    }
}

/// Stack a list of text-bearing blocks downward from `(x, y)`, advancing `y`.
fn place_blocks_at(
    page: &mut ConvPage,
    blocks: &[Block],
    x: f64,
    y: &mut f64,
    width: f64,
    indent: f64,
) {
    for block in blocks {
        match &block.kind {
            BlockKind::Paragraph(p) => {
                let cs = paragraph_char_style(p);
                let text = paragraph_text(p);
                if !text.is_empty() {
                    page.texts.push(PlacedText {
                        text,
                        x: x + indent,
                        y: *y,
                        width: (width - indent).max(0.0),
                        height: effective_size(&cs),
                        style: text_style(&cs),
                    });
                }
                *y += line_advance(&cs, p.style.line_height);
            }
            BlockKind::Heading(h) => {
                let cs = paragraph_char_style(&h.para);
                let text = paragraph_text(&h.para);
                if !text.is_empty() {
                    page.texts.push(PlacedText {
                        text,
                        x: x + indent,
                        y: *y,
                        width: (width - indent).max(0.0),
                        height: effective_size(&cs),
                        style: text_style(&cs),
                    });
                }
                *y += line_advance(&cs, h.para.style.line_height);
            }
            BlockKind::List(l) => {
                let prefixes = list_prefixes(l);
                for (i, item) in l.items.iter().enumerate() {
                    let prefix = &prefixes[i];
                    let text = format!("{prefix}{}", cell_text(&item.blocks));
                    let cs = first_cell_style(&item.blocks).unwrap_or_default();
                    if !text.is_empty() {
                        page.texts.push(PlacedText {
                            text,
                            x: x + indent + f64::from(item.level) * 18.0,
                            y: *y,
                            width: (width - indent).max(0.0),
                            height: effective_size(&cs),
                            style: text_style(&cs),
                        });
                    }
                    *y += line_advance(&cs, LineHeight::Normal);
                }
            }
            BlockKind::TextBox(tb) => place_blocks_at(page, &tb.blocks, x, y, width, indent),
            BlockKind::Blockquote(bq) => {
                place_blocks_at(page, &bq.blocks, x, y, width, indent + 18.0)
            }
            BlockKind::CodeBlock(cb) => {
                let cs = CharStyle {
                    generic: Generic::Mono,
                    size_pt: 10.0,
                    ..CharStyle::default()
                };
                let advance = line_advance(&cs, LineHeight::Normal);
                for line in cb.code.split('\n') {
                    if !line.is_empty() {
                        page.texts.push(PlacedText {
                            text: line.to_string(),
                            x: x + indent,
                            y: *y,
                            width: (width - indent).max(0.0),
                            height: effective_size(&cs),
                            style: text_style(&cs),
                        });
                    }
                    *y += advance;
                }
            }
            // A horizontal rule has no flowable text in an absolute box.
            BlockKind::HorizontalRule => {}
            _ => {}
        }
    }
}

/// Render one [`Sheet`] onto a fresh [`ConvPage`] as a grid of cell text.
fn sheet_page(sheet: &Sheet) -> ConvPage {
    // Column x-offsets from the sheet's widths (point grid).
    let offsets = column_offsets(&sheet.col_widths, 0.0);
    let row_h = 16.0;
    let n_cols = sheet
        .rows
        .iter()
        .map(|r| r.cells.len())
        .max()
        .unwrap_or(0)
        .max(sheet.col_widths.len());
    let width: f64 = (0..n_cols)
        .map(|c| column_width(&sheet.col_widths, c))
        .sum::<f64>()
        + 72.0;
    let height = (sheet.rows.len() as f64) * row_h + 72.0;
    let mut page = ConvPage {
        width: width.max(72.0),
        height: height.max(72.0),
        ..ConvPage::default()
    };
    let mut y = 36.0;
    for row in &sheet.rows {
        for (ci, cell) in row.cells.iter().enumerate() {
            let text = cell_value_text(&cell.value);
            if text.is_empty() {
                continue;
            }
            let x = 36.0 + offsets.get(ci).copied().unwrap_or(0.0);
            page.texts.push(PlacedText {
                text,
                x,
                y,
                width: column_width(&sheet.col_widths, ci),
                height: effective_size(&cell.style),
                style: text_style(&cell.style),
            });
        }
        y += row_h;
    }
    page
}

/// Render a cell's typed value as display text.
fn cell_value_text(value: &crate::model::CellValue) -> String {
    use crate::model::CellValue;
    match value {
        CellValue::Empty => String::new(),
        CellValue::Text(t) => t.clone(),
        CellValue::Number(n) => format_number(*n),
        CellValue::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
    }
}

/// Compact numeric rendering: integral values drop the fraction.
fn format_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let mut s = format!("{n}");
        if let Some(dot) = s.find('.') {
            // Trim to at most 6 fractional digits, then strip trailing zeros.
            let end = (dot + 7).min(s.len());
            s.truncate(end);
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        s
    }
}

/// Render one [`Slide`] onto a fresh [`ConvPage`], placing each shape and
/// placeholder at its frame.
fn slide_page(slide: &Slide, res: &ResourceTable) -> ConvPage {
    let mut page = ConvPage {
        width: slide.geometry.width,
        height: slide.geometry.height,
        ..ConvPage::default()
    };
    for shape in &slide.shapes {
        place_block_on(&mut page, shape, res);
    }
    for ph in &slide.placeholders {
        place_block_on(&mut page, &ph.block, res);
    }
    page
}

/// Place a single block on `page`, honouring its frame when present (slides give
/// every shape a frame; a frameless one falls back to the page margin origin).
fn place_block_on(page: &mut ConvPage, block: &Block, res: &ResourceTable) {
    let frame = block
        .frame
        .unwrap_or(Rect::new(36.0, 36.0, page.width - 72.0, page.height - 72.0));
    match &block.kind {
        BlockKind::Image(img) => place_image(page, img, frame, res),
        BlockKind::Shape(shape) => place_shape(page, shape, frame),
        BlockKind::Paragraph(p) => place_text_block(page, &p_text(p), frame),
        BlockKind::Heading(h) => place_text_block(page, &p_text(&h.para), frame),
        BlockKind::TextBox(tb) => place_text_box(page, tb, frame),
        BlockKind::List(l) => place_list_box(page, l, frame),
        BlockKind::Table(t) => place_table_box(page, t, frame),
        BlockKind::CodeBlock(cb) => place_code_box(page, cb, frame),
        BlockKind::Blockquote(bq) => place_quote_box(page, bq, frame),
        BlockKind::HorizontalRule => place_rule(page, frame),
        BlockKind::Sheet(_) | BlockKind::Slide(_) => {}
    }
}

/// Place a code block at `frame`: each line stacked verbatim in a monospace run.
fn place_code_box(page: &mut ConvPage, code: &crate::model::CodeBlock, frame: Rect) {
    let cs = CharStyle {
        generic: Generic::Mono,
        size_pt: 10.0,
        ..CharStyle::default()
    };
    let mut y = frame.y;
    let advance = line_advance(&cs, LineHeight::Normal);
    for line in code.code.split('\n') {
        if !line.is_empty() {
            page.texts.push(PlacedText {
                text: line.to_string(),
                x: frame.x,
                y,
                width: frame.w,
                height: effective_size(&cs),
                style: text_style(&cs),
            });
        }
        y += advance;
    }
}

/// Place a block quote at `frame`: its blocks stacked from the top-left, nudged
/// right so the quotation reads as set off from the surrounding flow.
fn place_quote_box(page: &mut ConvPage, quote: &Blockquote, frame: Rect) {
    let mut y = frame.y;
    place_blocks_at(page, &quote.blocks, frame.x, &mut y, frame.w, 18.0);
}

/// Place a horizontal rule across the top of `frame` as a thin stroke.
fn place_rule(page: &mut ConvPage, frame: Rect) {
    let w = frame.w.max(1.0);
    let y = frame.y;
    page.shapes.push(PlacedShape {
        x: frame.x,
        y,
        width: w,
        height: 0.0,
        segments: vec![PathSeg::Move(frame.x, y), PathSeg::Line(frame.x + w, y)],
        fill: None,
        stroke: Some([0.6, 0.6, 0.6]),
        stroke_width: 1.0,
        fill_alpha: 1.0,
        stroke_alpha: 1.0,
        dash: Vec::new(),
        dash_phase: 0.0,
    });
}

impl From<&Document> for Vec<ConvPage> {
    /// Lower a model document to the flat [`ConvPage`] IR (compat fallback).
    fn from(doc: &Document) -> Vec<ConvPage> {
        let res = &doc.resources;
        let mut out: Vec<ConvPage> = Vec::new();
        for section in &doc.sections {
            for page in &section.pages {
                // A page whose sole content is a Sheet/Slide block expands into
                // one ConvPage per sheet/slide. Otherwise it is a flow/absolute
                // page laid out within the section geometry.
                let mut handled_special = false;
                for block in &page.blocks {
                    match &block.kind {
                        BlockKind::Sheet(sb) => {
                            for sheet in &sb.sheets {
                                out.push(sheet_page(sheet));
                            }
                            handled_special = true;
                        }
                        BlockKind::Slide(sl) => {
                            for slide in &sl.slides {
                                out.push(slide_page(slide, res));
                            }
                            handled_special = true;
                        }
                        _ => {}
                    }
                }
                if handled_special {
                    // Place any non-sheet/slide blocks of the same page in a flow
                    // page so nothing is silently dropped.
                    let rest: Vec<&Block> = page
                        .blocks
                        .iter()
                        .filter(|b| !matches!(b.kind, BlockKind::Sheet(_) | BlockKind::Slide(_)))
                        .collect();
                    if !rest.is_empty() {
                        let mut flow = Flow::new(section.geometry.clone(), res);
                        for b in rest {
                            flow.layout_block(b, 0.0);
                        }
                        out.extend(flow.pages);
                    }
                    continue;
                }

                let mut flow = Flow::new(section.geometry.clone(), res);
                flow.layout_blocks(&page.blocks, 0.0);
                out.extend(flow.pages);
            }
        }
        out
    }
}

/// Lower a model [`Document`] all the way to PDF bytes: `model → Vec<ConvPage> →`
/// the from-scratch [`PdfBuilder`](super::build::PdfBuilder) page path
/// (standard-14 fonts, WinAnsi, zero embedded font bytes). Text runs become
/// real `Tj` operators and shapes their bounding rectangles — the same
/// reconstruction every `*→PDF` reverse converter uses. Images resolved from
/// the model's [`ResourceTable`] are then embedded as real XObjects in a
/// second pass through [`Document::add_image`](crate::Document::add_image)
/// (the builder itself is text/vector-only).
///
/// This is the **compat fallback**; [`pdf_from_model_rich`] is the shipping
/// path (full Unicode, embedded fonts, styled layout).
pub fn pdf_from_model(doc: &Document) -> Vec<u8> {
    use super::build::{PdfBuilder, StdFont};

    let pages: Vec<ConvPage> = doc.into();
    let mut builder = PdfBuilder::new();
    for page in &pages {
        let idx = builder.add_page(page.width, page.height);
        for shape in &page.shapes {
            builder.rect(
                idx,
                shape.x,
                shape.y,
                shape.width,
                shape.height,
                shape.stroke,
                shape.fill,
            );
        }
        for text in &page.texts {
            let font = StdFont::pick(
                matches!(text.style.generic, Generic::Serif),
                matches!(text.style.generic, Generic::Mono),
                text.style.bold,
                text.style.italic,
            );
            // Highlight: paint the run's background as a filled rectangle BEHIND
            // the glyphs (drawn first so the text sits on top). The box spans the
            // run's measured width and one font-size of height — a word-processor
            // text highlight (`w:highlight`/`fo:background-color`). Runs without a
            // background skip this entirely, so existing output is unchanged.
            if let Some(bg) = text.style.background {
                builder.rect(
                    idx,
                    text.x,
                    text.y,
                    text.width.max(0.1),
                    text.height.max(1.0),
                    None,
                    Some(bg),
                );
            }
            let color = text.style.color.unwrap_or([0.0, 0.0, 0.0]);
            // `height` carries the run's font size (see `convert_pages`).
            builder.text(
                idx,
                text.x,
                text.y,
                text.height.max(1.0),
                &text.text,
                font,
                color,
            );
        }
    }
    embed_page_images(builder.finish(), &pages)
}

/// Second pass of [`pdf_from_model`]: re-open the built PDF and draw every
/// placed image with resolved bytes as a real XObject via
/// [`Document::add_image`](crate::Document::add_image) (PNG, JPEG, WebP, GIF,
/// TIFF or AVIF — anything else is skipped cleanly, as is a placement whose
/// resource never resolved). `y` flips from the ConvPage's top-down convention
/// to PDF user space. Returns the input bytes untouched when there is nothing
/// to draw or the round-trip fails.
fn embed_page_images(pdf: Vec<u8>, pages: &[ConvPage]) -> Vec<u8> {
    if pages
        .iter()
        .all(|p| p.images.iter().all(|i| i.png.is_empty()))
    {
        return pdf;
    }
    let Ok(mut doc) = crate::Document::open(&pdf) else {
        return pdf;
    };
    let mut drawn = false;
    for (idx, page) in pages.iter().enumerate() {
        for img in &page.images {
            if img.png.is_empty() {
                continue;
            }
            // ConvPage y is the box's top edge (top-down); add_image wants the
            // bottom-left corner in bottom-up PDF user space.
            let y_pdf = page.height - img.y - img.height;
            if doc
                .add_image(
                    (idx + 1) as u32,
                    &img.png,
                    img.x,
                    y_pdf,
                    img.width,
                    img.height,
                    1.0,
                )
                .is_ok()
            {
                drawn = true;
            }
        }
    }
    if drawn {
        doc.save()
    } else {
        pdf
    }
}

/// Lower a model [`Document`] to PDF through the **rich** renderer: the model's
/// semantic HTML ([`html_from_model`](crate::convert::web::html_from_model) —
/// full Unicode, styles, images as `data:` URIs) laid out by the engine's
/// HTML→PDF pipeline ([`render_with`](crate::html::render_with)), which shapes
/// with the model's own embedded faces and their aliases (the bundled fallback
/// families guarantee output when no usable font resource exists). This is the
/// same engine every Office→PDF
/// path renders through, so `model → PDF` keeps images, non-Latin scripts and
/// run styling instead of the std-14/WinAnsi `?` substitution of
/// [`pdf_from_model`] (which remains the dependency-free compat fallback).
///
/// Page geometry: a slide-deck model pages at the first slide's size with zero
/// margins (mirroring the PPTX/ODP `office→PDF` paths); positioned pages also
/// use zero outer margins because their generated page sections carry the
/// per-section geometry. Other documents use the first section's size/margins.
pub fn pdf_from_model_rich(doc: &Document) -> Vec<u8> {
    let html = crate::convert::web::html_from_model(doc);
    let (geometry, margins) = match first_slide_geometry(doc) {
        Some(slide_geom) => (slide_geom, crate::html::Margins::uniform(0.0)),
        None => {
            let geom = doc
                .sections
                .first()
                .map(|s| s.geometry.clone())
                .unwrap_or_default();
            let m = geom.margins;
            let margins = if crate::convert::web::model_has_positioned_pages(doc) {
                crate::html::Margins::uniform(0.0)
            } else {
                crate::html::Margins {
                    top: m.top,
                    right: m.right,
                    bottom: m.bottom,
                    left: m.left,
                }
            };
            (geom, margins)
        }
    };
    let mut opts = crate::html::RenderOptions::new(geometry.width, geometry.height);
    opts.margins = margins;
    // Browser print behaviour: content wider than the page's content area is
    // scaled onto the sheet instead of being emitted outside the page box,
    // where nothing of it reaches the reader and no extractor can see it. A
    // document that fits is unaffected (the scale stays 1).
    opts.fit_to_page = true;
    let fonts = model_provided_fonts(doc);
    let pdf = crate::html::render_with(&html, &fonts, &opts);
    let alts = model_image_alts(doc);
    if !alts.iter().any(Option::is_some) {
        return pdf;
    }
    let Ok(mut rendered) = crate::Document::open(&pdf) else {
        return pdf;
    };
    for (index, alt) in alts.into_iter().enumerate() {
        if let Some(alt) = alt.filter(|alt| !alt.is_empty()) {
            let _ = rendered.set_figure_alt(index, &alt);
        }
    }
    rendered.to_tagged(false)
}

fn model_provided_fonts(doc: &Document) -> Vec<crate::html::ProvidedFont> {
    let mut fonts = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for resource in doc.resources.fonts.values() {
        if resource.bytes.is_empty() {
            continue;
        }
        for family in std::iter::once(&resource.family).chain(resource.aliases.iter()) {
            let family = family.trim();
            if family.is_empty() {
                continue;
            }
            let key = (
                family.to_ascii_lowercase(),
                resource.weight.clamp(1, 1000),
                resource.italic,
            );
            if seen.insert(key) {
                fonts.push(crate::html::ProvidedFont {
                    family: family.to_string(),
                    weight: resource.weight.clamp(1, 1000),
                    italic: resource.italic,
                    ttf: resource.bytes.clone(),
                });
            }
        }
    }
    fonts
}

fn model_image_alts(doc: &Document) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for section in &doc.sections {
        for page in &section.pages {
            for block in &page.blocks {
                collect_model_image_alts(block, &mut out);
            }
        }
    }
    out
}

fn collect_model_image_alts(block: &Block, out: &mut Vec<Option<String>>) {
    match &block.kind {
        BlockKind::Image(image) => out.push(image.alt.clone()),
        BlockKind::Paragraph(p) => collect_inline_image_alts(&p.runs, out),
        BlockKind::Heading(h) => collect_inline_image_alts(&h.para.runs, out),
        BlockKind::List(list) => {
            for item in &list.items {
                for block in &item.blocks {
                    collect_model_image_alts(block, out);
                }
            }
        }
        BlockKind::Table(table) => {
            for row in &table.rows {
                for cell in &row.cells {
                    for block in &cell.blocks {
                        collect_model_image_alts(block, out);
                    }
                }
            }
        }
        BlockKind::TextBox(textbox) => {
            for block in &textbox.blocks {
                collect_model_image_alts(block, out);
            }
        }
        BlockKind::Blockquote(quote) => {
            for block in &quote.blocks {
                collect_model_image_alts(block, out);
            }
        }
        BlockKind::Slide(deck) => {
            for slide in &deck.slides {
                for block in &slide.shapes {
                    collect_model_image_alts(block, out);
                }
                for placeholder in &slide.placeholders {
                    collect_model_image_alts(&placeholder.block, out);
                }
            }
        }
        BlockKind::Sheet(_)
        | BlockKind::Shape(_)
        | BlockKind::CodeBlock(_)
        | BlockKind::HorizontalRule => {}
    }
}

fn collect_inline_image_alts(runs: &[Inline], out: &mut Vec<Option<String>>) {
    for run in runs {
        match run {
            Inline::Image(image) => out.push(image.alt.clone()),
            Inline::Link { children, .. } => collect_inline_image_alts(children, out),
            _ => {}
        }
    }
}

/// The geometry of the first slide of a slide-deck model, or `None` when the
/// model carries no [`Slide`] block (i.e. it pages like prose/sheets).
fn first_slide_geometry(doc: &Document) -> Option<PageGeometry> {
    for section in &doc.sections {
        for page in &section.pages {
            for block in &page.blocks {
                if let BlockKind::Slide(sb) = &block.kind {
                    if let Some(slide) = sb.slides.first() {
                        return Some(slide.geometry.clone());
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Block, BlockId, BlockKind, CellValue, Document, Heading, Inline, InlineRun, List, ListItem,
        ListMarker, Page, Paragraph, Section, Sheet, SheetBlock, SheetCell, SheetRow, TextBox,
    };

    fn run(text: &str) -> Inline {
        Inline::Run(InlineRun {
            text: text.to_string(),
            style: CharStyle {
                size_pt: 12.0,
                ..CharStyle::default()
            },
            source_index: None,
            width_pt: None,
        })
    }

    fn paragraph(text: &str) -> Paragraph {
        Paragraph {
            runs: vec![run(text)],
            ..Paragraph::default()
        }
    }

    fn block(kind: BlockKind, frame: Option<Rect>) -> Block {
        Block {
            paint_order: None,
            id: BlockId(0),
            frame,
            rotation: crate::model::Rotation::D0,
            kind,
        }
    }

    /// A page with a heading + a flowed paragraph + an absolute text box lowers
    /// to a ConvPage whose PlacedText carries all three strings, the text box
    /// near its frame.
    #[test]
    fn flow_and_absolute_text_lower_to_placed_text() {
        let heading = block(
            BlockKind::Heading(Heading {
                level: 1,
                para: paragraph("Big Title"),
            }),
            None,
        );
        let body = block(
            BlockKind::Paragraph(paragraph("Some flowing body text.")),
            None,
        );
        let textbox = block(
            BlockKind::TextBox(TextBox {
                blocks: vec![block(
                    BlockKind::Paragraph(paragraph("Floating note")),
                    None,
                )],
                paint: None,
            }),
            Some(Rect::new(300.0, 250.0, 180.0, 40.0)),
        );

        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![heading, body, textbox],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };

        let pages: Vec<ConvPage> = (&doc).into();
        assert_eq!(pages.len(), 1, "single section page ⇒ one ConvPage");
        let texts = &pages[0].texts;

        let heading_run = texts
            .iter()
            .find(|t| t.text == "Big Title")
            .expect("heading text present");
        let body_run = texts
            .iter()
            .find(|t| t.text == "Some flowing body text.")
            .expect("flow paragraph text present");
        // The heading flows above the body.
        assert!(
            heading_run.y < body_run.y,
            "heading is laid out above the body"
        );

        let note = texts
            .iter()
            .find(|t| t.text == "Floating note")
            .expect("absolute text-box text present");
        // The absolute box sits at (≈300, ≈250) — near its frame origin.
        assert!((note.x - 300.0).abs() < 1.0, "text box near frame x");
        assert!((note.y - 250.0).abs() < 1.0, "text box near frame y");
    }

    /// A Sheet block lowers to a grid ConvPage holding the cell strings at
    /// distinct column positions.
    #[test]
    fn sheet_lowers_to_grid_conv_page() {
        let cell = |v: CellValue| SheetCell {
            value: v,
            ..SheetCell::default()
        };
        let sheet = Sheet {
            name: "Data".to_string(),
            rows: vec![
                SheetRow {
                    cells: vec![
                        cell(CellValue::Text("Name".to_string())),
                        cell(CellValue::Text("Qty".to_string())),
                    ],
                    ..Default::default()
                },
                SheetRow {
                    cells: vec![
                        cell(CellValue::Text("Widget".to_string())),
                        cell(CellValue::Number(42.0)),
                    ],
                    ..Default::default()
                },
            ],
            merges: Vec::new(),
            col_widths: vec![120.0, 80.0],
            ..Default::default()
        };

        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![block(
                        BlockKind::Sheet(SheetBlock {
                            sheets: vec![sheet],
                        }),
                        None,
                    )],
                    absolute: true,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };

        let pages: Vec<ConvPage> = (&doc).into();
        assert_eq!(pages.len(), 1, "one sheet ⇒ one ConvPage");
        let texts = &pages[0].texts;

        for want in ["Name", "Qty", "Widget", "42"] {
            assert!(
                texts.iter().any(|t| t.text == want),
                "cell text {want:?} present in grid"
            );
        }

        // Header cells share a row (same y) at different columns (different x).
        let name = texts.iter().find(|t| t.text == "Name").unwrap();
        let qty = texts.iter().find(|t| t.text == "Qty").unwrap();
        assert!((name.y - qty.y).abs() < 0.5, "header cells on the same row");
        assert!(qty.x > name.x, "Qty column to the right of Name column");
    }

    /// `pdf_from_model` produces a valid PDF whose text is extractable.
    #[test]
    fn pdf_from_model_round_trips_text() {
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![block(BlockKind::Paragraph(paragraph("Bridge works")), None)],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };

        let pdf = pdf_from_model(&doc);
        assert_eq!(&pdf[0..5], b"%PDF-", "starts with PDF header");
        assert!(
            pdf.windows(5).any(|w| w == b"%%EOF"),
            "ends with EOF marker"
        );

        let reopened = crate::Document::open(&pdf).expect("re-open built PDF");
        assert_eq!(reopened.page_count(), 1);
        let runs = reopened.page_text_runs(1).unwrap();
        assert!(
            runs.iter().any(|r| r.text.contains("Bridge")),
            "model text survives the round-trip"
        );
    }

    /// A run paragraph carrying a highlight (`CharStyle.background`).
    fn highlighted_paragraph(text: &str, bg: [f64; 3]) -> Paragraph {
        Paragraph {
            runs: vec![Inline::Run(InlineRun {
                text: text.to_string(),
                style: CharStyle {
                    size_pt: 12.0,
                    background: Some(bg),
                    ..CharStyle::default()
                },
                source_index: None,
                width_pt: None,
            })],
            ..Paragraph::default()
        }
    }

    /// A highlighted run lowers to a `PlacedText` whose style carries the
    /// background, and `pdf_from_model` paints that highlight as a filled
    /// rectangle (the fill colour op) *before* the glyphs.
    #[test]
    fn highlighted_run_paints_background_rect() {
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![block(
                        BlockKind::Paragraph(highlighted_paragraph("HiLite", [1.0, 1.0, 0.0])),
                        None,
                    )],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };

        // The lowering carries the background onto the PlacedText.
        let pages: Vec<ConvPage> = (&doc).into();
        let placed = pages[0]
            .texts
            .iter()
            .find(|t| t.text == "HiLite")
            .expect("highlighted run present");
        assert_eq!(
            placed.style.background,
            Some([1.0, 1.0, 0.0]),
            "background lowered onto the placed run"
        );

        // The PDF content paints the yellow fill (a `1 1 0 rg` + `re ... f`)
        // before drawing the text — and a plain document carries no such fill.
        let pdf = pdf_from_model(&doc);
        let body = String::from_utf8_lossy(&pdf);
        assert!(
            body.contains("1 1 0 rg") && body.contains(" re\nf\n"),
            "highlight emits a filled yellow rectangle"
        );

        let plain = pdf_from_model(&Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![block(BlockKind::Paragraph(paragraph("plain")), None)],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        });
        assert!(
            !String::from_utf8_lossy(&plain).contains("1 1 0 rg"),
            "a plain run paints no highlight fill"
        );
    }

    // ── pure helper units ────────────────────────────────────────────────────

    #[test]
    fn alpha_spreadsheet_letters() {
        assert_eq!(alpha(1, true), "A");
        assert_eq!(alpha(26, true), "Z");
        assert_eq!(alpha(27, true), "AA");
        assert_eq!(alpha(52, false), "az");
        assert_eq!(alpha(0, true), ""); // n=0 → empty
    }

    #[test]
    fn roman_numerals_and_out_of_range() {
        assert_eq!(roman(1), "I");
        assert_eq!(roman(4), "IV");
        assert_eq!(roman(9), "IX");
        assert_eq!(roman(40), "XL");
        assert_eq!(roman(90), "XC");
        assert_eq!(roman(400), "CD");
        assert_eq!(roman(900), "CM");
        assert_eq!(roman(2024), "MMXXIV");
        assert_eq!(roman(3999), "MMMCMXCIX");
        // Out of 1..=3999 falls back to decimal.
        assert_eq!(roman(0), "0");
        assert_eq!(roman(4000), "4000");
    }

    #[test]
    fn list_prefix_for_each_marker() {
        // N same-level items: the prefix of the last one exercises ordinal N.
        let mk = |marker: ListMarker, n: usize| List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: true,
            marker,
            items: vec![ListItem::default(); n],
            start: 1,
        };
        let last = |l: &List| list_prefixes(l).last().unwrap().clone();
        assert_eq!(last(&mk(ListMarker::Bullet('•'), 1)), "• ");
        assert_eq!(last(&mk(ListMarker::Decimal, 3)), "3. ");
        assert_eq!(last(&mk(ListMarker::LowerAlpha, 1)), "a. ");
        assert_eq!(last(&mk(ListMarker::UpperAlpha, 2)), "B. ");
        assert_eq!(last(&mk(ListMarker::LowerRoman, 4)), "iv. ");
        assert_eq!(last(&mk(ListMarker::UpperRoman, 9)), "IX. ");
        // `start` seeds level 0; a `)` suffix rides every ordinal; a deeper
        // item numbers within its own level (and resets on return).
        let numbered = List {
            ordered: true,
            marker: ListMarker::Decimal,
            items: vec![
                ListItem::default(),
                ListItem {
                    level: 1,
                    ..Default::default()
                },
                ListItem::default(),
            ],
            start: 4,
            marker_suffix: Some(')'),
            levels: Vec::new(),
            marker_prefix: None,
        };
        assert_eq!(list_prefixes(&numbered), vec!["4) ", "1) ", "5) "]);
    }

    #[test]
    fn format_number_integral_and_fractional() {
        assert_eq!(format_number(42.0), "42");
        assert_eq!(format_number(-7.0), "-7");
        assert_eq!(format_number(3.5), "3.5");
        assert_eq!(format_number(1.0 / 3.0), "0.333333"); // capped to 6 fracs
        assert_eq!(format_number(2.50000), "2.5"); // trailing zeros stripped
    }

    #[test]
    fn cell_value_text_variants() {
        assert_eq!(cell_value_text(&CellValue::Empty), "");
        assert_eq!(cell_value_text(&CellValue::Text("x".into())), "x");
        assert_eq!(cell_value_text(&CellValue::Number(12.0)), "12");
        assert_eq!(cell_value_text(&CellValue::Bool(true)), "TRUE");
        assert_eq!(cell_value_text(&CellValue::Bool(false)), "FALSE");
    }

    #[test]
    fn column_offsets_and_width() {
        let widths = [50.0, 80.0, 30.0];
        let offs = column_offsets(&widths, 10.0);
        assert_eq!(offs, vec![10.0, 60.0, 140.0]);
        assert_eq!(column_width(&widths, 1), 80.0);
        // Out-of-range index falls back to a default width (non-zero).
        assert!(column_width(&widths, 99) > 0.0);
        assert!(column_width(&[], 0) > 0.0);
    }

    // ── block-type lowering integration ──────────────────────────────────────

    fn doc_with(kind: BlockKind, frame: Option<Rect>) -> Document {
        Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![block(kind, frame)],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        }
    }

    #[test]
    fn ordered_list_lowers_with_numbered_prefixes() {
        let list = List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: true,
            marker: ListMarker::Decimal,
            items: vec![
                ListItem {
                    blocks: vec![block(BlockKind::Paragraph(paragraph("First")), None)],
                    level: 0,
                    label: None,
                },
                ListItem {
                    blocks: vec![block(BlockKind::Paragraph(paragraph("Second")), None)],
                    level: 0,
                    label: None,
                },
            ],
            start: 1,
        };
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::List(list), None)).into();
        let joined: String = pages[0].texts.iter().map(|t| t.text.as_str()).collect();
        assert!(joined.contains("First") && joined.contains("Second"));
    }

    #[test]
    fn code_block_lowers_to_monospace_text() {
        let code = crate::model::CodeBlock {
            lang: Some("rust".into()),
            code: "fn main() {}\nlet x = 1;".into(),
        };
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::CodeBlock(code), None)).into();
        let joined: String = pages[0].texts.iter().map(|t| t.text.as_str()).collect();
        assert!(joined.contains("fn main") || joined.contains("let x"));
    }

    #[test]
    fn blockquote_lowers_its_inner_blocks() {
        let quote = crate::model::Blockquote {
            blocks: vec![block(BlockKind::Paragraph(paragraph("Quoted line")), None)],
        };
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::Blockquote(quote), None)).into();
        let joined: String = pages[0].texts.iter().map(|t| t.text.as_str()).collect();
        assert!(joined.contains("Quoted line"));
    }

    #[test]
    fn rule_block_lowers_without_panicking() {
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::HorizontalRule, None)).into();
        assert_eq!(pages.len(), 1);
    }

    #[test]
    fn pdf_from_model_produces_valid_pdf_bytes() {
        let pdf = pdf_from_model(&doc_with(
            BlockKind::Paragraph(paragraph("Hello PDF")),
            None,
        ));
        assert!(pdf.starts_with(b"%PDF-"), "starts with PDF magic");
        assert!(pdf.windows(5).any(|w| w == b"%%EOF"), "has EOF marker");
    }

    // ── absolute placement (frame = Some) drives the place_* functions ─────────

    fn shape(fill: Option<[f64; 3]>) -> Shape {
        Shape {
            segments: vec![
                PathSeg::Move(0.0, 0.0),
                PathSeg::Line(10.0, 0.0),
                PathSeg::Cubic(10.0, 0.0, 20.0, 5.0, 20.0, 10.0),
                PathSeg::Close,
            ],
            fill,
            stroke: Some([0.0, 0.0, 1.0]),
            stroke_width: 2.0,
            dash: vec![3.0, 2.0],
            ..Default::default()
        }
    }

    #[test]
    fn absolute_shape_translates_segments_to_frame_origin() {
        let frame = Rect::new(100.0, 200.0, 30.0, 30.0);
        let pages: Vec<ConvPage> =
            (&doc_with(BlockKind::Shape(shape(Some([1.0, 0.0, 0.0]))), Some(frame))).into();
        assert_eq!(pages[0].shapes.len(), 1, "one placed shape");
        let s = &pages[0].shapes[0];
        assert_eq!((s.x, s.y), (100.0, 200.0));
        assert_eq!(s.fill, Some([1.0, 0.0, 0.0]));
        assert_eq!(s.stroke, Some([0.0, 0.0, 1.0]));
        assert_eq!(s.dash, vec![3.0, 2.0]);
        // The first Move is offset by the frame origin (segments are stored
        // frame-relative, translated on placement).
        match s.segments[0] {
            PathSeg::Move(x, y) => assert_eq!((x, y), (100.0, 200.0)),
            other => panic!("expected Move, got {other:?}"),
        }
        // The Cubic's three control points are all offset.
        match s.segments[2] {
            PathSeg::Cubic(x1, y1, x2, y2, x3, y3) => {
                assert_eq!((x1, y1), (110.0, 200.0));
                assert_eq!((x2, y2), (120.0, 205.0));
                assert_eq!((x3, y3), (120.0, 210.0));
            }
            other => panic!("expected Cubic, got {other:?}"),
        }
        // Close passes through unchanged.
        assert!(matches!(s.segments[3], PathSeg::Close));
    }

    #[test]
    fn absolute_image_records_box_and_skips_zero_size() {
        let img = ImageRef {
            resource: 7,
            alt: None,
            ..Default::default()
        };
        let frame = Rect::new(50.0, 60.0, 120.0, 90.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::Image(img.clone()), Some(frame))).into();
        assert_eq!(pages[0].images.len(), 1);
        let pi = &pages[0].images[0];
        assert_eq!((pi.x, pi.y, pi.width, pi.height), (50.0, 60.0, 120.0, 90.0));
        // Resource 7 is dangling (empty ResourceTable): the placement box is
        // still recorded, with an empty payload.
        assert!(pi.png.is_empty(), "dangling resource carries no bytes");

        // A zero-sized frame is skipped entirely (the early return).
        let pages: Vec<ConvPage> =
            (&doc_with(BlockKind::Image(img), Some(Rect::new(0.0, 0.0, 0.0, 40.0)))).into();
        assert!(pages[0].images.is_empty(), "zero-width image not placed");
    }

    /// A real 1×1 PNG (valid, decodable) for image-carrying model fixtures.
    fn tiny_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0xDA, 0x63, 0xFC, 0xCF, 0xC0, 0x50, 0x0F, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xA9,
            0x8C, 0x21, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    /// Register `tiny_png` under resource id 7 in `doc`'s ResourceTable.
    fn with_tiny_png(mut doc: Document) -> Document {
        doc.resources.images.insert(
            7,
            crate::model::ImageResource {
                bytes: tiny_png(),
                format: "png".into(),
            },
        );
        doc
    }

    /// An image whose resource id resolves carries the actual blob bytes onto
    /// the `PlacedImage` (no more empty payload).
    #[test]
    fn absolute_image_resolves_resource_bytes() {
        let img = ImageRef {
            resource: 7,
            alt: None,
            ..Default::default()
        };
        let doc = with_tiny_png(doc_with(
            BlockKind::Image(img),
            Some(Rect::new(50.0, 60.0, 120.0, 90.0)),
        ));
        let pages: Vec<ConvPage> = (&doc).into();
        assert_eq!(pages[0].images.len(), 1);
        let pi = &pages[0].images[0];
        assert_eq!(pi.png, tiny_png(), "resolved blob rides on the placement");
    }

    /// A frameless image block flows at the pen, sized from its intrinsic pixel
    /// dimensions (1px = 1pt for a 1×1 PNG).
    #[test]
    fn frameless_image_flows_at_intrinsic_size() {
        let img = ImageRef {
            resource: 7,
            alt: None,
            ..Default::default()
        };
        let doc = with_tiny_png(doc_with(BlockKind::Image(img), None));
        let pages: Vec<ConvPage> = (&doc).into();
        assert_eq!(pages[0].images.len(), 1, "frameless image placed in flow");
        let pi = &pages[0].images[0];
        assert!(
            (pi.width - 1.0).abs() < 0.01 && (pi.height - 1.0).abs() < 0.01,
            "1×1 px sizes to 1×1 pt, got {}×{}",
            pi.width,
            pi.height
        );
        assert_eq!(pi.x, PageGeometry::a4().margins.left, "placed at the pen");
        assert!(!pi.png.is_empty(), "bytes resolved for the flow placement");
    }

    /// `pdf_from_model` embeds a resolved image as a real XObject: the reopened
    /// PDF reports one image element on the page, at the frame's box.
    #[test]
    fn pdf_from_model_embeds_resolved_images() {
        let img = ImageRef {
            resource: 7,
            alt: None,
            ..Default::default()
        };
        let doc = with_tiny_png(doc_with(
            BlockKind::Image(img),
            Some(Rect::new(50.0, 60.0, 120.0, 90.0)),
        ));
        let pdf = pdf_from_model(&doc);
        let reopened = crate::Document::open(&pdf).expect("re-open built PDF");
        let images = reopened.page_image_elements(1);
        assert_eq!(images.len(), 1, "the placed image is a real XObject");
        // A dangling resource id must not regress into a broken embed: the
        // second pass skips empty payloads and the PDF still opens.
        let dangling = doc_with(
            BlockKind::Image(ImageRef {
                resource: 99,
                alt: None,
                ..Default::default()
            }),
            Some(Rect::new(10.0, 10.0, 40.0, 40.0)),
        );
        let pdf = pdf_from_model(&dangling);
        let reopened = crate::Document::open(&pdf).expect("re-open dangling-image PDF");
        assert!(reopened.page_image_elements(1).is_empty());
    }

    /// The rich route (`pdf_from_model_rich`) keeps full Unicode — no WinAnsi
    /// `?` substitution — AND draws the model's images as real XObjects.
    #[test]
    fn pdf_from_model_rich_keeps_unicode_and_draws_images() {
        let mut doc = with_tiny_png(doc_with(
            BlockKind::Paragraph(paragraph("Prix : 3 € — café")),
            None,
        ));
        // Add the image alongside the paragraph on the same page.
        doc.sections[0].pages[0].blocks.push(block(
            BlockKind::Image(ImageRef {
                resource: 7,
                alt: None,
                ..Default::default()
            }),
            Some(Rect::new(100.0, 300.0, 80.0, 80.0)),
        ));

        let pdf = pdf_from_model_rich(&doc);
        assert!(pdf.starts_with(b"%PDF-"), "rich route emits a PDF");
        let reopened = crate::Document::open(&pdf).expect("re-open rich PDF");
        assert!(reopened.page_count() >= 1);
        let text = reopened.to_text();
        assert!(
            text.contains('€') && text.contains("café"),
            "Unicode survives the rich route (no '?' substitution): {text}"
        );
        assert!(
            !reopened.page_image_elements(1).is_empty(),
            "the model image is drawn as a real XObject"
        );
    }

    #[test]
    fn rich_pdf_embeds_font_resource_selected_by_model_style() {
        let family = "Model Embedded Alias";
        let mut para = paragraph("Embedded font round trip");
        para.runs = vec![Inline::Run(InlineRun {
            text: "Embedded font round trip".into(),
            style: CharStyle {
                family: family.into(),
                size_pt: 14.0,
                bold: true,
                italic: true,
                ..CharStyle::default()
            },
            source_index: None,
            width_pt: None,
        })];
        let mut doc = doc_with(BlockKind::Paragraph(para), None);
        doc.resources.fonts.insert(
            "font-1".into(),
            crate::model::FontResource {
                family: family.into(),
                aliases: vec!["ABCDEF+ModelEmbeddedAlias-SemiBoldItalic".into()],
                weight: 600,
                italic: true,
                bytes: crate::font::bundled::FALLBACK_TTF.to_vec(),
            },
        );

        let rendered = crate::Document::open(&pdf_from_model_rich(&doc)).expect("valid rich PDF");
        let fonts = rendered.embedded_fonts_v2();
        assert!(
            fonts.iter().any(|font| {
                font.base_fonts
                    .iter()
                    .any(|name| name.contains("ModelEmbeddedAlias"))
            }),
            "the run must use its model font instead of the generic fallback: {fonts:?}"
        );
        assert!(rendered.to_text().contains("Embedded font round trip"));
    }

    #[test]
    fn rich_pdf_preserves_page_boundaries_frames_and_images_across_sections() {
        let page = |text: &str, x: f64, with_image: bool| {
            let mut blocks = vec![block(
                BlockKind::Paragraph(paragraph(text)),
                Some(Rect::new(x, 40.0, 140.0, 24.0)),
            )];
            if with_image {
                blocks.push(block(
                    BlockKind::Image(ImageRef {
                        resource: 7,
                        alt: None,
                        ..Default::default()
                    }),
                    Some(Rect::new(180.0, 90.0, 40.0, 30.0)),
                ));
            }
            Page {
                blocks,
                absolute: false,
            }
        };
        let section = |margin: f64, page: Page| Section {
            geometry: PageGeometry {
                width: 320.0,
                height: 200.0,
                margins: crate::model::Margins::uniform(margin),
                ..PageGeometry::default()
            },
            pages: vec![page],
            ..Section::default()
        };
        let doc = with_tiny_png(Document {
            sections: vec![
                section(8.0, page("First page", 24.0, false)),
                section(30.0, page("Second page", 140.0, true)),
            ],
            ..Document::default()
        });

        let reopened = crate::Document::open(&pdf_from_model_rich(&doc)).expect("valid rich PDF");
        assert_eq!(reopened.page_count(), 2, "one output page per model page");
        let first = reopened.page_text_elements(1);
        let second = reopened.page_text_elements(2);
        let first_text = first.iter().find(|e| e.text.contains("First"));
        let second_text = second.iter().find(|e| e.text.contains("Second"));
        assert!(first_text.is_some(), "first-page text stays on page 1");
        assert!(second_text.is_some(), "second-page text stays on page 2");
        assert!(!first.iter().any(|e| e.text.contains("Second")));
        assert!(!second.iter().any(|e| e.text.contains("First")));
        assert!((first_text.unwrap().x - 24.0).abs() < 1.0);
        assert!((second_text.unwrap().x - 140.0).abs() < 1.0);
        assert_eq!(reopened.page_image_elements(2).len(), 1);
        assert!(reopened.page_image_elements(1).is_empty());
    }

    #[test]
    fn positioned_text_does_not_reapply_flow_indentation() {
        let mut para = paragraph("Framed text");
        para.style.indent_left_pt = 50.0;
        para.style.space_before_pt = 20.0;
        let doc = doc_with(
            BlockKind::Paragraph(para),
            Some(Rect::new(24.0, 40.0, 180.0, 24.0)),
        );
        let reopened = crate::Document::open(&pdf_from_model_rich(&doc)).expect("valid rich PDF");
        let text = reopened
            .page_text_elements(1)
            .into_iter()
            .find(|e| e.text.contains("Framed"))
            .expect("positioned text");
        assert!(
            (text.x - 24.0).abs() < 1.0,
            "the frame owns x; flow indentation must not shift it again: {}",
            text.x
        );
    }

    #[test]
    fn positioned_full_page_image_paints_behind_text() {
        let doc = with_tiny_png(Document {
            sections: vec![Section {
                geometry: PageGeometry {
                    width: 320.0,
                    height: 200.0,
                    margins: crate::model::Margins::uniform(0.0),
                    ..PageGeometry::default()
                },
                pages: vec![Page {
                    blocks: vec![
                        block(
                            BlockKind::Paragraph(paragraph("Visible title")),
                            Some(Rect::new(24.0, 40.0, 180.0, 24.0)),
                        ),
                        block(
                            BlockKind::Image(ImageRef {
                                resource: 7,
                                alt: None,
                                ..Default::default()
                            }),
                            Some(Rect::new(0.0, 0.0, 320.0, 200.0)),
                        ),
                    ],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        });
        let reopened = crate::Document::open(&pdf_from_model_rich(&doc)).expect("valid rich PDF");
        let content = reopened.page_content(1).expect("page content");
        let text = content
            .windows(2)
            .position(|bytes| bytes == b"BT")
            .expect("text operator");
        let image = content
            .windows(2)
            .position(|bytes| bytes == b"Do")
            .expect("image operator");
        assert!(image < text, "the backdrop must paint before the title");
    }

    #[test]
    fn flowing_sheet_with_anchored_image_paginates_without_clipping() {
        let rows = (0..80)
            .map(|i| SheetRow {
                cells: vec![crate::model::SheetCell {
                    value: CellValue::Text(format!("ROW{i}")),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect();
        let doc = with_tiny_png(Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![
                        block(
                            BlockKind::Sheet(SheetBlock {
                                sheets: vec![Sheet {
                                    name: "Long".into(),
                                    rows,
                                    ..Sheet::default()
                                }],
                            }),
                            None,
                        ),
                        block(
                            BlockKind::Image(ImageRef {
                                resource: 7,
                                alt: None,
                                ..Default::default()
                            }),
                            Some(Rect::new(500.0, 20.0, 40.0, 40.0)),
                        ),
                    ],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        });
        let reopened = crate::Document::open(&pdf_from_model_rich(&doc)).expect("valid rich PDF");
        assert!(reopened.page_count() > 1, "the long sheet must paginate");
        assert!(reopened.to_text().contains("ROW79"), "last row survives");
    }

    #[test]
    fn rich_pdf_preserves_image_alt_as_document_structure() {
        let mut doc = with_tiny_png(doc_with(
            BlockKind::Image(ImageRef {
                resource: 7,
                alt: Some("Accessible name".into()),
                ..Default::default()
            }),
            Some(Rect::new(40.0, 40.0, 80.0, 80.0)),
        ));
        doc.sections[0].pages[0].blocks.push(block(
            BlockKind::Paragraph(paragraph("Body after image")),
            Some(Rect::new(40.0, 140.0, 180.0, 24.0)),
        ));
        let reopened = crate::Document::open(&pdf_from_model_rich(&doc)).expect("valid rich PDF");
        let alt = reopened
            .reconstruct_model()
            .sections
            .into_iter()
            .flat_map(|section| section.pages)
            .flat_map(|page| page.blocks)
            .find_map(|block| match block.kind {
                BlockKind::Image(image) => Some(image.alt),
                _ => None,
            })
            .flatten();
        assert_eq!(alt.as_deref(), Some("Accessible name"));
    }

    #[test]
    fn absolute_list_box_places_each_item_with_prefix_and_indent() {
        let list = List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: false,
            marker: ListMarker::Bullet('*'),
            items: vec![
                ListItem {
                    blocks: vec![block(BlockKind::Paragraph(paragraph("alpha")), None)],
                    level: 0,
                    label: None,
                },
                ListItem {
                    blocks: vec![block(BlockKind::Paragraph(paragraph("beta")), None)],
                    level: 1, // deeper → larger indent
                    label: None,
                },
            ],
            start: 1,
        };
        let frame = Rect::new(40.0, 40.0, 300.0, 200.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::List(list), Some(frame))).into();
        let texts = &pages[0].texts;
        let a = texts.iter().find(|t| t.text == "* alpha").expect("item 0");
        let b = texts.iter().find(|t| t.text == "* beta").expect("item 1");
        assert_eq!(a.x, 40.0, "level-0 item at frame x");
        assert_eq!(b.x, 40.0 + 18.0, "level-1 item indented by 18pt");
        assert!(b.y > a.y, "second item below the first");
    }

    #[test]
    fn absolute_table_box_places_cells_on_a_column_grid() {
        let cell = |s: &str| crate::model::Cell {
            blocks: vec![block(BlockKind::Paragraph(paragraph(s)), None)],
            ..crate::model::Cell::default()
        };
        let table = Table {
            rows: vec![
                crate::model::Row {
                    cells: vec![cell("R0C0"), cell("R0C1")],
                    height: Some(20.0),
                    is_header: true,
                },
                crate::model::Row {
                    cells: vec![cell("R1C0"), cell("")], // empty cell skipped
                    height: None,
                    is_header: false,
                },
            ],
            col_widths: vec![100.0, 60.0],
            border: Default::default(),
        };
        let frame = Rect::new(30.0, 30.0, 200.0, 100.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::Table(table), Some(frame))).into();
        let texts = &pages[0].texts;
        let c00 = texts.iter().find(|t| t.text == "R0C0").unwrap();
        let c01 = texts.iter().find(|t| t.text == "R0C1").unwrap();
        let c10 = texts.iter().find(|t| t.text == "R1C0").unwrap();
        assert_eq!(c00.x, 30.0, "first column at frame x");
        assert!(c01.x > c00.x, "second column to the right");
        assert!(c10.y > c00.y, "second row below header");
        // The empty cell produced no text.
        assert_eq!(texts.iter().filter(|t| t.text.is_empty()).count(), 0);
    }

    #[test]
    fn absolute_code_box_places_each_nonblank_line() {
        let code = crate::model::CodeBlock {
            lang: None,
            code: "line1\n\nline3".into(), // blank middle line skipped
        };
        let frame = Rect::new(20.0, 20.0, 400.0, 200.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::CodeBlock(code), Some(frame))).into();
        let texts = &pages[0].texts;
        assert!(texts.iter().any(|t| t.text == "line1"));
        assert!(texts.iter().any(|t| t.text == "line3"));
        assert!(!texts.iter().any(|t| t.text.is_empty()));
        // Monospace generic carried through.
        let l1 = texts.iter().find(|t| t.text == "line1").unwrap();
        assert_eq!(l1.style.generic, Generic::Mono);
    }

    #[test]
    fn absolute_quote_box_indents_inner_blocks() {
        let quote = crate::model::Blockquote {
            blocks: vec![block(BlockKind::Paragraph(paragraph("quoted")), None)],
        };
        let frame = Rect::new(10.0, 10.0, 300.0, 100.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::Blockquote(quote), Some(frame))).into();
        let q = pages[0].texts.iter().find(|t| t.text == "quoted").unwrap();
        // place_quote_box nudges content right by 18pt from the frame x.
        assert_eq!(q.x, 10.0 + 18.0);
    }

    #[test]
    fn absolute_rule_emits_a_thin_horizontal_stroke() {
        let frame = Rect::new(72.0, 100.0, 200.0, 0.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::HorizontalRule, Some(frame))).into();
        assert_eq!(pages[0].shapes.len(), 1, "rule emits a stroke shape");
        let s = &pages[0].shapes[0];
        assert_eq!(s.height, 0.0, "rule is a zero-height line");
        assert_eq!(s.stroke, Some([0.6, 0.6, 0.6]));
        assert!(s.fill.is_none());
        assert_eq!(s.segments.len(), 2, "a Move + a Line");
    }

    #[test]
    fn absolute_textbox_stacks_inner_blocks_from_frame() {
        let tb = TextBox {
            blocks: vec![
                block(BlockKind::Paragraph(paragraph("one")), None),
                block(BlockKind::Paragraph(paragraph("two")), None),
            ],
            paint: None,
        };
        let frame = Rect::new(15.0, 25.0, 200.0, 100.0);
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::TextBox(tb), Some(frame))).into();
        let one = pages[0].texts.iter().find(|t| t.text == "one").unwrap();
        let two = pages[0].texts.iter().find(|t| t.text == "two").unwrap();
        assert_eq!(one.x, 15.0);
        assert!(two.y > one.y, "second paragraph below the first");
    }

    // ── slide lowering ────────────────────────────────────────────────────────

    #[test]
    fn slide_block_lowers_to_one_conv_page_per_slide() {
        use crate::model::slide::{Placeholder, PlaceholderRole, Slide, SlideBlock};
        let title = Placeholder {
            role: PlaceholderRole::Title,
            block: block(
                BlockKind::Paragraph(paragraph("Slide Title")),
                Some(Rect::new(40.0, 30.0, 600.0, 60.0)),
            ),
        };
        let body_shape = block(
            BlockKind::Paragraph(paragraph("Body bullet")),
            Some(Rect::new(40.0, 120.0, 600.0, 300.0)),
        );
        let slide = Slide {
            geometry: PageGeometry {
                width: 720.0,
                height: 540.0,
                ..PageGeometry::default()
            },
            shapes: vec![body_shape],
            placeholders: vec![title],
            notes: None,
            background: None,
            ..Default::default()
        };
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![block(
                        BlockKind::Slide(SlideBlock {
                            slides: vec![slide],
                        }),
                        None,
                    )],
                    absolute: true,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let pages: Vec<ConvPage> = (&doc).into();
        assert_eq!(pages.len(), 1, "one slide ⇒ one ConvPage");
        assert_eq!((pages[0].width, pages[0].height), (720.0, 540.0));
        let texts = &pages[0].texts;
        assert!(texts.iter().any(|t| t.text == "Slide Title"));
        assert!(texts.iter().any(|t| t.text == "Body bullet"));
    }

    #[test]
    fn sheet_block_with_trailing_flow_blocks_emits_extra_flow_page() {
        // A page carrying BOTH a Sheet and a plain paragraph: the sheet expands to
        // its own page, and the leftover paragraph is not dropped — it lands on an
        // appended flow page (the `handled_special` + `rest` branch).
        use crate::model::{SheetBlock, SheetRow};
        let sheet = Sheet {
            name: "S".into(),
            rows: vec![SheetRow {
                cells: vec![crate::model::SheetCell {
                    value: CellValue::Text("cell".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            merges: Vec::new(),
            col_widths: vec![80.0],
            ..Default::default()
        };
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![
                        block(
                            BlockKind::Sheet(SheetBlock {
                                sheets: vec![sheet],
                            }),
                            None,
                        ),
                        block(BlockKind::Paragraph(paragraph("leftover")), None),
                    ],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let pages: Vec<ConvPage> = (&doc).into();
        assert_eq!(pages.len(), 2, "sheet page + appended flow page");
        let all: String = pages
            .iter()
            .flat_map(|p| p.texts.iter())
            .map(|t| t.text.as_str())
            .collect();
        assert!(all.contains("cell"), "sheet content present");
        assert!(all.contains("leftover"), "trailing flow block not dropped");
    }

    // ── flow layout: lists, tables, code, rules, pagination, styles ────────────

    fn styled_para(text: &str, cs: CharStyle, ph: crate::model::ParagraphStyle) -> Paragraph {
        Paragraph {
            runs: vec![Inline::Run(InlineRun {
                text: text.to_string(),
                style: cs,
                source_index: None,
                width_pt: None,
            })],
            style: ph,
            style_ref: None,
        }
    }

    #[test]
    fn flow_list_handles_multi_block_items_and_empty_items() {
        // Item 0: a paragraph (prefixed) PLUS a trailing paragraph flowed under it.
        // Item 1: leads with a non-paragraph (a nested list) → the `_ =>` arm.
        // Item 2: empty → still emits the bare marker (the else branch).
        let nested = List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: false,
            marker: ListMarker::Bullet('-'),
            items: vec![ListItem {
                blocks: vec![block(BlockKind::Paragraph(paragraph("nested")), None)],
                level: 0,
                label: None,
            }],
            start: 1,
        };
        let list = List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: true,
            marker: ListMarker::Decimal,
            items: vec![
                ListItem {
                    blocks: vec![
                        block(BlockKind::Paragraph(paragraph("primary")), None),
                        block(BlockKind::Paragraph(paragraph("continued")), None),
                    ],
                    level: 0,
                    label: None,
                },
                ListItem {
                    blocks: vec![block(BlockKind::List(nested), None)],
                    level: 0,
                    label: None,
                },
                ListItem {
                    blocks: vec![], // empty item
                    level: 0,
                    label: None,
                },
            ],
            start: 1,
        };
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::List(list), None)).into();
        let texts: Vec<&str> = pages[0].texts.iter().map(|t| t.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("primary")));
        assert!(texts.contains(&"continued"));
        assert!(texts.iter().any(|t| t.contains("nested")));
        // The empty third item still emits its "3." marker (trimmed).
        assert!(texts.iter().any(|t| t.starts_with("3.")));
    }

    #[test]
    fn flow_table_lays_rows_with_advance_and_skips_empty_cells() {
        let cell = |s: &str| crate::model::Cell {
            blocks: if s.is_empty() {
                vec![]
            } else {
                vec![block(BlockKind::Paragraph(paragraph(s)), None)]
            },
            ..crate::model::Cell::default()
        };
        let table = Table {
            rows: vec![
                crate::model::Row {
                    cells: vec![cell("A"), cell("")], // one empty cell
                    height: None,
                    is_header: false,
                },
                crate::model::Row {
                    cells: vec![cell("B"), cell("C")],
                    height: Some(40.0), // explicit row height path
                    is_header: false,
                },
            ],
            col_widths: vec![60.0, 60.0],
            border: Default::default(),
        };
        let pages: Vec<ConvPage> = (&doc_with(BlockKind::Table(table), None)).into();
        let texts = &pages[0].texts;
        for want in ["A", "B", "C"] {
            assert!(texts.iter().any(|t| t.text == want), "cell {want} present");
        }
        // No empty-string text leaked from the empty cell.
        assert!(!texts.iter().any(|t| t.text.is_empty()));
        let a = texts.iter().find(|t| t.text == "A").unwrap();
        let b = texts.iter().find(|t| t.text == "B").unwrap();
        assert!(b.y > a.y, "row 2 below row 1");
    }

    #[test]
    fn flow_code_and_rule_emit_lines_and_a_stroke() {
        let code = crate::model::CodeBlock {
            lang: None,
            code: "fn x() {}\n  body".into(),
        };
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks: vec![
                        block(BlockKind::CodeBlock(code), None),
                        block(BlockKind::HorizontalRule, None),
                    ],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let pages: Vec<ConvPage> = (&doc).into();
        let texts: Vec<&str> = pages[0].texts.iter().map(|t| t.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("fn x")));
        assert!(texts.iter().any(|t| t.contains("body")));
        // The rule emits a stroke shape in the flow.
        assert!(!pages[0].shapes.is_empty(), "flow rule produced a stroke");
    }

    #[test]
    fn flow_paginates_when_the_column_overflows() {
        // Many tall lines must spill onto a second page (the ensure_room path).
        let blocks: Vec<Block> = (0..120)
            .map(|i| block(BlockKind::Paragraph(paragraph(&format!("line {i}"))), None))
            .collect();
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry::a4(),
                pages: vec![Page {
                    blocks,
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let pages: Vec<ConvPage> = (&doc).into();
        assert!(pages.len() >= 2, "120 lines overflow onto extra pages");
    }

    #[test]
    fn flow_paragraph_honours_spacing_indent_and_line_heights() {
        use crate::model::{LineHeight as LH, ParagraphStyle};
        let mk = |lh: LH| {
            let ps = ParagraphStyle {
                line_height: lh,
                space_before_pt: 6.0,
                space_after_pt: 4.0,
                indent_left_pt: 24.0,
                ..ParagraphStyle::default()
            };
            let cs = CharStyle {
                size_pt: 12.0,
                generic: Generic::Serif,
                bold: true,
                italic: true,
                color: Some([0.1, 0.2, 0.3]),
                background: Some([0.9, 0.9, 0.0]),
                ..CharStyle::default()
            };
            styled_para("styled", cs, ps)
        };
        for lh in [LH::Normal, LH::Multiple(1.5), LH::Points(20.0)] {
            let doc = Document {
                sections: vec![Section {
                    geometry: PageGeometry::a4(),
                    pages: vec![Page {
                        blocks: vec![block(BlockKind::Paragraph(mk(lh)), None)],
                        absolute: false,
                    }],
                    ..Section::default()
                }],
                ..Document::default()
            };
            let pages: Vec<ConvPage> = (&doc).into();
            let t = pages[0]
                .texts
                .iter()
                .find(|t| t.text == "styled")
                .expect("styled run present");
            // The left indent (24pt) is applied on top of the section's margin.
            assert!(t.x > PageGeometry::a4().margins.left, "indent applied");
            assert!(t.style.bold && t.style.italic, "bold+italic carried");
            assert_eq!(t.style.color, Some([0.1, 0.2, 0.3]));
            assert_eq!(t.style.background, Some([0.9, 0.9, 0.0]));
        }
    }

    #[test]
    fn text_style_falls_back_to_generic_family_names() {
        // Empty family + each generic class resolves to the standard font name.
        let mk = |g: Generic| {
            text_style(&CharStyle {
                family: String::new(),
                generic: g,
                ..CharStyle::default()
            })
            .family
        };
        assert_eq!(mk(Generic::Serif), "Times New Roman");
        assert_eq!(mk(Generic::Mono), "Courier New");
        assert_eq!(mk(Generic::Sans), "Helvetica");
        // A non-empty family is preserved verbatim.
        assert_eq!(
            text_style(&CharStyle {
                family: "Garamond".into(),
                ..CharStyle::default()
            })
            .family,
            "Garamond"
        );
    }

    #[test]
    fn paragraph_text_collects_links_breaks_and_skips_images() {
        // A paragraph mixing a run, a line break, an image (ignored), and a link
        // whose children carry text → all text concatenated, image contributes
        // nothing, the break becomes a space.
        let para = Paragraph {
            runs: vec![
                run("Hello"),
                Inline::LineBreak,
                Inline::Image(ImageRef {
                    resource: 1,
                    alt: None,
                    ..Default::default()
                }),
                Inline::Link {
                    href: crate::model::LinkTarget::Url("http://x".into()),
                    children: vec![run("World")],
                },
            ],
            ..Paragraph::default()
        };
        assert_eq!(paragraph_text(&para), "Hello World");
        // paragraph_char_style recurses into the link to find the first style.
        let only_link = Paragraph {
            runs: vec![Inline::Link {
                href: crate::model::LinkTarget::Url("http://y".into()),
                children: vec![run("inner")],
            }],
            ..Paragraph::default()
        };
        // The first styled run inside the link is found (size 12 from `run`).
        assert_eq!(paragraph_char_style(&only_link).size_pt, 12.0);
        // A paragraph with no styled run falls back to default.
        let empty = Paragraph::default();
        assert_eq!(paragraph_char_style(&empty), CharStyle::default());
    }
}
