//! HTML export — standalone, self-contained, zero-dependency.
//!
//! Each page becomes a sized `<div>`; text runs are absolutely-positioned
//! `<span>`s carrying the recovered font/weight/style/colour, images are
//! inlined as `data:` URIs, and shapes keep their vector geometry as inline
//! `<svg>`. Real, selectable content — not a page raster.

use super::base64;

fn esc(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

fn n(value: f64) -> String {
    crate::content::num(value)
}

// ───────────────────────────── model → semantic HTML ─────────────────────────────

use crate::content::vector::PathSeg;
use crate::model::CellValue;
use crate::model::{
    Align, Block, BlockKind, Cell, CellVAlign, CharStyle, CodeBlock, Document, ImageRef, Inline,
    LinkTarget, List, ListMarker, Paragraph, Shape, Sheet, SheetBlock, Slide, SlideBlock, Table,
    VAlign,
};

/// Convert a unified [`Document`] to **semantic, reflowable** HTML: headings
/// become `<h1>`..`<h6>`, paragraphs `<p>`, lists `<ul>`/`<ol>` with `<li>`,
/// tables real `<table>`/`<tr>`/`<td>` (with `colspan`/`rowspan`), inline runs
/// styled `<span>`s, links `<a href>`, and images `<img>` data-URIs. Frameless
/// documents reflow; pages containing absolute frames keep their own geometry,
/// page breaks, positioned content and full-page image backdrops.
pub fn html_from_model(doc: &Document) -> String {
    let mut html = String::from("<!DOCTYPE html><html><head><meta charset=\"utf-8\">");
    if let Some(lang) = &doc.meta.lang {
        // Re-open the <html> tag with the language; simplest is to inject it.
        html = html.replace("<html>", &format!("<html lang=\"{}\">", attr_esc(lang)));
    }
    if let Some(title) = &doc.meta.title {
        let mut t = String::new();
        esc(title, &mut t);
        html.push_str(&format!("<title>{t}</title>"));
    }
    let positioned = model_has_positioned_pages(doc);
    let body_style = if positioned {
        "body{font-family:sans-serif;max-width:none;margin:0;padding:0}"
    } else {
        "body{font-family:sans-serif;max-width:50em;margin:2em auto;padding:0 1em}"
    };
    html.push_str("<style>");
    html.push_str(body_style);
    html.push_str(
        "table{border-collapse:collapse}td,th{border:1px solid #ccc;padding:.25em .5em}\
img{max-width:100%}\
pre{font-family:monospace;background:#f2f2f2;border:1px solid #ccc;padding:.5em;white-space:pre;overflow:auto}\
blockquote{margin:0 0 0 1em;padding-left:.75em;border-left:3px solid #ccc;color:#555}\
hr{border:0;border-top:1px solid #999}\
sup.cmt-ref{font-size:.7em;line-height:0}\
aside.comments{margin-top:2em;border-top:1px solid #999;font-size:.9em;color:#333}\
aside.comments h2{font-size:1em}\
aside.comments .cmt-meta{color:#777;font-size:.85em}\
sup.fn-ref{font-size:.7em;line-height:0}\
aside.footnotes{margin-top:2em;border-top:1px solid #999;font-size:.9em;color:#333}\
aside.footnotes h2{font-size:1em}</style></head><body>",
    );
    for section in &doc.sections {
        if positioned {
            for page in &section.pages {
                html_positioned_page(page, section, doc, &mut html);
            }
            continue;
        }
        if let Some(header) = &section.header {
            html.push_str("<header>");
            html_blocks(header, doc, &mut html);
            html.push_str("</header>");
        }
        // Multi-column body: when the section geometry declares more than one
        // text column, wrap the flow in a `column-count`/`column-gap` container.
        // The HTML engine lays multi-column blocks out natively (equal-width
        // columns), so the body text really flows into columns rather than one
        // wide measure. Header/footer stay single-column.
        let multicol = section.geometry.column_count > 1;
        if multicol {
            html.push_str(&multicol_open(&section.geometry));
        }
        for page in &section.pages {
            html_blocks(&page.blocks, doc, &mut html);
        }
        if multicol {
            html.push_str("</div>");
        }
        if let Some(footer) = &section.footer {
            html.push_str("<footer>");
            html_blocks(footer, doc, &mut html);
            html.push_str("</footer>");
        }
    }
    html_footnotes(doc, &mut html);
    html_comments(doc, &mut html);
    html.push_str("</body></html>");
    html
}

pub(crate) fn model_has_positioned_pages(doc: &Document) -> bool {
    doc.sections.iter().any(|section| {
        section.pages.iter().any(|page| {
            page.absolute
                || (!page.blocks.is_empty()
                    && page.blocks.iter().all(|block| {
                        block.frame.is_some()
                            && !matches!(block.kind, BlockKind::Sheet(_) | BlockKind::Slide(_))
                    }))
        })
    })
}

fn html_positioned_page(
    page: &crate::model::Page,
    section: &crate::model::Section,
    doc: &Document,
    out: &mut String,
) {
    let geometry = &section.geometry;
    let width = geometry.width.max(1.0);
    let height = geometry.height.max(1.0);
    out.push_str(&format!(
        "<section style=\"position:relative;overflow:hidden;width:{}pt;height:{}pt;page-break-after:always\">",
        n(width),
        n(height),
    ));
    let is_backdrop = |block: &&Block| {
        let covers_page = block
            .frame
            .is_some_and(|frame| frame.w >= width * 0.9 && frame.h >= height * 0.9);
        covers_page
            && match &block.kind {
                BlockKind::Image(_) => true,
                BlockKind::Shape(shape) => {
                    shape.stroke.is_none()
                        && (shape.fill.is_some() || shape.fill_gradient.is_some())
                }
                _ => false,
            }
    };
    // When EVERY framed block carries a paint-order key (PDF reconstruction),
    // the keys ARE the page's z-order: emit in a stable `paint_order` sort and
    // skip the backdrop partition entirely. Forcing full-bleed images/fills to
    // the back would resurrect text layers the source painted OVER (an old
    // text layer re-appears as a visible duplicate of the final one). Without
    // a complete key set the keys can't order the page — keep the legacy
    // backdrop-first partition.
    let framed_all_keyed = !page.blocks.is_empty()
        && page
            .blocks
            .iter()
            .filter(|block| block.frame.is_some())
            .all(|block| block.paint_order.is_some());
    if framed_all_keyed {
        let mut keyed: Vec<&Block> = page
            .blocks
            .iter()
            .filter(|block| block.frame.is_some())
            .collect();
        // Stable: equal keys (defensive — indices are unique in practice) keep
        // the reading order.
        keyed.sort_by_key(|block| block.paint_order.unwrap_or(u32::MAX));
        for block in keyed {
            html_positioned_block(block, doc, out);
        }
    } else {
        for block in page
            .blocks
            .iter()
            .filter(|block| is_backdrop(block))
            .chain(page.blocks.iter().filter(|block| !is_backdrop(block)))
        {
            if block.frame.is_some() {
                html_positioned_block(block, doc, out);
            }
        }
    }
    let margins = &geometry.margins;
    let flow_width = (width - margins.left - margins.right).max(1.0);
    let flow_height = (height - margins.top - margins.bottom).max(1.0);
    if let Some(header) = &section.header {
        out.push_str(&format!(
            "<header style=\"position:absolute;left:{}pt;top:0;width:{}pt\">",
            n(margins.left),
            n(flow_width),
        ));
        html_blocks(header, doc, out);
        out.push_str("</header>");
    }
    let flowed: Vec<&Block> = page
        .blocks
        .iter()
        .filter(|block| block.frame.is_none())
        .collect();
    if !flowed.is_empty() {
        let columns = if geometry.column_count > 1 {
            format!(
                ";column-count:{};column-gap:{}pt",
                geometry.column_count,
                n(geometry.column_gap_pt.unwrap_or(36.0).max(0.0))
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "<div style=\"position:absolute;left:{}pt;top:{}pt;width:{}pt;height:{}pt{}\">",
            n(margins.left),
            n(margins.top),
            n(flow_width),
            n(flow_height),
            columns,
        ));
        for block in flowed {
            html_block(block, doc, out);
        }
        out.push_str("</div>");
    }
    if let Some(footer) = &section.footer {
        out.push_str(&format!(
            "<footer style=\"position:absolute;left:{}pt;top:{}pt;width:{}pt\">",
            n(margins.left),
            n(height - margins.bottom),
            n(flow_width),
        ));
        html_blocks(footer, doc, out);
        out.push_str("</footer>");
    }
    out.push_str("</section>");
}

/// Open the multi-column flow container for a section whose [`PageGeometry`]
/// declares more than one text column. Emits `column-count` (the column count —
/// the number of explicit [`column_widths_pt`] when given, else
/// [`column_count`]) and `column-gap` (the gutter, [`column_gap_pt`], default
/// 36pt / Word's 720 twips). The engine renders equal-width columns, so a
/// non-uniform `column_widths_pt` is approximated by the column count; the
/// caller closes the `</div>`.
///
/// [`PageGeometry`]: crate::model::PageGeometry
/// [`column_widths_pt`]: crate::model::PageGeometry::column_widths_pt
/// [`column_count`]: crate::model::PageGeometry::column_count
/// [`column_gap_pt`]: crate::model::PageGeometry::column_gap_pt
fn multicol_open(geom: &crate::model::PageGeometry) -> String {
    let count = geom
        .column_widths_pt
        .as_ref()
        .map(|w| w.len())
        .filter(|&n| n > 1)
        .unwrap_or(geom.column_count as usize)
        .max(2);
    let gap = geom.column_gap_pt.unwrap_or(36.0).max(0.0);
    format!(
        "<div style=\"column-count:{count};column-gap:{}pt\">",
        n(gap)
    )
}

/// Append the document's foot-/endnotes as a bottom `<aside>`: each note's
/// block content renders under an anchor (`id="fnt-<id>"`) that the inline
/// [`Inline::FootnoteRef`] markers link to, with a back-link to the in-flow
/// call marker. Emits nothing when the document has no notes.
fn html_footnotes(doc: &Document, out: &mut String) {
    if doc.footnotes.is_empty() {
        return;
    }
    out.push_str("<aside class=\"footnotes\"><h2>Notes</h2><ol>");
    for f in &doc.footnotes {
        let anchor = footnote_anchor(&f.id);
        out.push_str(&format!("<li id=\"{anchor}\">"));
        html_blocks(&f.blocks, doc, out);
        // Back-link to the in-flow call marker, when one exists.
        out.push_str(&format!(" <a href=\"#{anchor}-ref\">\u{21a9}</a>"));
        out.push_str("</li>");
    }
    out.push_str("</ol></aside>");
}

/// The HTML element id for a footnote: `fnt-<id>` with the id attribute-escaped.
/// Used by both the inline call marker and the notes section so they link up.
fn footnote_anchor(id: &str) -> String {
    format!("fnt-{}", attr_esc(id))
}

/// The 1-based display ordinal of the footnote with `id` (its position in
/// `doc.footnotes`), or `None` if no note carries that id.
fn footnote_number(doc: &Document, id: &str) -> Option<usize> {
    doc.footnotes.iter().position(|f| f.id == id).map(|p| p + 1)
}

/// Append the document's review comments as an endnote-style `<aside>`: each
/// comment lists its author/date and body text under an anchor (`id="cmt-<id>"`)
/// that the inline [`Inline::CommentRef`] markers link to. Emits nothing when the
/// document has no comments.
fn html_comments(doc: &Document, out: &mut String) {
    if doc.comments.is_empty() {
        return;
    }
    out.push_str("<aside class=\"comments\"><h2>Comments</h2><ol>");
    for c in &doc.comments {
        let anchor = comment_anchor(&c.id);
        out.push_str(&format!("<li id=\"{anchor}\">"));
        // Author / date line (omit each part when blank).
        let author = c.author.trim();
        let date = c.date.trim();
        if !author.is_empty() || !date.is_empty() {
            out.push_str("<span class=\"cmt-meta\">");
            if !author.is_empty() {
                esc(author, out);
            }
            if !author.is_empty() && !date.is_empty() {
                out.push_str(" — ");
            }
            if !date.is_empty() {
                esc(date, out);
            }
            out.push_str("</span> ");
        }
        esc(&c.text, out);
        // Back-link to the in-flow marker, when one exists.
        out.push_str(&format!(" <a href=\"#{anchor}-ref\">\u{21a9}</a>"));
        out.push_str("</li>");
    }
    out.push_str("</ol></aside>");
}

/// The HTML element id for a comment: `cmt-<id>` with the id attribute-escaped.
/// Used by both the inline marker and the comments section so they link up.
fn comment_anchor(id: &str) -> String {
    format!("cmt-{}", attr_esc(id))
}

/// The 1-based display number of the comment with `id` (its position in
/// `doc.comments`), or `None` if no comment carries that id.
fn comment_number(doc: &Document, id: &str) -> Option<usize> {
    doc.comments.iter().position(|c| c.id == id).map(|p| p + 1)
}

/// Escape a string for use inside a double-quoted HTML attribute.
fn attr_esc(s: &str) -> String {
    let mut out = String::new();
    esc(s, &mut out);
    out
}

fn html_blocks(blocks: &[Block], doc: &Document, out: &mut String) {
    for b in blocks {
        html_block(b, doc, out);
    }
}

fn html_block(block: &Block, doc: &Document, out: &mut String) {
    match &block.kind {
        BlockKind::Paragraph(p) => {
            out.push_str(&format!("<p{}>", para_style_attr(p)));
            html_inlines(&p.runs, doc, out);
            out.push_str("</p>");
        }
        BlockKind::Heading(h) => {
            let lvl = h.level.clamp(1, 6);
            out.push_str(&format!("<h{lvl}{}>", para_style_attr(&h.para)));
            html_inlines(&h.para.runs, doc, out);
            out.push_str(&format!("</h{lvl}>"));
        }
        BlockKind::List(list) => html_list(list, doc, out),
        BlockKind::Table(table) => html_table(table, doc, out),
        BlockKind::Image(img) => html_image(img, doc, out),
        BlockKind::Shape(shape) => html_shape(shape, out),
        BlockKind::TextBox(tb) => {
            out.push_str("<div>");
            html_blocks(&tb.blocks, doc, out);
            out.push_str("</div>");
        }
        BlockKind::CodeBlock(cb) => html_code(cb, out),
        BlockKind::Blockquote(bq) => {
            out.push_str("<blockquote>");
            html_blocks(&bq.blocks, doc, out);
            out.push_str("</blockquote>");
        }
        BlockKind::HorizontalRule => out.push_str("<hr/>"),
        BlockKind::Sheet(sb) => html_sheet(sb, out),
        BlockKind::Slide(sb) => html_slides(sb, doc, out),
    }
}

/// A code block → `<pre><code>` (preformatted, monospaced via the document
/// stylesheet), with an optional `language-*` class from the fence info-string.
fn html_code(cb: &CodeBlock, out: &mut String) {
    let class = match &cb.lang {
        Some(l) if !l.trim().is_empty() => format!(" class=\"language-{}\"", attr_esc(l.trim())),
        _ => String::new(),
    };
    out.push_str(&format!("<pre><code{class}>"));
    esc(&cb.code, out);
    out.push_str("</code></pre>");
}

/// A `style="…"` attribute for a paragraph's alignment (only when not the
/// default left), else empty.
fn para_style_attr(p: &Paragraph) -> String {
    let mut css = String::new();
    match p.style.align {
        Align::Left => {}
        Align::Center => css.push_str("text-align:center;"),
        Align::Right => css.push_str("text-align:right;"),
        Align::Justify => css.push_str("text-align:justify;"),
    }
    if let Some([r, g, b]) = p.style.background {
        css.push_str(&format!(
            "background-color:rgb({},{},{});",
            (r * 255.0).round() as u8,
            (g * 255.0).round() as u8,
            (b * 255.0).round() as u8
        ));
    }
    if let crate::model::LineHeight::Multiple(m) = p.style.line_height {
        css.push_str(&format!("line-height:{:.2};", m));
    } else if let crate::model::LineHeight::Points(pt) = p.style.line_height {
        css.push_str(&format!("line-height:{:.1}pt;", pt));
    }
    if p.style.indent_left_pt > 0.0 {
        css.push_str(&format!("margin-left:{:.1}pt;", p.style.indent_left_pt));
    }
    if p.style.indent_right_pt > 0.0 {
        css.push_str(&format!("margin-right:{:.1}pt;", p.style.indent_right_pt));
    }
    if p.style.space_before_pt > 0.0 {
        css.push_str(&format!("margin-top:{:.1}pt;", p.style.space_before_pt));
    }
    if p.style.space_after_pt > 0.0 {
        css.push_str(&format!("margin-bottom:{:.1}pt;", p.style.space_after_pt));
    }
    if css.is_empty() {
        String::new()
    } else {
        format!(" style=\"{}\"", css.trim_end_matches(';'))
    }
}

fn html_inlines(runs: &[Inline], doc: &Document, out: &mut String) {
    for r in runs {
        match r {
            Inline::Run(run) => {
                if run.text.is_empty() {
                    continue;
                }
                // A whitespace-only run carrying its physical gap's width
                // (the void between two chips of a tag row) renders as an
                // empty inline-block span of exactly that width — never a
                // textual space. Ordinary spaces fall through unchanged.
                if let Some(w) = run.width_pt {
                    if run.text.trim().is_empty() {
                        out.push_str(&format!(
                            r#"<span style="display:inline-block;width:{}pt"></span>"#,
                            n(w)
                        ));
                        continue;
                    }
                }
                let style = char_style_css(&run.style);
                if style.is_empty() {
                    esc(&run.text, out);
                } else {
                    out.push_str(&format!("<span style=\"{style}\">"));
                    esc(&run.text, out);
                    out.push_str("</span>");
                }
            }
            Inline::LineBreak => out.push_str("<br/>"),
            Inline::Image(img) => html_image_inline(img, doc, out),
            Inline::Link { href, children } => {
                let target = match href {
                    LinkTarget::Url(u) => attr_esc(u),
                    LinkTarget::Page(p) => format!("#page{p}"),
                    // A named in-document anchor: the HTML fragment form.
                    LinkTarget::Anchor(a) => format!("#{}", attr_esc(a)),
                    // A raw action summary (GoToR/Named/Launch…): HTML has no
                    // equivalent target — render the children un-linked.
                    LinkTarget::Other(_) => {
                        html_inlines(children, doc, out);
                        continue;
                    }
                };
                out.push_str(&format!("<a href=\"{target}\">"));
                html_inlines(children, doc, out);
                out.push_str("</a>");
            }
            // A review-comment anchor → a small superscript reference marker
            // linking to its body in the trailing comments section. The marker
            // number is the comment's 1-based position in `doc.comments`; an
            // anchor whose id matches no comment (degenerate input) emits nothing.
            Inline::CommentRef { id } => {
                if let Some(n) = comment_number(doc, id) {
                    let anchor = comment_anchor(id);
                    out.push_str(&format!(
                        "<sup class=\"cmt-ref\" id=\"{anchor}-ref\"><a href=\"#{anchor}\">[{n}]</a></sup>"
                    ));
                }
            }
            // A foot-/endnote anchor → the synthesized superscript call marker
            // (the note's 1-based ordinal in `doc.footnotes`) linking to the
            // note body in the bottom notes section. A dangling id (degenerate
            // input) emits nothing, mirroring `CommentRef`.
            Inline::FootnoteRef { id } => {
                if let Some(n) = footnote_number(doc, id) {
                    let anchor = footnote_anchor(id);
                    out.push_str(&format!(
                        "<sup class=\"fn-ref\" id=\"{anchor}-ref\"><a href=\"#{anchor}\">{n}</a></sup>"
                    ));
                }
            }
        }
    }
}

/// Inline CSS for a [`CharStyle`] (font/size/weight/style/decoration/colour).
fn char_style_css(style: &CharStyle) -> String {
    let mut css = String::new();
    if !style.family.is_empty() {
        css.push_str(&format!(
            "font-family:'{}',{}",
            attr_esc(&style.family),
            style.generic.css()
        ));
    }
    if style.size_pt > 0.0 {
        css.push_str(&format!(";font-size:{}pt", n(style.size_pt)));
    }
    if let Some(weight) = style.font_weight {
        css.push_str(&format!(";font-weight:{}", weight.clamp(1, 1000)));
    } else if style.bold {
        css.push_str(";font-weight:bold");
    } else {
        // Do not let a regular run inherit a parent heading's bold weight:
        // that would select a different provided subset with other metrics.
        css.push_str(";font-weight:400");
    }
    if style.italic {
        css.push_str(";font-style:italic");
    }
    let mut decos = Vec::new();
    if style.underline {
        decos.push("underline");
    }
    if style.strike {
        decos.push("line-through");
    }
    if !decos.is_empty() {
        css.push_str(&format!(";text-decoration:{}", decos.join(" ")));
    }
    if let Some([r, g, b]) = style.color {
        if r > 0.02 || g > 0.02 || b > 0.02 {
            let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
            css.push_str(&format!(";color:#{:02X}{:02X}{:02X}", q(r), q(g), q(b)));
        }
    }
    // Run highlight / background (`w:highlight`/`w:shd`/`fo:background-color`):
    // emit `background-color` so the HTML→PDF engine paints a filled rectangle
    // behind the run. Any colour is honoured (a dark highlight is legitimate),
    // unlike the near-black guard on the text colour above. `None` ⇒ nothing.
    if let Some([r, g, b]) = style.background {
        let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
        css.push_str(&format!(
            ";background-color:#{:02X}{:02X}{:02X}",
            q(r),
            q(g),
            q(b)
        ));
    }
    if let Some(shift) = style
        .baseline_shift_pt
        .filter(|v| v.is_finite() && *v != 0.0)
    {
        css.push_str(&format!(";vertical-align:{}pt", n(shift)));
    } else {
        match style.vertical_align {
            VAlign::Super => css.push_str(";vertical-align:super"),
            VAlign::Sub => css.push_str(";vertical-align:sub"),
            VAlign::Baseline => {}
        }
    }
    if style.letter_spacing_pt != 0.0 {
        css.push_str(&format!(";letter-spacing:{}pt", n(style.letter_spacing_pt)));
    }
    // Display transforms: `caps` renders through `text-transform:uppercase`
    // (the run text keeps its original casing — the internal HTML→PDF engine
    // applies the transform natively); `small_caps` emits the standard
    // `font-variant` (honoured by browsers; a no-op for the internal engine,
    // which keeps the original text — never a fake uppercase).
    if style.caps {
        css.push_str(";text-transform:uppercase");
    }
    if style.small_caps {
        css.push_str(";font-variant:small-caps");
    }
    css.trim_start_matches(';').to_string()
}

fn html_list(list: &List, doc: &Document, out: &mut String) {
    let tag = if list.ordered { "ol" } else { "ul" };
    let type_attr = if list.ordered {
        match list.marker {
            ListMarker::LowerAlpha => " type=\"a\"",
            ListMarker::UpperAlpha => " type=\"A\"",
            ListMarker::LowerRoman => " type=\"i\"",
            ListMarker::UpperRoman => " type=\"I\"",
            _ => "",
        }
    } else {
        ""
    };
    let start_attr = if list.ordered && list.start > 1 {
        format!(" start=\"{}\"", list.start)
    } else {
        String::new()
    };
    out.push_str(&format!("<{tag}{type_attr}{start_attr}>"));
    // Item nesting levels become nested <ul>/<ol> inside the parent's <li>
    // (the HTML content model), so a level-1 item round-trips as a real
    // sub-list instead of flattening to its parent's depth.
    html_list_items(&list.items, 0, tag, type_attr, doc, out);
    out.push_str(&format!("</{tag}>"));
}

/// Emit the `<li>`s of `items` expected at nesting `level`; a following run of
/// deeper items becomes a nested list *inside* the preceding `<li>` (or inside
/// an empty `<li>` when the run has no parent item — a list that jumps
/// straight to a deeper level).
fn html_list_items(
    items: &[crate::model::ListItem],
    level: u8,
    tag: &str,
    type_attr: &str,
    doc: &Document,
    out: &mut String,
) {
    let mut i = 0;
    while i < items.len() {
        // A run of deeper items with no opening item at this level nests inside
        // a bare <li> (a list that jumps straight to a deeper level stays valid).
        let own = items[i].level <= level;
        out.push_str("<li>");
        if own {
            html_blocks(&items[i].blocks, doc, out);
        }
        let run_start = if own { i + 1 } else { i };
        let mut j = run_start;
        while j < items.len() && items[j].level > level {
            j += 1;
        }
        if j > run_start {
            out.push_str(&format!("<{tag}{type_attr}>"));
            html_list_items(&items[run_start..j], level + 1, tag, type_attr, doc, out);
            out.push_str(&format!("</{tag}>"));
        }
        out.push_str("</li>");
        i = j.max(i + 1);
    }
}

fn html_table(table: &Table, doc: &Document, out: &mut String) {
    out.push_str("<table>");
    if !table.col_widths.is_empty() {
        out.push_str("<colgroup>");
        for w in &table.col_widths {
            if *w > 0.0 {
                out.push_str(&format!("<col style=\"width:{}pt\"/>", n(*w)));
            } else {
                out.push_str("<col/>");
            }
        }
        out.push_str("</colgroup>");
    }
    // Leading contiguous header rows go in a `<thead>` (with `<th>` cells); the
    // remaining body rows go in a `<tbody>` (with `<td>` cells). A table with no
    // header row emits a single `<tbody>` — bit-compatible cell markup as before,
    // just wrapped. ODF/HTML round-trips this as a header-row group.
    let head = table.rows.iter().take_while(|r| r.is_header).count();
    if head > 0 {
        out.push_str("<thead>");
        for row in &table.rows[..head] {
            out.push_str("<tr>");
            for cell in &row.cells {
                html_cell(cell, true, doc, out);
            }
            out.push_str("</tr>");
        }
        out.push_str("</thead>");
    }
    out.push_str("<tbody>");
    for row in &table.rows[head..] {
        out.push_str("<tr>");
        for cell in &row.cells {
            // A header row past the leading block (rare) still emits `<th>` cells.
            html_cell(cell, row.is_header, doc, out);
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody>");
    out.push_str("</table>");
}

fn html_cell(cell: &Cell, header: bool, doc: &Document, out: &mut String) {
    let mut attrs = String::new();
    if cell.col_span > 1 {
        attrs.push_str(&format!(" colspan=\"{}\"", cell.col_span));
    }
    if cell.row_span > 1 {
        attrs.push_str(&format!(" rowspan=\"{}\"", cell.row_span));
    }
    // Accumulate inline-style declarations (shading, vertical alignment) into one
    // `style` attribute; the HTML layout engine honours `vertical-align` on cells.
    let mut style = String::new();
    if let Some([r, g, b]) = cell.shading {
        let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
        style.push_str(&format!(
            "background-color:#{:02X}{:02X}{:02X};",
            q(r),
            q(g),
            q(b)
        ));
    }
    if let Some(va) = cell.vertical_align {
        let v = match va {
            CellVAlign::Top => "top",
            CellVAlign::Middle => "middle",
            CellVAlign::Bottom => "bottom",
        };
        style.push_str(&format!("vertical-align:{v};"));
    }
    if !style.is_empty() {
        attrs.push_str(&format!(" style=\"{style}\""));
    }
    let tag = if header { "th" } else { "td" };
    out.push_str(&format!("<{tag}{attrs}>"));
    html_blocks(&cell.blocks, doc, out);
    out.push_str(&format!("</{tag}>"));
}

fn html_image(img: &ImageRef, doc: &Document, out: &mut String) {
    out.push_str("<p>");
    html_image_inline(img, doc, out);
    out.push_str("</p>");
}

fn html_image_inline(img: &ImageRef, doc: &Document, out: &mut String) {
    let Some(res) = doc.resources.images.get(&img.resource) else {
        return;
    };
    let alt = attr_esc(img.alt.as_deref().unwrap_or(""));

    // A source-rectangle crop (`ImageRef::crop`, DrawingML `a:srcRect`) is baked
    // into the emitted pixels: decode → keep only the visible sub-rectangle →
    // re-encode PNG. CSS can't express an arbitrary sub-rect crop this HTML
    // engine will actually realise — it honours neither negative-margin/absolute
    // offsets on `<img>` nor overflow-clipping of an oversized image, and there
    // is no SVG `<image>` element to viewBox-crop through — so cropping the
    // bitmap is the faithful, renderer-agnostic way to make "only the cropped
    // region shows" (a browser consuming this same HTML export shows it too).
    // Degenerate crops or undecodable bytes fall through to the whole image.
    if let Some(crop) = img.crop {
        if let Some((png, cw_px, ch_px)) = crop_image_bytes(&res.bytes, &res.format, crop) {
            // Display at the authored (cropped) footprint when the extent is
            // known; otherwise the cropped pixel size at 1px→1pt. The engine
            // reads `<img>` width/height as points.
            let (dw, dh) = img.size_pt.unwrap_or((f64::from(cw_px), f64::from(ch_px)));
            out.push_str(&format!(
                "<img alt=\"{alt}\" width=\"{}\" height=\"{}\" src=\"data:image/png;base64,{}\"/>",
                n(dw),
                n(dh),
                base64(&png)
            ));
            return;
        }
    }

    let mime = match res.format.as_str() {
        "jpeg" | "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/png",
    };
    let dimensions = img
        .size_pt
        .map(|(width, height)| format!(" width=\"{}\" height=\"{}\"", n(width), n(height)))
        .unwrap_or_default();
    out.push_str(&format!(
        "<img alt=\"{alt}\"{dimensions} src=\"data:{mime};base64,{}\"/>",
        base64(&res.bytes)
    ));
}

/// Bake a source-rectangle crop into the image pixels: decode `bytes`, keep only
/// the visible sub-rectangle (`crop` = `[left, top, right, bottom]` inset
/// fractions, each `0.0..=1.0`), and re-encode as PNG. Returns the PNG bytes and
/// the cropped pixel dimensions, or `None` for a degenerate crop (a no-op, or one
/// that removes a whole axis) or bytes that don't decode — the caller then emits
/// the whole image unchanged.
fn crop_image_bytes(bytes: &[u8], format: &str, crop: [f64; 4]) -> Option<(Vec<u8>, u32, u32)> {
    let [l, t, r, b] = [
        crop[0].clamp(0.0, 1.0),
        crop[1].clamp(0.0, 1.0),
        crop[2].clamp(0.0, 1.0),
        crop[3].clamp(0.0, 1.0),
    ];
    // A no-op crop, or one that collapses an axis, leaves the image untouched.
    if (l + t + r + b) == 0.0 || l + r >= 1.0 || t + b >= 1.0 {
        return None;
    }
    let (w, h, rgba) = decode_rgba(bytes, format)?;
    let (w, h) = (w as usize, h as usize);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let x0 = ((l * w as f64).round() as usize).min(w - 1);
    let y0 = ((t * h as f64).round() as usize).min(h - 1);
    let x1 = (((1.0 - r) * w as f64).round() as usize).clamp(x0 + 1, w);
    let y1 = (((1.0 - b) * h as f64).round() as usize).clamp(y0 + 1, h);
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut cropped = Vec::with_capacity(cw * ch * 4);
    for y in y0..y1 {
        let start = (y * w + x0) * 4;
        cropped.extend_from_slice(&rgba[start..start + cw * 4]);
    }
    Some((
        crate::raster::png::encode_png(cw as u32, ch as u32, &cropped),
        cw as u32,
        ch as u32,
    ))
}

/// Decode any supported raster (`png`/`jpeg`/`gif`/`webp`/`avif`) to
/// `(width, height, RGBA)`. The `format` tag routes to the right decoder first;
/// if that fails (mislabelled bytes) every decoder is tried in turn. `None` when
/// nothing decodes.
fn decode_rgba(bytes: &[u8], format: &str) -> Option<(u32, u32, Vec<u8>)> {
    use crate::raster::{avif, gif, jpeg, png_decode, webp};
    let png = |b: &[u8]| png_decode::decode_png(b).map(|d| (d.width, d.height, d.rgba));
    let by_tag = match format {
        "png" => png(bytes),
        "jpeg" | "jpg" => jpeg::decode_jpeg(bytes),
        "gif" => gif::decode_gif(bytes),
        "webp" => webp::decode_webp(bytes),
        "avif" => avif::decode_avif(bytes),
        _ => None,
    };
    by_tag
        .or_else(|| png(bytes))
        .or_else(|| jpeg::decode_jpeg(bytes))
        .or_else(|| gif::decode_gif(bytes))
        .or_else(|| webp::decode_webp(bytes))
        .or_else(|| avif::decode_avif(bytes))
}

pub(crate) fn html_shape(shape: &Shape, out: &mut String) {
    // Preserve the vector geometry as a self-contained inline `<svg>`: the path's
    // bounds give a `viewBox` (and `width`/`height` in points so it scales in
    // reflow), the segments become the `d` attribute, and the shape's paint maps
    // to `fill`/`stroke`/`stroke-width`/`stroke-dasharray`. Model geometry is in
    // top-down coordinates, like SVG, so points are only translated to the bounds
    // origin without another Y flip.
    let Some((mut min_x, mut min_y, mut max_x, mut max_y)) = shape_bounds(&shape.segments) else {
        // No drawable geometry (empty path or a single point): fall back to a
        // tiny bordered box so the shape is acknowledged rather than dropped.
        out.push_str(&shape_placeholder(shape));
        return;
    };
    let half_stroke = shape
        .stroke
        .map(|_| shape.stroke_width.max(0.0) * 0.5)
        .unwrap_or(0.0);
    let pad_x = if (max_x - min_x).abs() < 1e-9 {
        half_stroke
    } else {
        0.0
    };
    let pad_y = if (max_y - min_y).abs() < 1e-9 {
        half_stroke
    } else {
        0.0
    };
    min_x -= pad_x;
    max_x += pad_x;
    min_y -= pad_y;
    max_y += pad_y;
    let width = max_x - min_x;
    let height = max_y - min_y;

    let mut d = String::new();
    // (x, y) in model space → (x - min_x, y - min_y) in SVG space.
    let pt = |x: f64, y: f64| format!("{} {}", n(x - min_x), n(y - min_y));
    for seg in &shape.segments {
        match *seg {
            PathSeg::Move(x, y) => {
                d.push_str(&format!("M{} ", pt(x, y)));
            }
            PathSeg::Line(x, y) => {
                d.push_str(&format!("L{} ", pt(x, y)));
            }
            PathSeg::Cubic(x1, y1, x2, y2, x3, y3) => {
                d.push_str(&format!("C{} {} {} ", pt(x1, y1), pt(x2, y2), pt(x3, y3)));
            }
            PathSeg::Close => d.push_str("Z "),
        }
    }
    let d = d.trim_end();

    // Fill: a real gradient when the shape carries one (PPTX/ODP `a:gradFill`),
    // emitted as an SVG `<linearGradient>` in `<defs>` referenced by
    // `fill="url(#g)"`. The HTML engine's inline-SVG path resolves gradient fills
    // natively, so every stop renders instead of the flat first-stop fallback.
    // Ids are scoped per inline `<svg>`, so a fixed `g` is collision-free.
    let (defs, fill) = match shape.fill_gradient.as_ref().filter(|g| g.stops.len() >= 2) {
        Some(g) => (
            svg_gradient_defs(g, width, height),
            " fill=\"url(#g)\"".to_string(),
        ),
        None => (String::new(), format!(" fill=\"{}\"", svg_fill(shape.fill))),
    };
    let mut paint = fill;
    if let Some(alpha) = shape.fill_alpha {
        paint.push_str(&format!(" fill-opacity=\"{}\"", n(alpha.clamp(0.0, 1.0))));
    }
    if let Some(stroke) = shape.stroke {
        paint.push_str(&format!(" stroke=\"{}\"", rgb_hex(stroke)));
        if shape.stroke_width > 0.0 {
            paint.push_str(&format!(" stroke-width=\"{}\"", n(shape.stroke_width)));
        }
        if !shape.dash.is_empty() {
            let dashes: Vec<String> = shape.dash.iter().map(|v| n(*v)).collect();
            paint.push_str(&format!(" stroke-dasharray=\"{}\"", dashes.join(",")));
            if let Some(phase) = shape.dash_phase {
                paint.push_str(&format!(" stroke-dashoffset=\"{}\"", n(phase)));
            }
        }
        if let Some(cap) = &shape.line_cap {
            paint.push_str(&format!(" stroke-linecap=\"{cap}\""));
        }
        if let Some(join) = &shape.line_join {
            paint.push_str(&format!(" stroke-linejoin=\"{join}\""));
        }
        if let Some(limit) = shape.miter_limit {
            paint.push_str(&format!(" stroke-miterlimit=\"{}\"", n(limit)));
        }
        if let Some(alpha) = shape.stroke_alpha {
            paint.push_str(&format!(" stroke-opacity=\"{}\"", n(alpha.clamp(0.0, 1.0))));
        }
    }

    out.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" \
viewBox=\"0 0 {vw} {vh}\" width=\"{vw}pt\" height=\"{vh}pt\" \
style=\"display:inline-block\">{defs}<path d=\"{d}\"{paint}/></svg>",
        vw = n(width.max(0.0)),
        vh = n(height.max(0.0)),
    ));
}

/// Axis-aligned bounding box `(min_x, min_y, max_x, max_y)` over every point of a
/// path (Bézier control points included). `None` when the path has no points or
/// is a single degenerate point (zero width *and* height). A horizontal or
/// vertical line is expanded by its stroke width by the caller.
fn shape_bounds(segments: &[PathSeg]) -> Option<(f64, f64, f64, f64)> {
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    let mut add = |x: f64, y: f64| match &mut bounds {
        Some((min_x, min_y, max_x, max_y)) => {
            *min_x = min_x.min(x);
            *min_y = min_y.min(y);
            *max_x = max_x.max(x);
            *max_y = max_y.max(y);
        }
        None => bounds = Some((x, y, x, y)),
    };
    for seg in segments {
        match *seg {
            PathSeg::Move(x, y) | PathSeg::Line(x, y) => add(x, y),
            PathSeg::Cubic(x1, y1, x2, y2, x3, y3) => {
                add(x1, y1);
                add(x2, y2);
                add(x3, y3);
            }
            PathSeg::Close => {}
        }
    }
    match bounds {
        Some((min_x, min_y, max_x, max_y)) if max_x > min_x || max_y > min_y => {
            Some((min_x, min_y, max_x, max_y))
        }
        _ => None,
    }
}

/// The `fill` attribute value: the shape's fill colour as `#RRGGBB`, or `none`
/// for a stroke-only (unfilled) shape so the path isn't filled black by default.
fn svg_fill(fill: Option<[f64; 3]>) -> String {
    match fill {
        Some(rgb) => rgb_hex(rgb),
        None => "none".to_string(),
    }
}

/// Format an RGB colour (components `0.0..=1.0`) as a `#RRGGBB` hex string.
fn rgb_hex([r, g, b]: [f64; 3]) -> String {
    let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02X}{:02X}{:02X}", q(r), q(g), q(b))
}

/// A model [`Gradient`](crate::model::Gradient) as a CSS `linear-gradient(…)`.
/// The model angle is DrawingML's (degrees clockwise from +X, `0` =
/// left→right, +Y down); CSS measures clockwise from *to-top*, so
/// `css = model + 90`. Stops keep their positions as percentages; a stop
/// alpha < 1 emits an `rgba()` colour.
fn css_linear_gradient(g: &crate::model::Gradient) -> String {
    let css_deg = (g.angle_deg + 90.0).rem_euclid(360.0);
    let mut stops = String::new();
    for s in &g.stops {
        if !stops.is_empty() {
            stops.push(',');
        }
        let color = if s.alpha < 1.0 {
            let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
            format!(
                "rgba({},{},{},{})",
                q(s.color[0]),
                q(s.color[1]),
                q(s.color[2]),
                n(s.alpha.clamp(0.0, 1.0))
            )
        } else {
            rgb_hex(s.color)
        };
        stops.push_str(&format!(
            "{color} {}%",
            n((s.pos.clamp(0.0, 1.0) * 100.0 * 100.0).round() / 100.0)
        ));
    }
    format!("linear-gradient({}deg,{stops})", n(css_deg))
}

/// A model [`Gradient`](crate::model::Gradient) as an SVG
/// `<defs><linearGradient id="g">…</linearGradient></defs>` block for an inline
/// shape `<svg>`. The serialized axis uses objectBoundingBox fractions; the
/// physical box size is still needed to derive DrawingML's projected range.
/// The direction comes from the model angle — DrawingML degrees clockwise from
/// +X (`0` = left→right, `90` = top→bottom), which matches the shape SVG's own
/// Y-down orientation, so the unit direction is `(cos θ, sin θ)`. Without an
/// exact axis, a centred parallel line extends to the anchor rectangle corners'
/// minimum/maximum projections on that direction.
/// Each stop keeps its position (as a fraction) and colour, with `stop-opacity`
/// for alpha < 1.
fn svg_gradient_defs(g: &crate::model::Gradient, width: f64, height: f64) -> String {
    if let Some(radial) = &g.radial {
        let mut stops = String::new();
        for s in &g.stops {
            stops.push_str(&format!(
                "<stop offset=\"{}\" stop-color=\"{}\"",
                n(s.pos.clamp(0.0, 1.0)),
                rgb_hex(s.color)
            ));
            if s.alpha < 1.0 {
                stops.push_str(&format!(" stop-opacity=\"{}\"", n(s.alpha.clamp(0.0, 1.0))));
            }
            stops.push_str("/>");
        }
        return format!(
            "<defs><radialGradient id=\"g\" cx=\"{}\" cy=\"{}\" r=\"{}\" fx=\"{}\" fy=\"{}\" data-inner-radius=\"{}\">{stops}</radialGradient></defs>",
            n(radial.center[0]),
            n(radial.center[1]),
            n(radial.radius),
            n(radial.focus[0]),
            n(radial.focus[1]),
            n(radial.inner_radius),
        );
    }
    // An exact captured axis (PDF shading `/Coords`) primes over the angle
    // approximation; both are bounding-box fractions, so out-of-`0..=1` values
    // are legal and land the axis exactly where the source shading had it.
    let (x1, y1, x2, y2) = match g.axis {
        Some([ax1, ay1, ax2, ay2]) => (ax1, ay1, ax2, ay2),
        None => {
            let theta = g.angle_deg.to_radians();
            let (dx, dy) = (theta.cos(), theta.sin());
            let w = width.max(1.0);
            let h = height.max(1.0);
            let mut min_projection = f64::INFINITY;
            let mut max_projection = f64::NEG_INFINITY;
            for (x, y) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)] {
                let projection = x * dx + y * dy;
                min_projection = min_projection.min(projection);
                max_projection = max_projection.max(projection);
            }
            let center = (w * 0.5, h * 0.5);
            let center_projection = center.0 * dx + center.1 * dy;
            let start_offset = min_projection - center_projection;
            let end_offset = max_projection - center_projection;
            let start = (center.0 + dx * start_offset, center.1 + dy * start_offset);
            let end = (center.0 + dx * end_offset, center.1 + dy * end_offset);
            let clean_zero = |value: f64| {
                if value.abs() < 1e-9 {
                    0.0
                } else {
                    value
                }
            };
            (
                clean_zero(start.0 / w),
                clean_zero(start.1 / h),
                clean_zero(end.0 / w),
                clean_zero(end.1 / h),
            )
        }
    };
    let mut stops = String::new();
    for s in &g.stops {
        stops.push_str(&format!(
            "<stop offset=\"{}\" stop-color=\"{}\"",
            n(s.pos.clamp(0.0, 1.0)),
            rgb_hex(s.color)
        ));
        if s.alpha < 1.0 {
            stops.push_str(&format!(" stop-opacity=\"{}\"", n(s.alpha.clamp(0.0, 1.0))));
        }
        stops.push_str("/>");
    }
    format!(
        "<defs><linearGradient id=\"g\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\">{stops}</linearGradient></defs>",
        n(x1),
        n(y1),
        n(x2),
        n(y2),
    )
}

/// Fallback for a shape with no drawable geometry: a tiny bordered box carrying
/// the fill colour, so the shape is acknowledged rather than silently dropped.
fn shape_placeholder(shape: &Shape) -> String {
    let mut style = String::from("display:inline-block;width:1em;height:1em;border:1px solid #888");
    if let Some(rgb) = shape.fill {
        style.push_str(&format!(";background:{}", rgb_hex(rgb)));
    }
    format!("<span style=\"{style}\"></span>")
}

fn html_sheet(sheet: &SheetBlock, out: &mut String) {
    for s in &sheet.sheets {
        html_sheet_table(s, out);
    }
}

fn html_sheet_table(sheet: &Sheet, out: &mut String) {
    out.push_str("<table>");
    for row in &sheet.rows {
        out.push_str("<tr>");
        for cell in &row.cells {
            let mut decls: Vec<String> = Vec::new();
            if let Some(rgb) = cell.fill {
                decls.push(format!("background-color:{}", rgb_hex(rgb)));
            }
            // A diagonal cell border (XLSX `border/diagonal`) as a best-effort
            // background gradient slash (see `cell_diagonal_background`). Paints
            // over the fill (its transparent parts let the fill show).
            if let Some(diag) = &cell.diagonal {
                if let Some(bg) = cell_diagonal_background(diag) {
                    decls.push(bg);
                }
            }
            let style = if decls.is_empty() {
                String::new()
            } else {
                format!(" style=\"{}\"", decls.join(";"))
            };
            out.push_str(&format!("<td{style}>"));
            let text = match &cell.value {
                CellValue::Empty => String::new(),
                CellValue::Text(t) => t.clone(),
                CellValue::Number(num) => cell
                    .number_format
                    .as_deref()
                    .and_then(|code| {
                        super::office_import::format_cell_number(&num.to_string(), code)
                    })
                    .unwrap_or_else(|| crate::content::num(*num)),
                CellValue::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            };
            esc(&text, out);
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
}

/// A cell diagonal border (XLSX `border/diagonal`) as a best-effort
/// `background-image` declaration: a thin opaque band along the corner-to-corner
/// diagonal, drawn with a `linear-gradient` (no cell dimensions are available
/// here to place a real vector line). A stripe is perpendicular to the gradient
/// axis, so the `down` slash (↘, top-left→bottom-right) uses the `to top right`
/// axis and `up` (↗, bottom-left→top-right) the `to bottom right` axis; when both
/// are set only the `down` slash is drawn (one linear gradient can't be an ✕).
/// `None` when neither diagonal is set. Aspect-approximate: exactly
/// corner-to-corner only for a square cell.
///
/// This is standards-correct CSS a browser consuming the HTML export paints, and
/// the in-engine PDF renderer now paints it too: table cells carry a
/// `background_gradient` that lays a `Fragment::Gradient` over the flat fill,
/// under the cell content (see `html::layout`'s table cell painting).
fn cell_diagonal_background(diag: &crate::model::DiagonalBorder) -> Option<String> {
    if !diag.up && !diag.down {
        return None;
    }
    let color = rgb_hex(diag.border.color);
    let dir = if diag.down {
        "to top right"
    } else {
        "to bottom right"
    };
    Some(format!(
        "background-image:linear-gradient({dir},transparent 49.3%,{color} 49.3%,{color} 50.7%,transparent 50.7%)"
    ))
}

fn html_slides(slides: &SlideBlock, doc: &Document, out: &mut String) {
    for slide in &slides.slides {
        html_slide(slide, doc, out);
    }
}

fn html_slide(slide: &Slide, doc: &Document, out: &mut String) {
    // A slide is a positioned canvas at its own point dimensions; every
    // placeholder/shape is absolutely placed at its model `frame` (points), so a
    // deck rendered via `modelToPdf` keeps the authored layout instead of
    // reflowing the shapes top-to-bottom (the reverse of the o2p pptx path,
    // which already emits positioned shapes the engine honours).
    let sw = slide.geometry.width.max(1.0);
    let sh = slide.geometry.height.max(1.0);
    out.push_str(&format!(
        "<section style=\"position:relative;overflow:hidden;width:{}pt;height:{}pt\">",
        n(sw),
        n(sh),
    ));
    // Slide background fill: a full-coverage, absolutely-positioned backdrop
    // `<div>` emitted first so it paints behind the slide content. A gradient
    // background (`Slide::background_gradient`) renders as a CSS
    // `linear-gradient` (the layout engine paints those natively); the flat
    // `Slide::background` stays the solid path. Sized to the slide geometry;
    // the engine clips any overflow.
    let backdrop = match (&slide.background_gradient, slide.background) {
        (Some(g), _) if g.stops.len() >= 2 => Some(css_linear_gradient(g)),
        (_, Some(rgb)) => Some(rgb_hex(rgb)),
        _ => None,
    };
    if let Some(background) = backdrop {
        out.push_str(&format!(
            "<div style=\"position:absolute;left:0;top:0;width:{}pt;height:{}pt;background:{background}\"></div>",
            n(sw),
            n(sh),
        ));
    }
    for shape in &slide.shapes {
        html_positioned_block(shape, doc, out);
    }
    for ph in &slide.placeholders {
        html_positioned_block(&ph.block, doc, out);
    }
    out.push_str("</section>");
}

/// Emit one slide block absolutely positioned at its model [`Block::frame`]
/// (points), so its slide position is faithful under `modelToPdf`. A frameless
/// block (rare — a master-inherited placeholder with no explicit geometry) falls
/// back to in-flow rendering so its content is never dropped.
fn html_positioned_block(block: &Block, doc: &Document, out: &mut String) {
    match block.frame {
        Some(mut f) => {
            if let BlockKind::Shape(shape) = &block.kind {
                let half = shape
                    .stroke
                    .map(|_| shape.stroke_width.max(0.0) * 0.5)
                    .unwrap_or(0.0);
                if f.w.abs() < 1e-9 {
                    f.x -= half;
                    f.w += 2.0 * half;
                }
                if f.h.abs() < 1e-9 {
                    f.y -= half;
                    f.h += 2.0 * half;
                }
            }
            let nowrap = if matches!(&block.kind, BlockKind::Paragraph(_) | BlockKind::Heading(_)) {
                ";white-space:nowrap"
            } else {
                ""
            };
            out.push_str(&format!(
                "<div style=\"position:absolute;left:{}pt;top:{}pt;width:{}pt;height:{}pt{nowrap}\">",
                n(f.x),
                n(f.y),
                n(f.w),
                n(f.h),
            ));
            if let BlockKind::Image(img) = &block.kind {
                let mut sized = img.clone();
                sized.size_pt = Some((f.w.max(1.0), f.h.max(1.0)));
                html_image_inline(&sized, doc, out);
            } else {
                let mut normalized = block.clone();
                match &mut normalized.kind {
                    BlockKind::Paragraph(p) => {
                        p.style.space_before_pt = 0.0;
                        p.style.space_after_pt = 0.0;
                        p.style.indent_left_pt = 0.0;
                        p.style.indent_right_pt = 0.0;
                        p.style.first_line_pt = 0.0;
                    }
                    BlockKind::Heading(h) => {
                        h.para.style.space_before_pt = 0.0;
                        h.para.style.space_after_pt = 0.0;
                        h.para.style.indent_left_pt = 0.0;
                        h.para.style.indent_right_pt = 0.0;
                        h.para.style.first_line_pt = 0.0;
                    }
                    _ => {}
                }
                html_block(&normalized, doc, out);
            }
            out.push_str("</div>");
        }
        None => html_block(block, doc, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_table_renders_header_row_as_thead_th() {
        use crate::model::{BlockKind as MK, Cell, Paragraph, Row, Table};
        let cell = |t: &str| Cell {
            blocks: vec![crate::model::Block {
                kind: MK::Paragraph(Paragraph {
                    runs: vec![crate::model::Inline::Run(crate::model::InlineRun {
                        text: t.to_string(),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Cell::default()
        };
        let table = Table {
            rows: vec![
                Row {
                    cells: vec![cell("H1"), cell("H2")],
                    height: None,
                    is_header: true,
                },
                Row {
                    cells: vec![cell("D1"), cell("D2")],
                    height: None,
                    is_header: false,
                },
            ],
            col_widths: Vec::new(),
            border: crate::model::BorderStyle::default(),
        };
        let doc = Document::default();
        let mut out = String::new();
        html_table(&table, &doc, &mut out);
        assert!(
            out.contains("<thead>"),
            "header rows wrapped in <thead>: {out}"
        );
        assert!(out.contains("<th>"), "header cells are <th>: {out}");
        assert!(
            out.contains("<tbody>"),
            "body rows wrapped in <tbody>: {out}"
        );
        // The header text is inside <th>, the body text inside <td>.
        let thead_end = out.find("</thead>").expect("</thead>");
        assert!(out[..thead_end].contains("H1"), "H1 in <thead>: {out}");
        assert!(
            out[thead_end..].contains("<td>"),
            "body cell is <td>: {out}"
        );
        assert!(out[thead_end..].contains("D1"), "D1 after <thead>: {out}");
        assert!(!out.contains("<th>D1"), "body cell is not <th>: {out}");
    }

    #[test]
    fn whitespace_run_with_width_pt_renders_an_inline_block_spacer() {
        // The physical inter-chip gap (pitch-deck repro) renders as an empty
        // inline-block span of the exact width — never a textual space.
        let runs = vec![
            Inline::Run(InlineRun {
                text: "React Native".into(),
                ..Default::default()
            }),
            Inline::Run(InlineRun {
                text: " ".into(),
                width_pt: Some(24.79),
                ..Default::default()
            }),
            Inline::Run(InlineRun {
                text: "Node.js".into(),
                ..Default::default()
            }),
        ];
        let mut out = String::new();
        html_inlines(&runs, &Document::default(), &mut out);
        assert!(
            out.contains(r#"<span style="display:inline-block;width:24.79pt"></span>"#),
            "inline-block spacer with the exact width: {out}"
        );
        assert!(
            !out.contains("> </span>"),
            "no textual space span leaks: {out}"
        );
    }

    #[test]
    fn ordinary_whitespace_run_renders_unchanged() {
        // An ordinary inter-word space (no width_pt) keeps the current
        // rendering: the space character inside its styled span.
        let runs = vec![
            Inline::Run(InlineRun {
                text: "hello".into(),
                ..Default::default()
            }),
            Inline::Run(InlineRun {
                text: " ".into(),
                ..Default::default()
            }),
            Inline::Run(InlineRun {
                text: "world".into(),
                ..Default::default()
            }),
        ];
        let mut out = String::new();
        html_inlines(&runs, &Document::default(), &mut out);
        assert!(!out.contains("inline-block"), "no spacer span: {out}");
        assert!(out.contains("hello") && out.contains("world"), "{out}");
        assert!(
            out.contains(" "),
            "the ordinary space survives as text: {out}"
        );
    }

    /// A table with no header row emits a single `<tbody>` and `<td>` cells only.
    #[test]
    fn html_table_without_header_uses_tbody_td_only() {
        use crate::model::{BlockKind as MK, Cell, Paragraph, Row, Table};
        let cell = |t: &str| Cell {
            blocks: vec![crate::model::Block {
                kind: MK::Paragraph(Paragraph {
                    runs: vec![crate::model::Inline::Run(crate::model::InlineRun {
                        text: t.to_string(),
                        ..Default::default()
                    })],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Cell::default()
        };
        let table = Table {
            rows: vec![Row {
                cells: vec![cell("A"), cell("B")],
                height: None,
                is_header: false,
            }],
            col_widths: Vec::new(),
            border: crate::model::BorderStyle::default(),
        };
        let mut out = String::new();
        html_table(&table, &Document::default(), &mut out);
        assert!(!out.contains("<thead>"), "no header → no <thead>: {out}");
        assert!(!out.contains("<th>"), "no header → no <th>: {out}");
        assert!(out.contains("<tbody>"), "single <tbody>: {out}");
        assert!(out.contains("<td>"), "body cells are <td>: {out}");
    }

    #[test]
    fn positioned_text_keeps_source_breaks_without_automatic_rewrapping() {
        let block = Block {
            frame: Some(crate::model::Rect::new(20.0, 30.0, 60.0, 40.0)),
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![
                    Inline::Run(InlineRun {
                        text: "first source line".into(),
                        ..InlineRun::default()
                    }),
                    Inline::LineBreak,
                    Inline::Run(InlineRun {
                        text: "second source line".into(),
                        ..InlineRun::default()
                    }),
                ],
                ..Paragraph::default()
            }),
            ..Block::default()
        };
        let mut html = String::new();
        html_positioned_block(&block, &Document::default(), &mut html);
        assert!(html.contains("white-space:nowrap"), "{html}");
        assert_eq!(html.matches("<br/>").count(), 1, "{html}");
    }

    #[test]
    fn char_style_css_emits_run_background_color() {
        // A run with a highlight emits `background-color` (any colour, including
        // dark) so the HTML→PDF engine paints it behind the glyphs.
        let lit = char_style_css(&CharStyle {
            background: Some([1.0, 1.0, 0.0]),
            ..CharStyle::default()
        });
        assert!(
            lit.contains("background-color:#FFFF00"),
            "yellow highlight in inline CSS: {lit}"
        );

        // A run without a background emits no `background-color` declaration.
        let plain = char_style_css(&CharStyle {
            color: Some([1.0, 0.0, 0.0]),
            ..CharStyle::default()
        });
        assert!(
            !plain.contains("background-color"),
            "plain run carries no background: {plain}"
        );
    }

    #[test]
    fn html_from_model_renders_run_highlight() {
        use crate::model::{InlineRun, Page, Paragraph, Section};
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Paragraph(Paragraph {
                            runs: vec![Inline::Run(InlineRun {
                                text: "lit".to_string(),
                                style: CharStyle {
                                    background: Some([1.0, 1.0, 0.0]),
                                    ..CharStyle::default()
                                },
                                source_index: None,
                                width_pt: None,
                            })],
                            ..Paragraph::default()
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let html = html_from_model(&doc);
        assert!(
            html.contains("background-color:#FFFF00") && html.contains("lit"),
            "the highlighted run is emitted with its background: {html}"
        );
    }

    #[test]
    fn html_from_model_paints_slide_background() {
        // A `Slide::background` (#51) becomes a full-coverage absolutely-positioned
        // backdrop `<div>` inside the slide `<section>`, so a coloured deck no
        // longer renders white. Slide geometry 720×540pt.
        use crate::model::{Page, PageGeometry, Section, Slide, SlideBlock};
        let slide = Slide {
            geometry: PageGeometry {
                width: 720.0,
                height: 540.0,
                ..PageGeometry::default()
            },
            background: Some([0.125, 0.305, 0.474]), // ≈ #204E79
            ..Slide::default()
        };
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Slide(SlideBlock {
                            slides: vec![slide],
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let html = html_from_model(&doc);
        assert!(
            html.contains("position:absolute"),
            "backdrop positioned: {html}"
        );
        assert!(
            html.contains("width:720pt") && html.contains("height:540pt"),
            "covers slide: {html}"
        );
        assert!(
            html.contains("background:#204E79"),
            "fill colour painted: {html}"
        );
    }

    #[test]
    fn html_slide_paints_shapes_before_placeholder_text() {
        use crate::model::{
            Inline, InlineRun, Page, Paragraph, Placeholder, PlaceholderRole, Section, Slide,
            SlideBlock, TextBox,
        };
        let slide = Slide {
            shapes: vec![Block {
                kind: BlockKind::Shape(Shape {
                    segments: vec![
                        PathSeg::Move(0.0, 0.0),
                        PathSeg::Line(100.0, 0.0),
                        PathSeg::Line(100.0, 50.0),
                        PathSeg::Close,
                    ],
                    fill: Some([1.0, 0.0, 0.0]),
                    ..Shape::default()
                }),
                ..Block::default()
            }],
            placeholders: vec![Placeholder {
                block: Block {
                    kind: BlockKind::TextBox(TextBox {
                        blocks: vec![Block {
                            kind: BlockKind::Paragraph(Paragraph {
                                runs: vec![Inline::Run(InlineRun {
                                    text: "Visible cell text".to_string(),
                                    ..InlineRun::default()
                                })],
                                ..Paragraph::default()
                            }),
                            ..Block::default()
                        }],
                        paint: None,
                    }),
                    ..Block::default()
                },
                role: PlaceholderRole::Body,
            }],
            ..Slide::default()
        };
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Slide(SlideBlock {
                            slides: vec![slide],
                        }),
                        ..Block::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let html = html_from_model(&doc);
        assert!(html.find("fill=\"#FF0000\"").unwrap() < html.find("Visible cell text").unwrap());
    }

    /// Wrap a single [`Shape`] in a one-page document and render to HTML.
    fn html_for_shape(shape: Shape) -> String {
        use crate::model::{Page, Section};
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Shape(shape),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        html_from_model(&doc)
    }

    #[test]
    fn html_shape_renders_filled_stroked_path_as_inline_svg() {
        // A filled + stroked rectangle (10,20)-(110,70) in top-down model space →
        // an inline <svg> with a real viewBox + geometry, NOT a 1em bordered box.
        let shape = Shape {
            segments: vec![
                PathSeg::Move(10.0, 20.0),
                PathSeg::Line(110.0, 20.0),
                PathSeg::Line(110.0, 70.0),
                PathSeg::Line(10.0, 70.0),
                PathSeg::Close,
            ],
            fill: Some([1.0, 0.0, 0.0]),
            stroke: Some([0.0, 0.0, 1.0]),
            stroke_width: 2.0,
            dash: Vec::new(),
            ..Default::default()
        };
        let html = html_for_shape(shape);
        assert!(html.contains("<svg "), "inline svg emitted: {html}");
        // 100pt wide × 50pt tall, scalable.
        assert!(
            html.contains("viewBox=\"0 0 100 50\"")
                && html.contains("width=\"100pt\"")
                && html.contains("height=\"50pt\""),
            "viewBox + size from bounds: {html}"
        );
        // Geometry preserved in the model's top-down coordinates.
        assert!(
            html.contains("<path d=\"M0 0 L100 0 L100 50 L0 50 Z\""),
            "path geometry preserved: {html}"
        );
        assert!(html.contains("fill=\"#FF0000\""), "fill colour: {html}");
        assert!(
            html.contains("stroke=\"#0000FF\"") && html.contains("stroke-width=\"2\""),
            "stroke colour + width: {html}"
        );
        assert!(
            !html.contains("width:1em") && !html.contains("border:1px solid #888"),
            "no longer a 1em bordered placeholder box: {html}"
        );
    }

    #[test]
    fn html_shape_stroke_only_path_has_fill_none() {
        // A stroke-only path (no fill) must render `fill="none"`, else the path
        // would be filled black by the SVG default.
        let shape = Shape {
            segments: vec![PathSeg::Move(0.0, 0.0), PathSeg::Line(50.0, 30.0)],
            fill: None,
            stroke: Some([0.0, 0.0, 0.0]),
            stroke_width: 1.0,
            dash: Vec::new(),
            ..Default::default()
        };
        let html = html_for_shape(shape);
        assert!(html.contains("<svg "), "inline svg emitted: {html}");
        assert!(
            html.contains("fill=\"none\""),
            "unfilled → fill=none: {html}"
        );
        assert!(html.contains("stroke=\"#000000\""), "stroke kept: {html}");
    }

    #[test]
    fn html_shape_emits_dash_pattern() {
        // A dashed stroke surfaces as `stroke-dasharray`.
        let shape = Shape {
            segments: vec![PathSeg::Move(0.0, 0.0), PathSeg::Line(40.0, 0.0)],
            fill: None,
            stroke: Some([0.2, 0.2, 0.2]),
            stroke_width: 1.0,
            dash: vec![3.0, 2.0],
            ..Default::default()
        };
        let html = html_for_shape(shape);
        assert!(
            html.contains("stroke-dasharray=\"3,2\""),
            "dash pattern surfaced: {html}"
        );
    }

    #[test]
    fn html_shape_freeform_bezier_geometry_is_preserved() {
        // A free-form path with a cubic Bézier emits a `C` command (geometry not
        // reduced to a primitive box). Bounds span (0,0)-(30,40).
        let shape = Shape {
            segments: vec![
                PathSeg::Move(0.0, 0.0),
                PathSeg::Cubic(10.0, 40.0, 20.0, 40.0, 30.0, 0.0),
            ],
            fill: Some([0.0, 0.5, 0.0]),
            stroke: None,
            stroke_width: 0.0,
            dash: Vec::new(),
            ..Default::default()
        };
        let html = html_for_shape(shape);
        assert!(
            html.contains("viewBox=\"0 0 30 40\""),
            "viewBox from curve extent: {html}"
        );
        assert!(
            html.contains("<path d=\"M0 0 C10 40 20 40 30 0\""),
            "cubic geometry preserved in top-down model space: {html}"
        );
        assert!(
            html.contains("fill=\"#008000\"") && !html.contains("stroke="),
            "filled, no stroke attrs: {html}"
        );
    }

    #[test]
    fn html_shape_without_geometry_falls_back_to_placeholder() {
        // An empty (point-less) shape can't form a viewBox; keep the small box so
        // the shape isn't silently dropped.
        let shape = Shape {
            fill: Some([1.0, 0.0, 0.0]),
            ..Shape::default()
        };
        let html = html_for_shape(shape);
        assert!(!html.contains("<svg "), "no svg for empty geometry: {html}");
        assert!(
            html.contains("width:1em") && html.contains("background:#FF0000"),
            "fallback placeholder retains fill: {html}"
        );
    }

    #[test]
    fn html_textbox_block_keeps_its_text() {
        // A textbox carries flowing text (not vector geometry); its text must
        // survive into the HTML alongside any shapes.
        use crate::model::{InlineRun, Page, Section, TextBox};
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::TextBox(TextBox {
                            paint: None,
                            blocks: vec![Block {
                                kind: BlockKind::Paragraph(Paragraph {
                                    runs: vec![Inline::Run(InlineRun {
                                        text: "Caption text".to_string(),
                                        style: CharStyle::default(),
                                        source_index: None,
                                        width_pt: None,
                                    })],
                                    ..Paragraph::default()
                                }),
                                ..Default::default()
                            }],
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let html = html_from_model(&doc);
        assert!(
            html.contains("Caption text"),
            "textbox text preserved: {html}"
        );
    }

    // ── doc-level: meta, comments, header/footer ──────────────────────────────

    use crate::model::{InlineRun, Page, Section};

    fn doc_with_blocks(blocks: Vec<Block>) -> Document {
        Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks,
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        }
    }

    fn para(text: &str) -> Block {
        Block {
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: text.to_string(),
                    ..Default::default()
                })],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The display bridge for typed footnotes: an `Inline::FootnoteRef` renders
    /// as a superscript call marker (the note's 1-based ordinal) linking to the
    /// note body rendered in a bottom `<aside class="footnotes">` — so the note
    /// still reads at the bottom of the page after the importers stopped
    /// inlining it. A dangling id emits nothing.
    #[test]
    fn html_from_model_renders_footnote_ref_and_notes_aside() {
        let mut anchor = para("The claim");
        if let BlockKind::Paragraph(p) = &mut anchor.kind {
            p.runs.push(Inline::FootnoteRef {
                id: "fn1".to_string(),
            });
            p.runs.push(Inline::FootnoteRef {
                id: "ghost".to_string(),
            });
        }
        let mut doc = doc_with_blocks(vec![anchor]);
        doc.footnotes = vec![crate::model::Footnote {
            id: "fn1".to_string(),
            blocks: vec![para("The note body.")],
        }];
        let html = html_from_model(&doc);
        assert!(
            html.contains(
                "<sup class=\"fn-ref\" id=\"fnt-fn1-ref\"><a href=\"#fnt-fn1\">1</a></sup>"
            ),
            "superscript ordinal call marker: {html}"
        );
        assert!(
            html.contains("<aside class=\"footnotes\">") && html.contains("The note body."),
            "notes aside renders the body blocks: {html}"
        );
        assert!(
            html.contains("<li id=\"fnt-fn1\">"),
            "note anchored for the marker link: {html}"
        );
        assert!(!html.contains("ghost"), "dangling id emits nothing: {html}");
    }

    /// `caps` renders through `text-transform:uppercase` (the internal engine
    /// applies it natively; the run text stays untouched) and `small_caps`
    /// through `font-variant:small-caps`.
    #[test]
    fn char_style_css_emits_caps_and_small_caps() {
        let caps = CharStyle {
            caps: true,
            ..CharStyle::default()
        };
        assert_eq!(
            char_style_css(&caps),
            "font-weight:400;text-transform:uppercase"
        );
        let small = CharStyle {
            small_caps: true,
            ..CharStyle::default()
        };
        assert_eq!(
            char_style_css(&small),
            "font-weight:400;font-variant:small-caps"
        );
        // The transform never rewrites the emitted text itself.
        let doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: "Mixed Case".to_string(),
                    style: CharStyle {
                        caps: true,
                        ..CharStyle::default()
                    },
                    ..Default::default()
                })],
                ..Default::default()
            }),
            ..Default::default()
        }]);
        let html = html_from_model(&doc);
        assert!(
            html.contains("Mixed Case") && html.contains("text-transform:uppercase"),
            "original casing + CSS transform: {html}"
        );
    }

    /// The typed link targets render: `Anchor` as an HTML fragment href, and
    /// `Other` (a raw PDF action summary) as un-linked children.
    #[test]
    fn html_from_model_renders_anchor_and_other_links() {
        let mut block = para("intro ");
        if let BlockKind::Paragraph(p) = &mut block.kind {
            p.runs.push(Inline::Link {
                href: LinkTarget::Anchor("sec-2".to_string()),
                children: vec![Inline::Run(InlineRun {
                    text: "see §2".to_string(),
                    ..Default::default()
                })],
            });
            p.runs.push(Inline::Link {
                href: LinkTarget::Other("GoToR:annexe.pdf".to_string()),
                children: vec![Inline::Run(InlineRun {
                    text: "annexe".to_string(),
                    ..Default::default()
                })],
            });
        }
        let html = html_from_model(&doc_with_blocks(vec![block]));
        assert!(
            html.contains("<a href=\"#sec-2\"><span style=\"font-weight:400\">see §2</span></a>"),
            "anchor renders as a fragment link: {html}"
        );
        assert!(
            html.contains("annexe") && !html.contains("GoToR"),
            "an action summary renders its children un-linked: {html}"
        );
    }

    #[test]
    fn meta_title_and_lang_appear_in_head() {
        let mut doc = doc_with_blocks(vec![para("body")]);
        doc.meta.title = Some("My <Doc>".to_string());
        doc.meta.lang = Some("fr-FR".to_string());
        let html = html_from_model(&doc);
        assert!(
            html.contains(r#"<html lang="fr-FR">"#),
            "lang injected: {html}"
        );
        // The title is HTML-escaped.
        assert!(
            html.contains("<title>My &lt;Doc&gt;</title>"),
            "escaped title: {html}"
        );
    }

    #[test]
    fn comments_section_and_inline_ref_link_up() {
        use crate::model::Comment;
        let mut doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![
                    Inline::Run(InlineRun {
                        text: "see".to_string(),
                        ..Default::default()
                    }),
                    Inline::CommentRef { id: "c1".into() },
                    // A ref to an unknown id emits nothing.
                    Inline::CommentRef {
                        id: "missing".into(),
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        }]);
        doc.comments = vec![Comment {
            id: "c1".into(),
            author: "Alice".into(),
            date: "2024-01-02".into(),
            text: "Nice & tidy".into(),
        }];
        let html = html_from_model(&doc);
        // Inline marker for the known comment (1-based number).
        assert!(
            html.contains(r##"[1]</a></sup>"##),
            "inline ref marker: {html}"
        );
        // Comments aside with escaped author/date/body.
        assert!(
            html.contains(r#"<aside class="comments">"#),
            "aside: {html}"
        );
        assert!(html.contains("Alice"), "author rendered: {html}");
        assert!(html.contains("2024-01-02"), "date rendered: {html}");
        assert!(html.contains("Nice &amp; tidy"), "body escaped: {html}");
        // The unknown ref produced no extra marker (count the inline marker
        // pattern, not the CSS rule in <style> which also mentions cmt-ref).
        assert_eq!(
            html.matches(r#"class="cmt-ref" id="#).count(),
            1,
            "only one valid ref: {html}"
        );
    }

    #[test]
    fn header_and_footer_blocks_are_wrapped() {
        let mut doc = doc_with_blocks(vec![para("middle")]);
        doc.sections[0].header = Some(vec![para("top")]);
        doc.sections[0].footer = Some(vec![para("bottom")]);
        let html = html_from_model(&doc);
        assert!(
            html.contains("<header>") && html.contains("top"),
            "header: {html}"
        );
        assert!(
            html.contains("<footer>") && html.contains("bottom"),
            "footer: {html}"
        );
    }

    // ── lists, code, images, sheets, slides, inline links ─────────────────────

    #[test]
    fn ordered_list_emits_type_and_start() {
        use crate::model::{List, ListItem, ListMarker};
        let li = |t: &str| ListItem {
            blocks: vec![para(t)],
            level: 0,
            label: None,
        };
        let list = List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: true,
            marker: ListMarker::LowerRoman,
            items: vec![li("one"), li("two")],
            start: 3,
        };
        let mut out = String::new();
        html_list(&list, &Document::default(), &mut out);
        assert!(
            out.contains(r#"<ol type="i" start="3">"#),
            "ol type+start: {out}"
        );
        assert!(out.contains("<li>") && out.contains("one"), "items: {out}");

        // An unordered list is a plain <ul> with no type/start.
        let ul = List {
            marker_suffix: None,
            levels: Vec::new(),
            marker_prefix: None,
            ordered: false,
            marker: ListMarker::Bullet('•'),
            items: vec![li("x")],
            start: 1,
        };
        let mut out2 = String::new();
        html_list(&ul, &Document::default(), &mut out2);
        assert!(
            out2.contains("<ul>") && !out2.contains("type="),
            "plain ul: {out2}"
        );
    }

    #[test]
    fn code_block_emits_language_class_and_escapes() {
        let cb = CodeBlock {
            lang: Some("rust".into()),
            code: "let x = a < b && c > d;".into(),
        };
        let mut out = String::new();
        html_code(&cb, &mut out);
        assert!(
            out.contains(r#"<pre><code class="language-rust">"#),
            "language class: {out}"
        );
        assert!(
            out.contains("a &lt; b &amp;&amp; c &gt; d"),
            "escaped code: {out}"
        );
        // No-language code block omits the class.
        let mut out2 = String::new();
        html_code(
            &CodeBlock {
                lang: None,
                code: "plain".into(),
            },
            &mut out2,
        );
        assert!(out2.contains("<pre><code>plain"), "no class: {out2}");
    }

    #[test]
    fn image_block_emits_data_uri_with_mime() {
        use crate::model::{ImageResource, ResourceTable};
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            42u64,
            ImageResource {
                bytes: vec![1, 2, 3, 4],
                format: "jpeg".into(),
            },
        );
        let doc = Document {
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..doc_with_blocks(vec![Block {
                kind: BlockKind::Image(ImageRef {
                    resource: 42,
                    alt: Some("a \"photo\"".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }])
        };
        let html = html_from_model(&doc);
        assert!(
            html.contains("data:image/jpeg;base64,"),
            "jpeg data uri: {html}"
        );
        assert!(
            html.contains("alt=\"a &quot;photo&quot;\""),
            "escaped alt: {html}"
        );
        // An image referencing a missing resource emits nothing (early return).
        let doc2 = doc_with_blocks(vec![Block {
            kind: BlockKind::Image(ImageRef {
                resource: 999,
                alt: None,
                ..Default::default()
            }),
            ..Default::default()
        }]);
        assert!(
            !html_from_model(&doc2).contains("<img"),
            "missing resource → no <img>"
        );
    }

    // ── deferred display renders: crop / gradient / diagonal / multicol ──

    /// Re-open a rendered PDF's page-1 content stream as text (the paint-test
    /// idiom): renders `html` through the same engine `html_from_model` feeds.
    fn rendered_page1(html: &str) -> String {
        let pdf = crate::html::render(html, &[], 612.0, 792.0, 36.0);
        let doc = crate::document::Document::open(&pdf).expect("re-open rendered PDF");
        String::from_utf8_lossy(&doc.page_content(1).expect("page content")).into_owned()
    }

    /// A `w×h` test PNG whose pixel (x, y) red channel is `x * step` (a horizontal
    /// colour ramp, green/blue 0, opaque) — used to prove a crop keeps the right
    /// pixels.
    fn ramp_png(w: u32, h: u32, step: u8) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x as u8).wrapping_mul(step), 0, 0, 255]);
            }
        }
        crate::raster::png::encode_png(w, h, &rgba)
    }

    #[test]
    fn crop_image_bytes_keeps_only_the_visible_rectangle() {
        // 4×2 horizontal ramp (reds 0,60,120,180). Cut 50% off the left → the two
        // right columns (reds 120,180) survive, at 2×2.
        let png = ramp_png(4, 2, 60);
        let (cropped, cw, ch) =
            crop_image_bytes(&png, "png", [0.5, 0.0, 0.0, 0.0]).expect("crop applies");
        assert_eq!((cw, ch), (2, 2), "left half removed");
        let dec = crate::raster::png_decode::decode_png(&cropped).expect("decode cropped");
        assert_eq!((dec.width, dec.height), (2, 2));
        assert_eq!(dec.rgba[0], 120, "kept the right half's first column");
        assert_eq!(dec.rgba[4], 180, "…then the last column");
        // A no-op crop, and one collapsing an axis, are refused (whole image kept).
        assert!(crop_image_bytes(&png, "png", [0.0, 0.0, 0.0, 0.0]).is_none());
        assert!(crop_image_bytes(&png, "png", [0.6, 0.0, 0.6, 0.0]).is_none());
    }

    #[test]
    fn html_image_bakes_the_crop_into_a_resized_png() {
        use crate::model::{ImageResource, ResourceTable};
        let whole = ramp_png(4, 2, 60);
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            7u64,
            ImageResource {
                bytes: whole.clone(),
                format: "png".into(),
            },
        );
        let doc = Document {
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..doc_with_blocks(vec![Block {
                kind: BlockKind::Image(ImageRef {
                    resource: 7,
                    size_pt: Some((72.0, 36.0)),
                    crop: Some([0.5, 0.0, 0.0, 0.0]),
                    ..Default::default()
                }),
                ..Default::default()
            }])
        };
        let html = html_from_model(&doc);
        assert!(
            html.contains("data:image/png;base64,"),
            "png data uri: {html}"
        );
        assert!(
            html.contains("width=\"72\"") && html.contains("height=\"36\""),
            "authored footprint: {html}"
        );
        // The emitted bytes are the CROPPED image, not the whole one.
        assert!(
            !html.contains(&base64(&whole)),
            "crop re-encoded, not the original bytes"
        );
    }

    #[test]
    fn shape_gradient_emits_svg_lineargradient_and_renders_multiple_colours() {
        use crate::model::{Gradient, GradientStop, Shape};
        let rect = vec![
            PathSeg::Move(0.0, 0.0),
            PathSeg::Line(100.0, 0.0),
            PathSeg::Line(100.0, 40.0),
            PathSeg::Line(0.0, 40.0),
            PathSeg::Close,
        ];
        let shape = Shape {
            segments: rect,
            fill: Some([1.0, 0.0, 0.0]), // the flat first-stop fallback
            fill_gradient: Some(Gradient {
                axis: None,
                angle_deg: 0.0,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: [1.0, 0.0, 0.0],
                        alpha: 1.0,
                    },
                    GradientStop {
                        pos: 1.0,
                        color: [0.0, 0.0, 1.0],
                        alpha: 1.0,
                    },
                ],
                radial: None,
            }),
            ..Shape::default()
        };
        let doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Shape(shape),
            ..Default::default()
        }]);
        let html = html_from_model(&doc);
        assert!(
            html.contains("<linearGradient id=\"g\""),
            "gradient def: {html}"
        );
        assert!(
            html.contains("fill=\"url(#g)\""),
            "path uses the gradient: {html}"
        );
        assert!(
            html.contains("#FF0000") && html.contains("#0000FF"),
            "both stop colours: {html}"
        );
        // Rendered: a real gradient paints as a pattern fill (`scn`), not a flat
        // `rg`, so more than the first stop's colour appears.
        let content = rendered_page1(&html);
        assert!(
            content.contains("scn"),
            "gradient renders as a pattern fill (multiple colours):\n{content}"
        );
    }

    #[test]
    fn diagonal_gradient_axis_covers_drawingml_anchor_rectangle() {
        use crate::model::{Gradient, GradientStop, Shape};
        let shape = Shape {
            segments: vec![
                PathSeg::Move(0.0, 0.0),
                PathSeg::Line(100.0, 0.0),
                PathSeg::Line(100.0, 100.0),
                PathSeg::Line(0.0, 100.0),
                PathSeg::Close,
            ],
            fill: Some([1.0, 0.0, 0.0]),
            fill_gradient: Some(Gradient {
                axis: None,
                angle_deg: 315.0,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: [1.0, 0.0, 0.0],
                        alpha: 1.0,
                    },
                    GradientStop {
                        pos: 1.0,
                        color: [0.0, 0.0, 1.0],
                        alpha: 1.0,
                    },
                ],
                radial: None,
            }),
            ..Shape::default()
        };
        let doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Shape(shape),
            ..Default::default()
        }]);
        let html = html_from_model(&doc);
        assert!(
            html.contains("<linearGradient id=\"g\" x1=\"0\" y1=\"1\" x2=\"1\" y2=\"0\">"),
            "315° spans the bottom-left → top-right anchor corners: {html}"
        );
    }

    #[test]
    fn shallow_gradient_axis_preserves_angle_on_wide_rectangle() {
        use crate::model::{Gradient, GradientStop, Shape};
        let shape = Shape {
            segments: vec![
                PathSeg::Move(0.0, 0.0),
                PathSeg::Line(200.0, 0.0),
                PathSeg::Line(200.0, 100.0),
                PathSeg::Line(0.0, 100.0),
                PathSeg::Close,
            ],
            fill: Some([1.0, 0.0, 0.0]),
            fill_gradient: Some(Gradient {
                axis: None,
                angle_deg: 30.0,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: [1.0, 0.0, 0.0],
                        alpha: 1.0,
                    },
                    GradientStop {
                        pos: 1.0,
                        color: [0.0, 0.0, 1.0],
                        alpha: 1.0,
                    },
                ],
                radial: None,
            }),
            ..Shape::default()
        };
        let doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Shape(shape),
            ..Default::default()
        }]);
        let html = html_from_model(&doc);
        assert!(
            html.contains("x1=\"0.017\" y1=\"-0.058\" x2=\"0.983\" y2=\"1.058\""),
            "30° stays parallel to DrawingML and covers the projected range: {html}"
        );
    }

    #[test]
    fn sheet_cell_diagonal_emits_gradient_slash() {
        use crate::model::{BorderStyle, DiagonalBorder, Sheet, SheetBlock, SheetCell, SheetRow};
        let mk = |up: bool, down: bool| SheetCell {
            value: CellValue::Text("x".into()),
            diagonal: Some(DiagonalBorder {
                up,
                down,
                border: BorderStyle {
                    width: 1.0,
                    color: [0.0, 0.0, 0.0],
                },
            }),
            ..SheetCell::default()
        };
        let sheet = Sheet {
            name: "S".into(),
            rows: vec![SheetRow {
                cells: vec![mk(false, true), mk(true, false)],
                ..Default::default()
            }],
            merges: Vec::new(),
            col_widths: Vec::new(),
            ..Default::default()
        };
        let doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Sheet(SheetBlock {
                sheets: vec![sheet],
            }),
            ..Default::default()
        }]);
        let html = html_from_model(&doc);
        // `down` → the stripe is perpendicular to the `to top right` axis.
        assert!(
            html.contains("background-image:linear-gradient(to top right"),
            "down slash: {html}"
        );
        // `up` → `to bottom right` axis.
        assert!(
            html.contains("background-image:linear-gradient(to bottom right"),
            "up slash: {html}"
        );
    }

    #[test]
    fn sheet_number_format_applies_to_dates() {
        use crate::model::{Sheet, SheetBlock, SheetCell, SheetRow};
        let doc = doc_with_blocks(vec![Block {
            kind: BlockKind::Sheet(SheetBlock {
                sheets: vec![Sheet {
                    rows: vec![SheetRow {
                        cells: vec![SheetCell {
                            value: CellValue::Number(45000.0),
                            number_format: Some("yyyy-mm-dd".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }),
            ..Default::default()
        }]);
        let html = html_from_model(&doc);
        assert!(html.contains("2023-03-15"), "formatted date: {html}");
        assert!(
            !html.contains(">45000</td>"),
            "raw serial must not leak: {html}"
        );
    }

    #[test]
    fn multi_column_section_emits_and_renders_two_columns() {
        use crate::model::{PageGeometry, Section};
        let blocks: Vec<Block> = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"]
            .iter()
            .map(|t| para(t))
            .collect();
        let doc = Document {
            sections: vec![Section {
                geometry: PageGeometry {
                    column_count: 2,
                    column_gap_pt: Some(18.0),
                    ..PageGeometry::default()
                },
                pages: vec![Page {
                    blocks,
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        };
        let html = html_from_model(&doc);
        assert!(
            html.contains("column-count:2"),
            "two-column container: {html}"
        );
        assert!(html.contains("column-gap:18pt"), "column gutter: {html}");
        // Rendered: text lands at two distinct column x-origins.
        let content = rendered_page1(&html);
        let xs: std::collections::BTreeSet<String> = content
            .lines()
            .filter(|l| l.trim_end().ends_with(" Tm"))
            .filter_map(|l| l.split_whitespace().nth(4).map(|s| s.to_string()))
            .collect();
        assert!(
            xs.len() >= 2,
            "text flows into ≥2 column x-origins ({xs:?}):\n{content}"
        );
    }

    #[test]
    fn sheet_table_renders_typed_cell_values() {
        use crate::model::{SheetBlock, SheetCell, SheetRow};
        let cell = |v: CellValue| SheetCell {
            value: v,
            ..SheetCell::default()
        };
        let sheet = Sheet {
            name: "S".into(),
            rows: vec![SheetRow {
                cells: vec![
                    cell(CellValue::Text("hi".into())),
                    cell(CellValue::Number(3.5)),
                    cell(CellValue::Bool(true)),
                    cell(CellValue::Bool(false)),
                    cell(CellValue::Empty),
                ],
                ..Default::default()
            }],
            merges: Vec::new(),
            col_widths: Vec::new(),
            ..Default::default()
        };
        let mut out = String::new();
        html_sheet(
            &SheetBlock {
                sheets: vec![sheet],
            },
            &mut out,
        );
        assert!(
            out.contains("<table>") && out.contains("hi"),
            "text cell: {out}"
        );
        assert!(out.contains("3.5"), "number cell: {out}");
        assert!(
            out.contains("TRUE") && out.contains("FALSE"),
            "bool cells: {out}"
        );
    }

    #[test]
    fn positioned_page_preserves_fill_before_full_bleed_image_order() {
        use crate::model::{ImageResource, Rect, ResourceTable, Shape};
        let frame = Rect::new(0.0, 0.0, 960.0, 540.0);
        let page = Page {
            absolute: true,
            blocks: vec![
                Block {
                    frame: Some(frame),
                    kind: BlockKind::Shape(Shape {
                        segments: vec![
                            crate::content::vector::PathSeg::Move(0.0, 0.0),
                            crate::content::vector::PathSeg::Line(960.0, 0.0),
                            crate::content::vector::PathSeg::Line(960.0, 540.0),
                            crate::content::vector::PathSeg::Close,
                        ],
                        fill: Some([0.102, 0.102, 0.18]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Block {
                    frame: Some(frame),
                    kind: BlockKind::Image(ImageRef {
                        resource: 42,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Block {
                    frame: Some(Rect::new(30.0, 30.0, 200.0, 30.0)),
                    ..para("Visible text")
                },
            ],
        };
        let section = Section {
            geometry: crate::model::PageGeometry {
                width: 960.0,
                height: 540.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            42,
            ImageResource {
                bytes: vec![1, 2, 3],
                format: "jpeg".into(),
            },
        );
        let doc = Document {
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut html = String::new();
        html_positioned_page(&page, &section, &doc, &mut html);
        let fill = html.find("fill=\"#1A1A2E\"").expect("page fill");
        let image = html.find("<img").expect("full-bleed image");
        let text = html.find("Visible text").expect("page text");
        assert!(fill < image && image < text, "paint order: {html}");
    }

    #[test]
    fn slide_renders_placeholders_and_shapes() {
        use crate::model::slide::{Placeholder, PlaceholderRole};
        use crate::model::{PageGeometry, Rect, Slide};
        // Each block carries a model frame, so it is absolutely positioned at
        // that frame (item g) rather than reflowed top-to-bottom.
        let framed = |text: &str, x: f64, y: f64| Block {
            frame: Some(Rect::new(x, y, 200.0, 40.0)),
            ..para(text)
        };
        let slide = Slide {
            geometry: PageGeometry::default(),
            placeholders: vec![Placeholder {
                role: PlaceholderRole::Title,
                block: framed("Title text", 30.0, 20.0),
            }],
            shapes: vec![framed("Shape text", 50.0, 300.0)],
            notes: None,
            background: None,
            ..Default::default()
        };
        let mut out = String::new();
        html_slide(&slide, &Document::default(), &mut out);
        // A positioned slide canvas, each shape absolutely placed at its frame.
        assert!(
            out.contains("<section style=\"position:relative"),
            "positioned slide canvas: {out}"
        );
        assert!(
            out.contains("position:absolute;left:30pt;top:20pt;width:200pt;height:40pt"),
            "title placed at its frame: {out}"
        );
        assert!(
            out.contains("position:absolute;left:50pt;top:300pt"),
            "shape placed at its frame: {out}"
        );
        assert!(
            out.contains("Title text") && out.contains("Shape text"),
            "content rendered: {out}"
        );
    }

    /// End-to-end (item g): a deck with two framed shapes, lowered through
    /// `html_from_model` → `html_to_pdf`, places each shape at its **absolute**
    /// frame — the rendered PDF's two text runs are far apart vertically (the
    /// frame gap, ~320pt) with distinct X offsets, not the ~1-line spacing a
    /// reflow would give.
    #[test]
    fn slide_deck_shapes_render_at_absolute_positions() {
        use crate::model::{Page, PageGeometry, Rect, Section, Slide, SlideBlock};
        let framed = |text: &str, x: f64, y: f64| Block {
            frame: Some(Rect::new(x, y, 300.0, 40.0)),
            ..para(text)
        };
        let slide = Slide {
            geometry: PageGeometry::default(),
            shapes: vec![
                framed("AlphaShape", 40.0, 40.0),
                framed("BetaShape", 120.0, 360.0),
            ],
            ..Default::default()
        };
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Slide(SlideBlock {
                            slides: vec![slide],
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let html = html_from_model(&doc);
        let pdf = crate::convert::reverse::html_to_pdf(&html);
        let opened = crate::Document::open(&pdf).expect("valid pdf");
        let els = opened.page_text_elements(1);
        let find = |needle: &str| els.iter().find(|e| e.text.contains(needle)).cloned();
        let a = find("AlphaShape").expect("alpha shape present");
        let b = find("BetaShape").expect("beta shape present");
        // Absolute placement: the vertical gap tracks the frames (~320pt), far
        // more than a reflow's ~1-line spacing.
        assert!(
            (a.y - b.y).abs() > 200.0,
            "large absolute vertical gap (a.y={} b.y={})",
            a.y,
            b.y
        );
        // Distinct X offsets (frames x=40 vs x=120), not a shared flow left edge.
        assert!(
            (b.x - a.x) > 40.0,
            "distinct x offsets (a.x={} b.x={})",
            a.x,
            b.x
        );
    }

    #[test]
    fn inline_link_url_and_page_targets() {
        let mut out = String::new();
        html_inlines(
            &[
                Inline::Link {
                    href: LinkTarget::Url("https://x.example/a?b=c&d".into()),
                    children: vec![Inline::Run(InlineRun {
                        text: "link".into(),
                        ..Default::default()
                    })],
                },
                Inline::LineBreak,
                Inline::Link {
                    href: LinkTarget::Page(4),
                    children: vec![Inline::Run(InlineRun {
                        text: "p".into(),
                        ..Default::default()
                    })],
                },
            ],
            &Document::default(),
            &mut out,
        );
        assert!(
            out.contains(r#"href="https://x.example/a?b=c&amp;d""#),
            "url escaped: {out}"
        );
        assert!(out.contains(r##"href="#page4""##), "page target: {out}");
        assert!(out.contains("<br/>"), "line break: {out}");
    }

    #[test]
    fn char_style_css_emits_full_declaration() {
        let css = char_style_css(&CharStyle {
            family: "Georgia".into(),
            size_pt: 14.0,
            bold: true,
            italic: true,
            underline: true,
            strike: true,
            color: Some([0.5, 0.25, 0.75]),
            ..CharStyle::default()
        });
        assert!(css.contains("font-family:'Georgia'"), "family: {css}");
        assert!(css.contains("font-size:14pt"), "size: {css}");
        assert!(css.contains("font-weight:bold"), "bold: {css}");
        assert!(css.contains("font-style:italic"), "italic: {css}");
        assert!(
            css.contains("text-decoration:underline line-through"),
            "decorations: {css}"
        );
        assert!(css.contains("color:#"), "colour: {css}");
    }

    #[test]
    fn model_html_and_pdf_preserve_exact_baseline_shift() {
        let positioned = |text: &str, shift: f64, vertical_align| {
            Inline::Run(InlineRun {
                text: text.to_string(),
                style: CharStyle {
                    size_pt: 20.0,
                    vertical_align,
                    baseline_shift_pt: Some(shift),
                    ..CharStyle::default()
                },
                source_index: None,
                width_pt: None,
            })
        };
        let mut base = para("Base ");
        let BlockKind::Paragraph(paragraph) = &mut base.kind else {
            unreachable!()
        };
        if let Inline::Run(run) = &mut paragraph.runs[0] {
            run.style.size_pt = 20.0;
        }
        paragraph
            .runs
            .push(positioned("Raised", 8.5, crate::model::VAlign::Super));
        paragraph
            .runs
            .push(positioned(" Lowered", -7.5, crate::model::VAlign::Sub));
        let doc = doc_with_blocks(vec![base]);
        let html = html_from_model(&doc);
        assert!(html.contains("vertical-align:8.5pt"), "{html}");
        assert!(html.contains("vertical-align:-7.5pt"), "{html}");
        assert!(!html.contains("vertical-align:super"), "{html}");
        assert!(!html.contains("vertical-align:sub"), "{html}");
        let back = crate::convert::html_to_model(&html);
        let json = back.to_json();
        assert!(json.contains("\"baseline_shift_pt\":8.5"), "{json}");
        assert!(json.contains("\"baseline_shift_pt\":-7.5"), "{json}");

        let pdf = crate::convert::reverse::html_to_pdf(&html);
        let opened = crate::Document::open(&pdf).expect("valid pdf");
        let elements = opened.page_text_elements(1);
        let find = |needle: &str| {
            elements
                .iter()
                .find(|element| element.text.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}: {elements:?}"))
        };
        let base_y = find("Base").y;
        let raised_y = find("Raised").y;
        let lowered_y = find("Lowered").y;
        assert!(
            (raised_y - base_y - 8.5).abs() < 0.75,
            "{base_y} {raised_y}"
        );
        assert!(
            (base_y - lowered_y - 7.5).abs() < 0.75,
            "{base_y} {lowered_y}"
        );
    }

    #[test]
    fn char_style_css_preserves_categorical_baseline_fallback() {
        let raised = char_style_css(&CharStyle {
            vertical_align: crate::model::VAlign::Super,
            ..CharStyle::default()
        });
        assert!(raised.contains("vertical-align:super"), "{raised}");
        let lowered = char_style_css(&CharStyle {
            vertical_align: crate::model::VAlign::Sub,
            ..CharStyle::default()
        });
        assert!(lowered.contains("vertical-align:sub"), "{lowered}");
    }

    #[test]
    fn char_style_css_preserves_exact_font_weight() {
        let css = char_style_css(&CharStyle {
            font_weight: Some(500),
            ..CharStyle::default()
        });
        assert!(css.contains("font-weight:500"), "weight: {css}");
        assert!(!css.contains("font-weight:bold"), "weight: {css}");
    }

    #[test]
    fn char_style_css_regular_run_resets_inherited_heading_weight() {
        let css = char_style_css(&CharStyle {
            family: "Arial".into(),
            bold: false,
            font_weight: None,
            ..CharStyle::default()
        });
        assert!(css.contains("font-weight:400"), "regular run: {css}");
        assert!(!css.contains("font-weight:bold"), "regular run: {css}");
    }

    #[test]
    fn para_style_attr_emits_alignment_and_spacing() {
        use crate::model::{LineHeight, ParagraphStyle};
        let p = Paragraph {
            style: ParagraphStyle {
                align: Align::Center,
                indent_left_pt: 12.0,
                indent_right_pt: 6.0,
                space_before_pt: 8.0,
                space_after_pt: 4.0,
                line_height: LineHeight::Multiple(1.5),
                ..ParagraphStyle::default()
            },
            ..Default::default()
        };
        let attr = para_style_attr(&p);
        assert!(attr.contains("text-align:center"), "align: {attr}");
        assert!(attr.contains("margin-left:12.0pt"), "indent-left: {attr}");
        assert!(attr.contains("margin-right:6.0pt"), "indent-right: {attr}");
        assert!(attr.contains("margin-top:8.0pt"), "space-before: {attr}");
        assert!(attr.contains("margin-bottom:4.0pt"), "space-after: {attr}");
        assert!(attr.contains("line-height:1.50"), "line-height: {attr}");
        // A default-styled paragraph emits no style attribute.
        assert!(
            para_style_attr(&Paragraph::default()).is_empty(),
            "default → empty"
        );
    }

    #[test]
    fn esc_escapes_all_special_chars() {
        let mut out = String::new();
        esc("a&b<c>d\"e'f", &mut out);
        assert_eq!(out, "a&amp;b&lt;c&gt;d&quot;e&#39;f");
    }

    // ── paint-order keyed pages ──────────────────────────────────────────────

    /// Page geometry + a one-image resource table shared by the paint-order
    /// tests (mirrors `positioned_page_preserves_fill_before_full_bleed_image_order`).
    fn paint_order_fixture() -> (crate::model::Section, Document) {
        use crate::model::{ImageResource, PageGeometry, ResourceTable};
        let section = Section {
            geometry: PageGeometry {
                width: 960.0,
                height: 540.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            42,
            ImageResource {
                bytes: vec![1, 2, 3],
                format: "jpeg".into(),
            },
        );
        let doc = Document {
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..Default::default()
        };
        (section, doc)
    }

    /// A framed paragraph block carrying a paint-order key.
    fn keyed_para(text: &str, y: f64, paint_order: u32) -> Block {
        Block {
            frame: Some(crate::model::Rect::new(30.0, y, 200.0, 30.0)),
            paint_order: Some(paint_order),
            ..para(text)
        }
    }

    /// The pitch-deck regression: an early text layer (painted first), a
    /// full-bleed image painted OVER it, then the final text layer. When every
    /// framed block carries a [`Block::paint_order`] key, emission follows the
    /// keys — NOT the backdrop partition — so the image lands between the two
    /// text layers instead of being forced behind everything (which used to
    /// resurrect the occluded "old" text as a visible duplicate).
    #[test]
    fn positioned_page_sorts_by_paint_order_when_all_framed_blocks_keyed() {
        use crate::model::Rect;
        let frame = Rect::new(0.0, 0.0, 960.0, 540.0);
        let page = Page {
            absolute: true,
            // `page.blocks` stays in READING order; only the keys reorder paint.
            blocks: vec![
                keyed_para("Old text", 30.0, 8),
                Block {
                    frame: Some(frame),
                    paint_order: Some(73),
                    kind: BlockKind::Image(ImageRef {
                        resource: 42,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                keyed_para("Final text", 480.0, 78),
            ],
        };
        let (section, doc) = paint_order_fixture();
        let mut html = String::new();
        html_positioned_page(&page, &section, &doc, &mut html);
        let old = html.find("Old text").expect("old text");
        let image = html.find("<img").expect("full-bleed image");
        let fin = html.find("Final text").expect("final text");
        assert!(
            old < image && image < fin,
            "keyed blocks paint in key order, image not forced to the back: {html}"
        );
    }

    /// A keyed page-fill shape still paints first when its key says so, and a
    /// full-bleed image keyed between two text layers stays between them — the
    /// sort is the keys', not the geometry's.
    #[test]
    fn positioned_page_paint_order_sort_keeps_keyed_page_fill_first() {
        use crate::model::{Rect, Shape};
        let frame = Rect::new(0.0, 0.0, 960.0, 540.0);
        let page = Page {
            absolute: true,
            blocks: vec![
                keyed_para("Layer one", 30.0, 8),
                Block {
                    frame: Some(frame),
                    paint_order: Some(1),
                    kind: BlockKind::Shape(Shape {
                        segments: vec![
                            PathSeg::Move(0.0, 0.0),
                            PathSeg::Line(960.0, 0.0),
                            PathSeg::Line(960.0, 540.0),
                            PathSeg::Close,
                        ],
                        fill: Some([0.102, 0.102, 0.18]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Block {
                    frame: Some(frame),
                    paint_order: Some(73),
                    kind: BlockKind::Image(ImageRef {
                        resource: 42,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                keyed_para("Layer two", 480.0, 78),
            ],
        };
        let (section, doc) = paint_order_fixture();
        let mut html = String::new();
        html_positioned_page(&page, &section, &doc, &mut html);
        let fill = html.find("fill=\"#1A1A2E\"").expect("page fill");
        let one = html.find("Layer one").expect("layer one");
        let image = html.find("<img").expect("full-bleed image");
        let two = html.find("Layer two").expect("layer two");
        assert!(
            fill < one && one < image && image < two,
            "stable key sort: fill < text1 < image < text2: {html}"
        );
    }

    /// Mixed pages (some framed blocks without a key) keep the legacy
    /// backdrop-first partition — the additive contract: no keys, no reorder.
    #[test]
    fn positioned_page_falls_back_to_backdrop_partition_when_a_block_is_unkeyed() {
        use crate::model::Rect;
        let frame = Rect::new(0.0, 0.0, 960.0, 540.0);
        let page = Page {
            absolute: true,
            blocks: vec![
                keyed_para("Old text", 30.0, 8),
                // The image carries NO paint_order key → legacy behaviour.
                Block {
                    frame: Some(frame),
                    kind: BlockKind::Image(ImageRef {
                        resource: 42,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                keyed_para("Final text", 480.0, 78),
            ],
        };
        let (section, doc) = paint_order_fixture();
        let mut html = String::new();
        html_positioned_page(&page, &section, &doc, &mut html);
        let old = html.find("Old text").expect("old text");
        let image = html.find("<img").expect("full-bleed image");
        let fin = html.find("Final text").expect("final text");
        assert!(
            image < old && old < fin,
            "unkeyed block → backdrop partition (image first): {html}"
        );
    }
}
