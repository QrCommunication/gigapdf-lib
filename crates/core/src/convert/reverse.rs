//! Reverse conversions: `TXT / HTML / RTF / DOCX / ODT / PPTX / XLSX / ODS → PDF`.
//!
//! Every source reduces to a list of text paragraphs (and, for slides/sheets,
//! page-break sections); [`flow_to_pdf`] lays them onto pages with the
//! [`PdfBuilder`](super::build::PdfBuilder). Office files are ZIP-of-XML, so we
//! read the relevant part (via [`super::zip::read_zip`]) and recover paragraphs
//! by replacing block-boundary tags with newlines and stripping the rest — which
//! works for both the engine's own exports and simple external files.
//!
//! This is a text-faithful conversion (all content, reading order, pagination),
//! not a pixel-perfect re-layout — the honest zero-dependency scope.

use super::build::PdfBuilder;

// ─────────────────────────────── text helpers ──────────────────────────────

/// Decode the XML/HTML entities our exporters (and common tools) emit.
pub(crate) fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let (decoded, len) = if tail.starts_with("&amp;") {
            ('&', 5)
        } else if tail.starts_with("&lt;") {
            ('<', 4)
        } else if tail.starts_with("&gt;") {
            ('>', 4)
        } else if tail.starts_with("&quot;") {
            ('"', 6)
        } else if tail.starts_with("&apos;") {
            ('\'', 6)
        } else if tail.starts_with("&#") {
            // Numeric entity &#NN; or &#xHH;
            if let Some(semi) = tail.find(';') {
                let body = &tail[2..semi];
                let code =
                    if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        body.parse::<u32>().ok()
                    };
                match code.and_then(char::from_u32) {
                    Some(c) => (c, semi + 1),
                    None => ('&', 1),
                }
            } else {
                ('&', 1)
            }
        } else {
            ('&', 1)
        };
        out.push(decoded);
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

/// Greedy word-wrap to at most `max_chars` per line (rough, char-count based).
///
/// The flow now wraps on real font metrics through the HTML renderer; this
/// stays as the unit under test for the old char-count model.
#[cfg(test)]
fn wrap(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let add = if line.is_empty() { 0 } else { 1 };
        if line.chars().count() + add + word.chars().count() > max_chars && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        // A single over-long word: hard-split it.
        if word.chars().count() > max_chars {
            for chunk in chunk_chars(word, max_chars) {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                lines.push(chunk);
            }
        } else {
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
fn chunk_chars(s: &str, n: usize) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    chars.chunks(n).map(|c| c.iter().collect()).collect()
}

// ─────────────────────────────── layout → PDF ──────────────────────────────

/// Escape text for the HTML flow below (the renderer parses real HTML).
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// Flow `sections` of paragraphs onto US-Letter pages. Each section after the
/// first starts on a new page (slides → one per slide; sheets → one per sheet).
///
/// The flow goes through the native HTML+CSS renderer, not through a base-14
/// text run: a base-14 font is WinAnsi-encoded, so every character outside
/// Latin-1 — Hebrew, Cyrillic, Greek, CJK — was dropped without a word (a
/// Hebrew tax form lost 190 of its 214 words). The renderer measures and draws
/// with real faces, wraps on real metrics and applies the bidirectional
/// algorithm. Geometry is unchanged: US-Letter, 56 pt margins, 11 pt on a 1.4
/// line height, 0.4 line between paragraphs, over-long words hard-wrapped.
pub fn flow_to_pdf(sections: &[Vec<String>]) -> Vec<u8> {
    const W: f64 = 612.0;
    const H: f64 = 792.0;
    const MARGIN: f64 = 56.0;
    const SIZE: f64 = 11.0;

    let mut html = String::with_capacity(256);
    html.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>");
    html.push_str(&format!(
        "html{{font-size:{SIZE}pt}}\
         body{{margin:0;font-family:Helvetica,Arial,sans-serif;line-height:1.4;\
         overflow-wrap:break-word}}\
         p{{margin:0 0 0.56em}}\
         .pb{{page-break-before:always}}"
    ));
    html.push_str("</style></head><body>");
    for (si, section) in sections.iter().enumerate() {
        for (pi, para) in section.iter().enumerate() {
            html.push_str(if si > 0 && pi == 0 {
                "<p class=\"pb\">"
            } else {
                "<p>"
            });
            // An empty paragraph still occupies a line box, the way a blank
            // source line did.
            if para.is_empty() {
                html.push_str("&#160;");
            } else {
                html.push_str(&escape_html(para));
            }
            html.push_str("</p>");
        }
    }
    html.push_str("</body></html>");

    let mut opts = crate::html::RenderOptions::new(W, H);
    opts.margins = crate::html::Margins::uniform(MARGIN);
    // Browser print behaviour: a line that cannot wrap onto the content area
    // is scaled onto the sheet rather than emitted past the page edge.
    opts.fit_to_page = true;
    crate::html::render_with(&html, &[], &opts)
}

// ─────────────────────────────── sources → PDF ─────────────────────────────

/// Plain text → PDF (one paragraph per line; blank lines add spacing).
pub fn txt_to_pdf(text: &str) -> Vec<u8> {
    let paras: Vec<String> = text.lines().map(|l| l.trim_end().to_string()).collect();
    flow_to_pdf(&[paras])
}

/// HTML → PDF. Renders through the native HTML+CSS engine
/// ([`crate::html::render`]) so structure and typography are preserved
/// (headings, bold/italic, colour, tables, lists, `data:` images) — US-Letter
/// portrait with 0.5in margins. External `<img src>`/web-font URLs are omitted
/// here (no host fetch on this entry point); use the host-fetch path for those.
///
/// This is the fixed-page-setup convenience. For a configurable page size
/// (named, explicit, or landscape), per-side margins, a running header/footer,
/// or host-supplied fonts/images, render through [`crate::html::render_with`]
/// with a [`RenderOptions`](crate::html::RenderOptions) — the canonical rich
/// path, exposed on the SDK as `htmlRenderWith` (and, for the common cases, via
/// the optional `options` on `htmlToPdf`).
pub fn html_to_pdf(html: &str) -> Vec<u8> {
    crate::html::render(html, &[], 612.0, 792.0, 36.0)
}

/// Office (DOCX/ODT/PPTX/XLSX/ODS/ODP/DOC/XLS/PPT) → PDF — auto-detected.
/// Delegates to [`super::office_import::office_to_pdf`], which maps the document
/// container through the rich model-based HTML/CSS renderer (styled fonts,
/// tables, images, proper layout) — **not** a text-only scrape.
/// Returns `None` for an unrecognized container.
pub fn office_to_pdf(bytes: &[u8]) -> Option<Vec<u8>> {
    super::office_import::office_to_pdf(bytes)
}

/// Phase 2 of the two-phase font flow: like [`office_to_pdf`] but also embeds the
/// `host`-supplied faces — the families [`office_needed_fonts`] reported as
/// referenced-but-unembedded, fetched by the host (Google Fonts / system) and
/// handed back so styled runs lay out with the right metrics (e.g. Carlito for a
/// Calibri reference). Faces the container embeds itself win on conflict, so this
/// never regresses a self-embedding document; `None` for an unrecognized archive.
///
/// Delegates to [`super::office_import::office_to_pdf_with_fonts`].
pub fn office_to_pdf_with_fonts(
    bytes: &[u8],
    host: &[crate::html::ProvidedFont],
) -> Option<Vec<u8>> {
    super::office_import::office_to_pdf_with_fonts(bytes, host)
}

/// The Google/system fonts an Office container **references but doesn't embed** —
/// the two-phase host fetch list for [`office_to_pdf`] (so referenced families
/// lay out with the right metrics). Fonts the container embeds itself, and the
/// base-14 standards, are excluded. `None` for an unrecognized archive. Mirrors
/// [`crate::html::needed_fonts`] for the Office path.
pub fn office_needed_fonts(bytes: &[u8]) -> Option<Vec<crate::html::FontRequest>> {
    super::office_import::office_needed_fonts(bytes)
}

// ─────────────────────────────── image → PDF ───────────────────────────────

/// A raster image (PNG / JPEG / GIF / WebP / AVIF) → a one-page PDF, the image
/// centred on an A4 portrait page and scaled to fit (preserving aspect, never
/// upscaled past 1:1). `None` if the bytes are not a recognized image.
///
/// PNG and JPEG embed directly (the PDF `/Image` XObject path takes them as-is —
/// JPEG verbatim via `/DCTDecode`, PNG decoded to a Flate colour stream + soft
/// mask). GIF / WebP / AVIF are **transcoded to PNG** first
/// ([`gif`](crate::raster::gif) / [`webp`](crate::raster::webp) /
/// [`avif`](crate::raster::avif) decode → [`encode_png`](crate::raster::png::encode_png)),
/// because the embedder only writes PNG/JPEG XObjects. Every step is pure Rust —
/// no third-party image library.
pub fn image_to_pdf(bytes: &[u8]) -> Option<Vec<u8>> {
    // Multi-page TIFF: one PDF page per IFD, each carrying its own
    // PNG-transcoded image — pages are never silently dropped. Single-page
    // input takes the regular path below.
    if let Some(pages) = crate::content::image::decode_tiff_pages(bytes) {
        if pages.len() > 1 {
            let geom = crate::model::PageGeometry::default();
            let mut builder = PdfBuilder::new();
            for _ in &pages {
                builder.add_page(geom.width, geom.height);
            }
            let mut doc = crate::Document::open(&builder.finish()).ok()?;
            for (i, (w, h, rgba)) in pages.iter().enumerate() {
                let png = crate::raster::png::encode_png(*w, *h, rgba);
                let (x, y, draw_w, draw_h) = fit_image_on_a4(*w, *h);
                doc.add_image((i + 1) as u32, &png, x, y, draw_w, draw_h, 1.0)
                    .ok()?;
            }
            return Some(doc.save());
        }
    }

    // Reduce any input to embeddable PNG/JPEG bytes + pixel dimensions.
    let (embed, w_px, h_px) = embeddable_image(bytes)?;
    let (x, y, draw_w, draw_h) = fit_image_on_a4(w_px, h_px);

    // Build a blank one-page PDF, then embed the image as a real XObject.
    let geom = crate::model::PageGeometry::default();
    let mut builder = PdfBuilder::new();
    builder.add_page(geom.width, geom.height);
    let mut doc = crate::Document::open(&builder.finish()).ok()?;
    doc.add_image(1, &embed, x, y, draw_w, draw_h, 1.0).ok()?;
    Some(doc.save())
}

/// Placement of an image centred on an A4 portrait page's content box
/// (aspect preserved, never upscaled past 1:1; PDF user space is bottom-up).
/// Returns `(x, y, draw_w, draw_h)`.
fn fit_image_on_a4(w_px: u32, h_px: u32) -> (f64, f64, f64, f64) {
    use crate::model::{Margins, PageGeometry};

    let (iw, ih) = (w_px.max(1) as f64, h_px.max(1) as f64);
    let geom = PageGeometry::default();
    let Margins {
        top,
        right,
        bottom,
        left,
    } = geom.margins;
    let avail_w = (geom.width - left - right).max(1.0);
    let avail_h = (geom.height - top - bottom).max(1.0);
    let scale = (avail_w / iw).min(avail_h / ih).min(1.0);
    let (draw_w, draw_h) = (iw * scale, ih * scale);
    // Centre horizontally, and place the image's lower-left so it is
    // vertically centred in the content area.
    let x = left + (avail_w - draw_w) / 2.0;
    let y = bottom + (avail_h - draw_h) / 2.0;
    (x, y, draw_w, draw_h)
}

/// Coerce a raster image to bytes the PDF image embedder accepts (PNG or JPEG)
/// plus its pixel size. `None` for unrecognized bytes.
///
/// * **JPEG** passes through untouched (embedded verbatim under `/DCTDecode`).
/// * **PNG** passes through untouched: the embedder ([`crate::content::image`])
///   fully decodes it to RGBA (any colour type, bit depth 1–16, interlaced)
///   and splits it into an RGB stream + alpha soft-mask, so transparency is
///   preserved for every PNG variant.
/// * **GIF / WebP / AVIF / TIFF** are decoded to RGBA and re-encoded as an RGBA
///   PNG (colour type 6), keeping any alpha channel intact for the soft-mask
///   path.
///
/// Exposed `pub(crate)` so the image-watermark path
/// ([`Document::add_image_watermark`](crate::Document::add_image_watermark)) can
/// accept the same input formats this conversion does, without duplicating
/// the format-detect/transcode logic or the raster decoders.
pub(crate) fn embeddable_image(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    // PNG and JPEG are accepted by the embedder directly — read dimensions
    // from the header.
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let (w, h, _) = super::import::image_dimensions(bytes)?;
        return Some((bytes.to_vec(), w, h));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let (w, h, _) = super::import::image_dimensions(bytes)?;
        return Some((bytes.to_vec(), w, h));
    }
    // GIF / WebP / AVIF / TIFF: decode to RGBA, then re-encode as an RGBA
    // (type 6) PNG so the embedder keeps the alpha channel as a soft mask.
    let (w, h, rgba) = crate::raster::gif::decode_gif(bytes)
        .or_else(|| crate::raster::webp::decode_webp(bytes))
        .or_else(|| crate::raster::avif::decode_avif(bytes))
        .or_else(|| crate::content::image::decode_tiff_rgba(bytes))?;
    Some((crate::raster::png::encode_png(w, h, &rgba), w, h))
}

// ─────────────────────────────── RTF (both ways) ───────────────────────────

/// Escape a string for an RTF body (`\`, `{`, `}` and non-ASCII via `\uN?`).
fn rtf_escape(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            c if (c as u32) < 0x80 => out.push(c),
            c => {
                // RTF \uN uses signed UTF-16 code units + ASCII fallback chars.
                let mut encoded = [0u16; 2];
                c.encode_utf16(&mut encoded);
                for unit in encoded.into_iter().take(c.len_utf16()) {
                    let signed = (unit as i16) as i32;
                    out.push_str(&format!("\\u{signed}?"));
                }
            }
        }
    }
}

/// Export paragraphs to an RTF document.
pub fn to_rtf(paragraphs: &[String]) -> Vec<u8> {
    let mut s = String::from("{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0 Helvetica;}}\\fs22\n");
    for (i, para) in paragraphs.iter().enumerate() {
        if i > 0 {
            s.push_str("\\par\n");
        }
        rtf_escape(para, &mut s);
    }
    s.push_str("}\n");
    s.into_bytes()
}

// ─────────────────────────────── model → RTF ───────────────────────────────

use super::style::Generic;
use crate::model::{
    Block, BlockKind, CharStyle, Document, Heading, ImageRef, Inline, LinkTarget, List, ListMarker,
    Paragraph, ResourceTable, Table,
};

/// Serialize a unified [`Document`] to *rich* RTF with real paragraph breaks and
/// character styling (bold/italic/underline/strike/size/colour/font), plus
/// structural fidelity:
///
/// * **Tables** become real `\trowd … \cellxN … \cell … \row` grids (column
///   right-edges derived from [`Table::col_widths`] in twips), not tab lines.
/// * **Lists** emit ordered vs unordered markers with per-level indentation and
///   running counters (`1.`, `a.`, `i.`, `•`), honouring [`List::ordered`] /
///   [`List::marker`] and each item's nesting [`ListItem::level`].
/// * **Images** ([`BlockKind::Image`]) interned in [`Document::resources`] emit a
///   `{\pict …}` group — `\pngblip` for PNG, `\jpegblip` for JPEG, with
///   `\picwgoal`/`\pichgoal` from the block's placement frame when set (else
///   the pixel size) and a hex payload. `ImageRef.alt` becomes the standard
///   `Description` shape property and survives re-import. GIF / WebP / AVIF are
///   transcoded to PNG first, then emitted as `\pngblip`.
/// * **Hyperlinks** ([`Inline::Link`]) emit
///   `{\field{\*\fldinst HYPERLINK "url"}{\fldrslt <styled children>}}` for an
///   external URL / page jump, or `HYPERLINK \l "name"` (the local-jump
///   switch) for a named in-document anchor — the form the RTF importer
///   ([`super::rtf::rtf_to_model`]) reads back (anchors round-trip as a plain
///   `HYPERLINK` target, a known importer limitation).
/// * **Footnotes** ([`Inline::FootnoteRef`]) resolved against
///   [`Document::footnotes`] emit the standard auto-numbered
///   `{\super\chftn}{\footnote …}` construct; a dangling reference (no
///   matching id) emits nothing.
/// * **Paragraph direction** (`ParagraphStyle::direction`) emits `\rtlpar` for
///   [`Direction::Rtl`](crate::model::Direction::Rtl); unset/`Ltr` paragraphs
///   emit nothing (byte-identical to before this field existed).
pub fn rtf_from_model(doc: &Document) -> Vec<u8> {
    // Collect the distinct run colours into the RTF colour table; runs reference
    // a colour by 1-based index (`\cfN`).
    let mut colors: Vec<[u8; 3]> = Vec::new();
    collect_colors(doc, &mut colors);

    let mut color_tbl = String::from("{\\colortbl;");
    for c in &colors {
        color_tbl.push_str(&format!("\\red{}\\green{}\\blue{};", c[0], c[1], c[2]));
    }
    color_tbl.push('}');

    // Collect the distinct run font families into the RTF font table. Slot `\f0`
    // is the default (Helvetica); each named family gets a 1-based `\fN` slot
    // (following the default) that runs select via `\fN` in `rtf_char_controls`.
    let mut fonts: Vec<(String, Generic)> = Vec::new();
    collect_fonts(doc, &mut fonts);

    let mut font_tbl = String::from("{\\fonttbl{\\f0 Helvetica;}");
    for (i, (name, generic)) in fonts.iter().enumerate() {
        let mut esc = String::new();
        rtf_escape(name, &mut esc);
        font_tbl.push_str(&format!(
            "{{\\f{}{} {esc};}}",
            i + 1,
            rtf_font_class(*generic)
        ));
    }
    font_tbl.push('}');

    let mut s = format!("{{\\rtf1\\ansi\\deff0{font_tbl}{color_tbl}\\fs22\n");
    let mut first = true;
    rtf_blocks_from_model(
        &collect_blocks(doc),
        &colors,
        &fonts,
        &doc.resources,
        &doc.footnotes,
        &mut first,
        &mut s,
    );
    s.push_str("}\n");
    s.into_bytes()
}

/// All top-level blocks across the document's sections/pages (header first,
/// footer last) flattened into one sequence.
fn collect_blocks(doc: &Document) -> Vec<Block> {
    let mut out = Vec::new();
    if let Some(h) = doc.sections.first().and_then(|s| s.header.as_ref()) {
        out.extend(h.iter().cloned());
    }
    for section in &doc.sections {
        for page in &section.pages {
            out.extend(page.blocks.iter().cloned());
        }
    }
    if let Some(f) = doc.sections.first().and_then(|s| s.footer.as_ref()) {
        out.extend(f.iter().cloned());
    }
    out
}

fn collect_colors(doc: &Document, colors: &mut Vec<[u8; 3]>) {
    for b in collect_blocks(doc) {
        collect_block_colors(&b, colors);
    }
}

fn collect_block_colors(block: &Block, colors: &mut Vec<[u8; 3]>) {
    match &block.kind {
        BlockKind::Paragraph(p) => collect_para_colors(p, colors),
        BlockKind::Heading(h) => collect_para_colors(&h.para, colors),
        BlockKind::List(list) => {
            for item in &list.items {
                for b in &item.blocks {
                    collect_block_colors(b, colors);
                }
            }
        }
        BlockKind::Table(table) => {
            for row in &table.rows {
                for cell in &row.cells {
                    for b in &cell.blocks {
                        collect_block_colors(b, colors);
                    }
                }
            }
        }
        BlockKind::TextBox(tb) => {
            for b in &tb.blocks {
                collect_block_colors(b, colors);
            }
        }
        BlockKind::Blockquote(bq) => {
            for b in &bq.blocks {
                collect_block_colors(b, colors);
            }
        }
        // Code blocks render in the default colour; rules carry none.
        _ => {}
    }
}

fn collect_para_colors(para: &Paragraph, colors: &mut Vec<[u8; 3]>) {
    for r in &para.runs {
        collect_inline_colors(r, colors);
    }
}

fn collect_inline_colors(inline: &Inline, colors: &mut Vec<[u8; 3]>) {
    match inline {
        Inline::Run(run) => {
            // Both the text colour (`\cf`) and the highlight colour (`\highlight`)
            // reference the shared colour table, so register both.
            for c in [rtf_run_color(&run.style), rtf_run_highlight(&run.style)]
                .into_iter()
                .flatten()
            {
                if !colors.contains(&c) {
                    colors.push(c);
                }
            }
        }
        Inline::Link { children, .. } => {
            for c in children {
                collect_inline_colors(c, colors);
            }
        }
        _ => {}
    }
}

/// Collect the distinct run font families across the document, mirroring
/// [`collect_colors`]. Each family is recorded once — keyed by its display name,
/// with the first-seen [`Generic`] class — so the font table lists every
/// referenced family exactly once. Runs with an empty family stay on the default
/// (`\f0`) and contribute nothing here.
fn collect_fonts(doc: &Document, fonts: &mut Vec<(String, Generic)>) {
    for b in collect_blocks(doc) {
        collect_block_fonts(&b, fonts);
    }
}

fn collect_block_fonts(block: &Block, fonts: &mut Vec<(String, Generic)>) {
    match &block.kind {
        BlockKind::Paragraph(p) => collect_para_fonts(p, fonts),
        BlockKind::Heading(h) => collect_para_fonts(&h.para, fonts),
        BlockKind::List(list) => {
            for item in &list.items {
                for b in &item.blocks {
                    collect_block_fonts(b, fonts);
                }
            }
        }
        BlockKind::Table(table) => {
            for row in &table.rows {
                for cell in &row.cells {
                    for b in &cell.blocks {
                        collect_block_fonts(b, fonts);
                    }
                }
            }
        }
        BlockKind::TextBox(tb) => {
            for b in &tb.blocks {
                collect_block_fonts(b, fonts);
            }
        }
        BlockKind::Blockquote(bq) => {
            for b in &bq.blocks {
                collect_block_fonts(b, fonts);
            }
        }
        // Sheets/code blocks render as plain (font-less) lines; rules and images
        // carry no run styling — matching `collect_block_colors`' coverage.
        _ => {}
    }
}

fn collect_para_fonts(para: &Paragraph, fonts: &mut Vec<(String, Generic)>) {
    for r in &para.runs {
        collect_inline_fonts(r, fonts);
    }
}

fn collect_inline_fonts(inline: &Inline, fonts: &mut Vec<(String, Generic)>) {
    match inline {
        Inline::Run(run) => {
            let family = &run.style.family;
            if !family.is_empty() && !fonts.iter().any(|(name, _)| name == family) {
                fonts.push((family.clone(), run.style.generic));
            }
        }
        Inline::Link { children, .. } => {
            for c in children {
                collect_inline_fonts(c, fonts);
            }
        }
        _ => {}
    }
}

/// A run's colour as an RGB byte triple, when set and not (near-)black.
fn rtf_run_color(style: &CharStyle) -> Option<[u8; 3]> {
    match style.color {
        Some([r, g, b]) if r > 0.02 || g > 0.02 || b > 0.02 => {
            let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
            Some([q(r), q(g), q(b)])
        }
        _ => None,
    }
}

/// A run's highlight / background as an RGB byte triple, when set. Any colour is
/// honoured (a dark highlight is valid), unlike the near-black guard on the text
/// colour. `None` ⇒ the run carries no highlight.
fn rtf_run_highlight(style: &CharStyle) -> Option<[u8; 3]> {
    style.background.map(|[r, g, b]| {
        let q = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
        [q(r), q(g), q(b)]
    })
}

/// The RTF font-family class control word for a generic class: `\froman` (serif),
/// `\fswiss` (sans-serif), `\fmodern` (monospace). [`Generic`] is total (always
/// one of these three), so the importer's other classes (`\fnil`, `\fscript`…)
/// are never needed on export.
fn rtf_font_class(generic: Generic) -> &'static str {
    match generic {
        Generic::Serif => "\\froman",
        Generic::Sans => "\\fswiss",
        Generic::Mono => "\\fmodern",
    }
}

fn rtf_blocks_from_model(
    blocks: &[Block],
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    first: &mut bool,
    out: &mut String,
) {
    for b in blocks {
        rtf_block_from_model(b, colors, fonts, res, footnotes, first, out);
    }
}

fn rtf_block_from_model(
    block: &Block,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    first: &mut bool,
    out: &mut String,
) {
    match &block.kind {
        BlockKind::Paragraph(p) => {
            rtf_para_from_model(p, colors, fonts, res, footnotes, false, first, out)
        }
        BlockKind::Heading(h) => rtf_heading_from_model(h, colors, fonts, footnotes, first, out),
        BlockKind::List(list) => {
            rtf_list_from_model(list, colors, fonts, res, footnotes, first, out)
        }
        BlockKind::Table(table) => {
            rtf_table_from_model(table, colors, fonts, res, footnotes, first, out)
        }
        BlockKind::TextBox(tb) => {
            rtf_blocks_from_model(&tb.blocks, colors, fonts, res, footnotes, first, out)
        }
        BlockKind::Sheet(sb) => {
            for sheet in &sb.sheets {
                for row in &sheet.rows {
                    let line = row
                        .cells
                        .iter()
                        .map(|c| match &c.value {
                            crate::model::CellValue::Empty => String::new(),
                            crate::model::CellValue::Text(t) => t.clone(),
                            crate::model::CellValue::Number(n) => crate::content::num(*n),
                            crate::model::CellValue::Bool(b) => {
                                if *b { "TRUE" } else { "FALSE" }.to_string()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\t");
                    rtf_plain_line(&line, first, out);
                }
            }
        }
        BlockKind::Slide(sb) => {
            for slide in &sb.slides {
                for ph in &slide.placeholders {
                    rtf_block_from_model(&ph.block, colors, fonts, res, footnotes, first, out);
                }
                for shape in &slide.shapes {
                    rtf_block_from_model(shape, colors, fonts, res, footnotes, first, out);
                }
            }
        }
        BlockKind::CodeBlock(cb) => {
            // One verbatim line per source line (preformatted text).
            for line in cb.code.split('\n') {
                rtf_plain_line(line, first, out);
            }
        }
        BlockKind::Blockquote(bq) => {
            // Set the quote off with a left indent; render its blocks inside it.
            rtf_par_sep(first, out);
            out.push_str("{\\li360 ");
            let mut inner_first = true;
            rtf_blocks_from_model(
                &bq.blocks,
                colors,
                fonts,
                res,
                footnotes,
                &mut inner_first,
                out,
            );
            out.push('}');
        }
        BlockKind::HorizontalRule => {
            // A paragraph carrying a bottom border renders as a horizontal rule.
            rtf_par_sep(first, out);
            out.push_str("{\\pard\\brdrb\\brdrs\\brdrw10\\par}");
        }
        // A block-level image emits a `\pict` group (PNG/JPEG only); its
        // placement frame, when set, drives the display goals. A Shape's
        // vector geometry has no portable RTF mapping and is dropped.
        BlockKind::Image(img) => rtf_image_from_model(img, block.frame.as_ref(), res, first, out),
        BlockKind::Shape(_) => {}
    }
}

fn rtf_par_sep(first: &mut bool, out: &mut String) {
    if *first {
        *first = false;
    } else {
        out.push_str("\\par\n");
    }
}

fn rtf_plain_line(text: &str, first: &mut bool, out: &mut String) {
    rtf_par_sep(first, out);
    rtf_escape(text, out);
}

// `colors`/`fonts`/`res`/`footnotes` are the same read-only, document-wide
// tables every sibling `rtf_*_from_model` function threads through (all at or
// under the 7-argument default); `force_bold` (heading/table-cell callers)
// is what tips this one specific function to 8. Bundling the four tables into
// a context struct would ripple through every call site in this file for a
// purely stylistic gain, so the threshold is waived here instead.
#[allow(clippy::too_many_arguments)]
fn rtf_para_from_model(
    para: &Paragraph,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    force_bold: bool,
    first: &mut bool,
    out: &mut String,
) {
    rtf_par_sep(first, out);
    // `\rtlpar` — right-to-left paragraph flow. `Ltr`/unset emits nothing, so
    // paragraphs that never set a direction serialize exactly as before.
    if para.style.direction == Some(crate::model::Direction::Rtl) {
        out.push_str("\\rtlpar ");
    }
    // Paragraph alignment control word.
    match para.style.align {
        crate::model::Align::Left => {}
        crate::model::Align::Center => out.push_str("\\qc "),
        crate::model::Align::Right => out.push_str("\\qr "),
        crate::model::Align::Justify => out.push_str("\\qj "),
    }
    for r in &para.runs {
        rtf_inline_from_model(r, colors, fonts, res, footnotes, force_bold, out);
    }
}

fn rtf_inline_from_model(
    inline: &Inline,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    force_bold: bool,
    out: &mut String,
) {
    match inline {
        Inline::Run(run) => {
            if run.text.is_empty() {
                return;
            }
            out.push('{');
            rtf_char_controls(&run.style, colors, fonts, force_bold, out);
            rtf_escape(&run.text, out);
            out.push('}');
        }
        Inline::LineBreak => out.push_str("\\line "),
        // An inline image emits its own `\pict` group inline (PNG/JPEG only);
        // inline placement has no frame, so its pixel size drives the goals.
        Inline::Image(img) => {
            let mut sink = true; // a `\pict` carries no paragraph separator
            rtf_image_from_model(img, None, res, &mut sink, out);
        }
        // A hyperlink lowers to an RTF field whose `\fldinst` carries the
        // `HYPERLINK "url"` target (`\l "name"` for a named in-document anchor)
        // and whose `\fldrslt` holds the styled visible children — mirroring
        // the form the RTF importer reads back.
        Inline::Link { href, children } => {
            let (switch, target) = match href {
                LinkTarget::Url(u) => ("", u.clone()),
                // No portable RTF for an internal page jump → emit a fragment
                // anchor so the link is at least preserved as a field target.
                LinkTarget::Page(p) => ("", format!("#page{}", p + 1)),
                // `\l` is RTF's local-jump field switch — the canonical way to
                // target a named in-document anchor/bookmark. The importer's
                // `HYPERLINK` miner does not currently special-case it, so
                // this round-trips as `LinkTarget::Url(name)` rather than
                // `LinkTarget::Anchor(name)` — an importer limitation, not
                // something export can paper over.
                LinkTarget::Anchor(a) => ("\\l ", a.clone()),
                // A raw action summary has no RTF equivalent (empty target).
                LinkTarget::Other(_) => ("", String::new()),
            };
            out.push_str("{\\field{\\*\\fldinst HYPERLINK ");
            out.push_str(switch);
            out.push('"');
            rtf_escape(&target, out);
            out.push_str("\"}{\\fldrslt ");
            for c in children {
                rtf_inline_from_model(c, colors, fonts, res, footnotes, force_bold, out);
            }
            out.push_str("}}");
        }
        // A comment anchor carries no body and has no plain-RTF representation;
        // it emits nothing (comments degrade gracefully on RTF export).
        Inline::CommentRef { .. } => {}
        // A footnote reference resolved against `Document::footnotes` emits
        // the standard auto-numbered `{\super\chftn}{\footnote …}` construct;
        // a dangling id (no matching note) emits nothing, as before.
        Inline::FootnoteRef { id } => {
            if let Some(note) = footnotes.iter().find(|f| &f.id == id) {
                rtf_footnote_from_model(note, colors, fonts, res, footnotes, out);
            }
        }
    }
}

/// Emit `{\footnote …}` for a resolved [`Footnote`](crate::model::Footnote): a
/// superscript `\chftn` marker (for readers that render the destination
/// inline) followed by the standard auto-numbered footnote destination the
/// RTF importer ([`super::rtf::rtf_to_model`]) recovers back into
/// `Document::footnotes` plus a matching `Inline::FootnoteRef` — RTF
/// footnotes are always auto-numbered by position, so the reimported id is
/// the note's sequential position, not necessarily [`Footnote::id`] verbatim.
///
/// The body reuses the run/paragraph emission helpers (so styled text
/// round-trips) for `Paragraph`/`Heading` blocks; any other block kind (list,
/// table, image, …) flattens to its plain unstyled text — footnote bodies are
/// simple notes, not full documents.
fn rtf_footnote_from_model(
    note: &crate::model::Footnote,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    out: &mut String,
) {
    out.push_str("{\\super\\chftn}{\\footnote\\pard\\plain {\\super\\chftn} ");
    let mut first_para = true;
    for b in &note.blocks {
        match &b.kind {
            BlockKind::Paragraph(p) => {
                if first_para {
                    first_para = false;
                } else {
                    out.push_str("\\par ");
                }
                for r in &p.runs {
                    rtf_inline_from_model(r, colors, fonts, res, footnotes, false, out);
                }
            }
            BlockKind::Heading(h) => {
                if first_para {
                    first_para = false;
                } else {
                    out.push_str("\\par ");
                }
                for r in &h.para.runs {
                    rtf_inline_from_model(r, colors, fonts, res, footnotes, true, out);
                }
            }
            other => {
                let mut text = String::new();
                footnote_plain_text_block(other, &mut text);
                if !text.is_empty() {
                    if first_para {
                        first_para = false;
                    } else {
                        out.push_str("\\par ");
                    }
                    rtf_escape(&text, out);
                }
            }
        }
    }
    out.push('}');
}

/// Plain-text fallback for a footnote-body block that is not a
/// `Paragraph`/`Heading` (list/table/text-box/blockquote containers recurse
/// into their own paragraphs; images/shapes/rules/sheets/slides/code
/// contribute nothing), used only by [`rtf_footnote_from_model`].
fn footnote_plain_text_block(kind: &BlockKind, out: &mut String) {
    match kind {
        BlockKind::Paragraph(p) => footnote_plain_text_inlines(&p.runs, out),
        BlockKind::Heading(h) => footnote_plain_text_inlines(&h.para.runs, out),
        BlockKind::List(list) => {
            for item in &list.items {
                for b in &item.blocks {
                    footnote_plain_text_block(&b.kind, out);
                }
            }
        }
        BlockKind::Table(table) => {
            for row in &table.rows {
                for cell in &row.cells {
                    for b in &cell.blocks {
                        footnote_plain_text_block(&b.kind, out);
                    }
                }
            }
        }
        BlockKind::TextBox(tb) => {
            for b in &tb.blocks {
                footnote_plain_text_block(&b.kind, out);
            }
        }
        BlockKind::Blockquote(bq) => {
            for b in &bq.blocks {
                footnote_plain_text_block(&b.kind, out);
            }
        }
        _ => {}
    }
}

/// Plain-text concatenation of a run list — no character styling — for
/// [`footnote_plain_text_block`].
fn footnote_plain_text_inlines(runs: &[Inline], out: &mut String) {
    for r in runs {
        match r {
            Inline::Run(run) => out.push_str(&run.text),
            Inline::Link { children, .. } => footnote_plain_text_inlines(children, out),
            _ => {}
        }
    }
}

/// RTF character control words for a run, opening a styled group.
fn rtf_char_controls(
    style: &CharStyle,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    force_bold: bool,
    out: &mut String,
) {
    // Font selection: a named family selects its `\fN` table slot (slot 0 is the
    // default Helvetica, so an empty family — or one absent from the table —
    // emits no `\f` and inherits the default), mirroring the `\cf` guard below.
    if !style.family.is_empty() {
        if let Some(idx) = fonts.iter().position(|(name, _)| name == &style.family) {
            out.push_str(&format!("\\f{}", idx + 1)); // 1-based (0 = default)
        }
    }
    if style.bold || force_bold {
        out.push_str("\\b");
    }
    if style.italic {
        out.push_str("\\i");
    }
    if style.underline {
        out.push_str("\\ul");
    }
    if style.strike {
        out.push_str("\\strike");
    }
    if style.size_pt > 0.0 {
        // RTF font size is in half-points.
        out.push_str(&format!(
            "\\fs{}",
            (style.size_pt * 2.0).round().max(1.0) as i64
        ));
    }
    if let Some(c) = rtf_run_color(style) {
        if let Some(idx) = colors.iter().position(|x| *x == c) {
            out.push_str(&format!("\\cf{}", idx + 1)); // 1-based (0 = default)
        }
    }
    // Run highlight → `\highlightN` (N = 1-based colour-table index), the RTF
    // text-highlight control word — the inverse of an importer's highlight read.
    // Omitted entirely when the run has no background, so plain runs are unchanged.
    if let Some(c) = rtf_run_highlight(style) {
        if let Some(idx) = colors.iter().position(|x| *x == c) {
            out.push_str(&format!("\\highlight{}", idx + 1));
        }
    }
    out.push(' ');
}

fn rtf_heading_from_model(
    h: &Heading,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    footnotes: &[crate::model::Footnote],
    first: &mut bool,
    out: &mut String,
) {
    // Headings render bold; the level is conveyed by the bold styling + text.
    // A heading never contains images, so an empty resource table suffices.
    rtf_para_from_model(
        &h.para,
        colors,
        fonts,
        &ResourceTable::default(),
        footnotes,
        true,
        first,
        out,
    );
}

/// Width (in twips) of one nesting level's left indent. 360 twips = 0.25 inch,
/// the customary RTF list indent step.
const RTF_LIST_INDENT: i64 = 360;

/// Emit a list as ordered/unordered items with per-level indentation and running
/// counters. Each item is its own `\pard` paragraph: the marker (a bullet for an
/// unordered list, the running ordinal for an ordered one) is followed by the
/// item's first-paragraph runs; any further blocks of the item render nested.
fn rtf_list_from_model(
    list: &List,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    first: &mut bool,
    out: &mut String,
) {
    // Per-level 1-based counters for ordered lists; reset when a deeper level is
    // re-entered (so a sub-list restarts at 1 / a / i …).
    let mut counters: Vec<u64> = Vec::new();
    for item in &list.items {
        let level = item.level as usize;
        if counters.len() <= level {
            counters.resize(level + 1, 0);
        } else {
            // Re-entering this level: drop any deeper counters so nested lists
            // restart on their next descent.
            counters.truncate(level + 1);
        }
        counters[level] += 1;

        // The marker text: a bullet for unordered, else the formatted ordinal.
        let marker = if list.ordered {
            format!(
                "{}.\\tab ",
                ordered_marker(list.marker, level, counters[level])
            )
        } else {
            // `\bullet` is the RTF bullet glyph control word; a tab follows it so
            // the text aligns past the marker.
            "\\bullet\\tab ".to_string()
        };

        let indent = RTF_LIST_INDENT * (level as i64 + 1);
        for (i, b) in item.blocks.iter().enumerate() {
            if i == 0 {
                if let BlockKind::Paragraph(p) = &b.kind {
                    rtf_par_sep(first, out);
                    // `\fi-NNN` pulls the marker into the hanging indent so wrapped
                    // lines align under the text, not the marker.
                    out.push_str(&format!(
                        "\\pard\\li{indent}\\fi-{RTF_LIST_INDENT} {marker}"
                    ));
                    for r in &p.runs {
                        rtf_inline_from_model(r, colors, fonts, res, footnotes, false, out);
                    }
                    continue;
                }
            }
            // Non-paragraph leading block, or trailing blocks of the item.
            rtf_block_from_model(b, colors, fonts, res, footnotes, first, out);
        }
    }
    // Reset paragraph defaults after the list so following blocks are not
    // indented by the trailing `\li`/`\fi`.
    out.push_str("\\pard ");
}

/// The marker glyph for an ordered list at a given depth: cycle decimal →
/// lower-alpha → lower-roman by nesting level (matching common word-processor
/// defaults), unless [`ListMarker`] pins an explicit style.
fn ordered_marker(marker: ListMarker, level: usize, n: u64) -> String {
    let style = match marker {
        ListMarker::Decimal => OrderedStyle::Decimal,
        ListMarker::LowerAlpha => OrderedStyle::LowerAlpha,
        ListMarker::UpperAlpha => OrderedStyle::UpperAlpha,
        ListMarker::LowerRoman => OrderedStyle::LowerRoman,
        ListMarker::UpperRoman => OrderedStyle::UpperRoman,
        // A bullet marker on an `ordered` list is contradictory; fall back to the
        // by-depth cycle so the running number is still meaningful.
        ListMarker::Bullet(_) => match level % 3 {
            0 => OrderedStyle::Decimal,
            1 => OrderedStyle::LowerAlpha,
            _ => OrderedStyle::LowerRoman,
        },
    };
    style.format(n)
}

#[derive(Clone, Copy)]
enum OrderedStyle {
    Decimal,
    LowerAlpha,
    UpperAlpha,
    LowerRoman,
    UpperRoman,
}

impl OrderedStyle {
    fn format(self, n: u64) -> String {
        match self {
            OrderedStyle::Decimal => n.to_string(),
            OrderedStyle::LowerAlpha => alpha(n, false),
            OrderedStyle::UpperAlpha => alpha(n, true),
            OrderedStyle::LowerRoman => roman(n, false),
            OrderedStyle::UpperRoman => roman(n, true),
        }
    }
}

/// Spreadsheet-style base-26 letters: 1→a, 26→z, 27→aa, …
fn alpha(mut n: u64, upper: bool) -> String {
    if n == 0 {
        return "0".to_string();
    }
    let base = if upper { b'A' } else { b'a' };
    let mut buf = Vec::new();
    while n > 0 {
        let rem = ((n - 1) % 26) as u8;
        buf.push(base + rem);
        n = (n - 1) / 26;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

/// Roman numerals for 1..=3999; outside that range falls back to decimal.
fn roman(n: u64, upper: bool) -> String {
    if n == 0 || n > 3999 {
        return n.to_string();
    }
    const VALS: [(u64, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut n = n;
    let mut s = String::new();
    for (v, sym) in VALS {
        while n >= v {
            s.push_str(sym);
            n -= v;
        }
    }
    if upper {
        s.to_ascii_uppercase()
    } else {
        s
    }
}

/// Emit a table as a real RTF row grid: each row is a `\trowd` definition listing
/// the cumulative right edges (`\cellxN`, twips), then each cell's paragraphs
/// terminated by `\cell`, closed by `\row`.
fn rtf_table_from_model(
    table: &Table,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    first: &mut bool,
    out: &mut String,
) {
    rtf_par_sep(first, out);
    for row in &table.rows {
        let n = row.cells.len();
        if n == 0 {
            continue;
        }
        // Cumulative right-edge boundaries (twips) for `\cellxN`. Use the model
        // column widths (points → twips) when present, else a uniform fallback so
        // the grid is still well-formed for readers that need the boundaries.
        let edges = cell_edges(&table.col_widths, n);

        out.push_str("\\trowd\\trgaph108");
        for e in &edges {
            out.push_str(&format!("\\cellx{e}"));
        }
        out.push('\n');

        for cell in &row.cells {
            // Each cell's block content, then the `\cell` terminator. Cells flow
            // their paragraphs; a `\par` between them keeps multi-paragraph cells
            // readable (RTF readers treat intra-cell `\par` as a line break).
            let mut cell_first = true;
            for b in &cell.blocks {
                rtf_cell_block(b, colors, fonts, res, footnotes, &mut cell_first, out);
            }
            out.push_str("\\cell ");
        }
        out.push_str("\\row\n");
    }
    // Close the table context for following blocks.
    out.push_str("\\pard ");
}

/// Render one block inside a table cell. Paragraphs/headings emit their runs
/// inline (no leading `\pard` so the cell's text flows); richer blocks recurse.
fn rtf_cell_block(
    block: &Block,
    colors: &[[u8; 3]],
    fonts: &[(String, Generic)],
    res: &ResourceTable,
    footnotes: &[crate::model::Footnote],
    cell_first: &mut bool,
    out: &mut String,
) {
    match &block.kind {
        BlockKind::Paragraph(p) => {
            if *cell_first {
                *cell_first = false;
            } else {
                out.push_str("\\par ");
            }
            for r in &p.runs {
                rtf_inline_from_model(r, colors, fonts, res, footnotes, false, out);
            }
        }
        BlockKind::Heading(h) => {
            if *cell_first {
                *cell_first = false;
            } else {
                out.push_str("\\par ");
            }
            for r in &h.para.runs {
                rtf_inline_from_model(r, colors, fonts, res, footnotes, true, out);
            }
        }
        // Any other block kind (nested list/table/image…) renders via the general
        // emitter; its own separators apply within the cell.
        other => {
            let mut inner_first = !*cell_first;
            rtf_block_from_model(
                &Block {
                    kind: other.clone(),
                    ..Block::default()
                },
                colors,
                fonts,
                res,
                footnotes,
                &mut inner_first,
                out,
            );
            *cell_first = false;
        }
    }
}

/// Cumulative right-edge boundaries (twips) for `n` cells. Maps each
/// [`Table::col_widths`] entry (points) to twips and accumulates; when widths are
/// missing/short, the remaining columns split a default 9360-twip (6.5") content
/// width evenly so the grid stays well-formed.
fn cell_edges(col_widths: &[f64], n: usize) -> Vec<i64> {
    // 6.5 inch (9360-twip) usable content width, split across unspecified columns.
    const DEFAULT_CONTENT_TWIPS: i64 = 9360;
    // Known widths in twips (clamped non-negative).
    let known: Vec<i64> = col_widths
        .iter()
        .take(n)
        .map(|w| (w.max(0.0) * 20.0).round() as i64)
        .collect();
    let known_sum: i64 = known.iter().sum();
    let missing = n.saturating_sub(known.len());
    // Each unspecified column gets an even share of whatever default width is
    // left after the known columns (never below a small minimum).
    let fill = if missing > 0 {
        ((DEFAULT_CONTENT_TWIPS - known_sum).max((missing as i64) * 200)) / missing as i64
    } else {
        0
    };

    let mut edges = Vec::with_capacity(n);
    let mut acc = 0i64;
    for i in 0..n {
        let w = known.get(i).copied().unwrap_or(fill).max(200);
        acc += w;
        edges.push(acc);
    }
    edges
}

/// Emit a `{\pict …}` group for an image resource. PNG and JPEG embed verbatim
/// (`\pngblip` / `\jpegblip`); GIF / WebP / AVIF are transcoded to PNG first
/// (via [`embeddable_image`], the same coercion the image→PDF embedder uses) and
/// emitted as `\pngblip`. The display size prefers the block's placement
/// `frame` (points → twips) when one is set; otherwise it falls back to the
/// intrinsic pixel dimensions (96 dpi → twips). Unrecognized bytes are skipped.
fn rtf_image_from_model(
    img: &ImageRef,
    frame: Option<&crate::model::Rect>,
    res: &ResourceTable,
    first: &mut bool,
    out: &mut String,
) {
    let Some(resource) = res.images.get(&img.resource) else {
        return;
    };
    // Coerce to bytes RTF can carry: PNG/JPEG pass through untouched, while
    // GIF / WebP / AVIF are decoded and re-encoded as PNG. `embeddable_image`
    // also reports the pixel dimensions for the `\picwgoal`/`\pichgoal` goals.
    let Some((data, w, h)) = embeddable_image(&resource.bytes) else {
        return;
    };
    // The blip keyword follows the coerced format — `embeddable_image` only ever
    // yields PNG or JPEG bytes; anything else is defensively skipped.
    let blip = if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        "pngblip"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpegblip"
    } else {
        return;
    };

    rtf_par_sep(first, out);
    // Display goals: the author-intended frame (points, ×20 → twips) wins when
    // present and non-degenerate; else 96 dpi intrinsics: px → pt = px * 72/96
    // = px * 0.75; pt → twips = pt * 20, so twips = px * 15. Guard against a
    // zero goal (some readers ignore a 0 goal).
    let (goalw, goalh) = match frame {
        Some(r) if r.w > 0.0 && r.h > 0.0 => {
            ((r.w * 20.0).round() as i64, (r.h * 20.0).round() as i64)
        }
        _ => (w as i64 * 15, h as i64 * 15),
    };
    let goalw = goalw.max(15);
    let goalh = goalh.max(15);
    out.push_str("{\\pict");
    if let Some(alt) = &img.alt {
        out.push_str("{\\sp{\\sn Description}{\\sv ");
        rtf_escape(alt, out);
        out.push_str("}}");
    }
    out.push_str(&format!("\\{blip}\\picwgoal{goalw}\\pichgoal{goalh} "));
    push_hex(&data, out);
    out.push('}');
}

/// Append `bytes` as lowercase hex digit pairs (RTF's default `\pict` payload
/// encoding), wrapping lines to keep the output readable.
fn push_hex(bytes: &[u8], out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && i % 40 == 0 {
            out.push('\n');
        }
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
}

/// Extract plain text paragraphs from an RTF document (minimal control-word
/// parser: handles groups, `\par`, `\'xx` hex bytes, `\uN` unicode, skips other
/// control words and the font/color tables). The RTF→model importer now routes
/// through the rich parser ([`super::rtf::rtf_to_model`]); this text-only
/// extractor is retained for the round-trip test below.
#[cfg(test)]
pub(crate) fn rtf_to_paragraphs(rtf: &str) -> Vec<String> {
    let bytes = rtf.as_bytes();
    let mut paras = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    let mut skip_group_depth: Option<i32> = None;
    let mut depth = 0i32;
    let mut uc_count = 1i64; // `\ucN`: fallback chars to skip after each `\uN`

    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                if let Some(d) = skip_group_depth {
                    if depth <= d {
                        skip_group_depth = None;
                    }
                }
                depth -= 1;
                i += 1;
            }
            b'\\' => {
                // Control word / symbol.
                if i + 1 < bytes.len() && !bytes[i + 1].is_ascii_alphanumeric() {
                    match bytes[i + 1] {
                        b'\'' if i + 3 < bytes.len() => {
                            let hex = &rtf[i + 2..i + 4];
                            if let Ok(b) = u8::from_str_radix(hex, 16) {
                                if skip_group_depth.is_none() {
                                    // WinAnsi byte → char.
                                    cur.push(b as char);
                                }
                            }
                            i += 4;
                        }
                        b'\\' | b'{' | b'}' => {
                            if skip_group_depth.is_none() {
                                cur.push(bytes[i + 1] as char);
                            }
                            i += 2;
                        }
                        _ => i += 2,
                    }
                    continue;
                }
                // Alphabetic control word + optional numeric parameter.
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let word = &rtf[start..j];
                let mut k = j;
                let mut neg = false;
                if k < bytes.len() && bytes[k] == b'-' {
                    neg = true;
                    k += 1;
                }
                let num_start = k;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                let param: Option<i64> =
                    rtf[num_start..k]
                        .parse()
                        .ok()
                        .map(|n: i64| if neg { -n } else { n });
                let mut fallback_skip = 0i64;
                match word {
                    "par" => {
                        if skip_group_depth.is_none() {
                            paras.push(std::mem::take(&mut cur));
                        }
                    }
                    "uc" => {
                        if let Some(n) = param {
                            uc_count = n.max(0);
                        }
                    }
                    "u" => {
                        if let Some(n) = param {
                            if skip_group_depth.is_none() {
                                let code = if n < 0 {
                                    (n + 0x10000) as u32
                                } else {
                                    n as u32
                                };
                                if let Some(ch) = char::from_u32(code) {
                                    cur.push(ch);
                                }
                            }
                            fallback_skip = uc_count;
                        }
                    }
                    "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "object" => {
                        skip_group_depth = Some(depth);
                    }
                    _ => {}
                }
                // A single space after a control word is its delimiter — consume it.
                if k < bytes.len() && bytes[k] == b' ' {
                    k += 1;
                }
                // Skip the `\uc`-count fallback characters that follow a `\uN`.
                for _ in 0..fallback_skip {
                    if k >= bytes.len() {
                        break;
                    }
                    let mut adv = 1;
                    while k + adv < bytes.len() && (bytes[k + adv] & 0xC0) == 0x80 {
                        adv += 1;
                    }
                    k += adv;
                }
                i = k;
            }
            b'\r' | b'\n' => i += 1,
            _ => {
                if skip_group_depth.is_none() {
                    cur.push(c as char);
                }
                i += 1;
            }
        }
    }
    if !cur.trim().is_empty() {
        paras.push(cur);
    }
    paras
        .into_iter()
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|p| !p.is_empty())
        .collect()
}

/// RTF → PDF from raw bytes.
///
/// A `\binN` picture payload is *raw bytes* — it may hold `{`, `}`, `\` and
/// sequences that are not valid UTF-8 — so the document has to reach the parser
/// as bytes and the payload must be skipped verbatim.
pub fn rtf_to_pdf_bytes(rtf: &[u8]) -> Vec<u8> {
    render_rtf_parts(super::rtf::rtf_to_html_parts_bytes(rtf), &[])
}

/// Phase 2 of the two-phase font flow: like [`rtf_to_pdf`] but also embeds the
/// `host`-supplied faces — the families [`rtf_needed_fonts`] reported, fetched by
/// the host (Google Fonts / system) and handed back. A run whose glyphs no
/// bundled face carries is then **inked with the host face** instead of falling
/// back to « ? » over an invisible text layer, so a CJK or emoji family the
/// engine's script → family fallback resolves reaches the PDF.
pub fn rtf_to_pdf_with_fonts(rtf: &str, host: &[crate::html::ProvidedFont]) -> Vec<u8> {
    render_rtf_parts(super::rtf::rtf_to_html_parts(rtf), host)
}

/// The Google/system fonts an RTF needs and the engine cannot embed itself —
/// the two-phase host fetch list for [`rtf_to_pdf_with_fonts`]. Mirrors
/// [`crate::html::needed_fonts`] for the RTF path (body plus running
/// header/footer).
pub fn rtf_needed_fonts(rtf: &str) -> Vec<crate::html::FontRequest> {
    let parts = super::rtf::rtf_to_html_parts(rtf);
    crate::html::needed_fonts_with(
        &parts.body,
        parts.header.as_deref(),
        parts.footer.as_deref(),
    )
}

/// Render the HTML pieces an RTF lowers to: the body plus the running
/// header/footer bands, with `host` faces embedded.
fn render_rtf_parts(parts: super::rtf::RtfHtml, host: &[crate::html::ProvidedFont]) -> Vec<u8> {
    let mut opts = crate::html::RenderOptions::new(612.0, 792.0);
    opts.margins = crate::html::Margins::uniform(36.0);
    // A running band lives in the margin: give it room so it never collides
    // with the body.
    if parts.header.is_some() {
        opts.margins.top = 60.0;
    }
    if parts.footer.is_some() {
        opts.margins.bottom = 60.0;
    }
    opts.header = parts.header;
    opts.footer = parts.footer;
    crate::html::render_with(&parts.body, host, &opts)
}

/// RTF → PDF.
///
/// Routed through the stateful RTF parser ([`super::rtf::rtf_to_html`]), which
/// recovers character formatting (bold/italic/underline/strike, colour, font,
/// size), paragraph alignment/indents and tables, then renders the styled HTML
/// with the in-house [`crate::html`] engine. (The RTF→model importer is the rich
/// [`super::rtf::rtf_to_model`].)
///
/// A `{\header …}` / `{\footer …}` group is painted as a **running** band in the
/// page margins, so its text is part of the PDF instead of being dropped.
pub fn rtf_to_pdf(rtf: &str) -> Vec<u8> {
    rtf_to_pdf_with_fonts(rtf, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opens(pdf: &[u8]) -> crate::Document {
        crate::Document::open(pdf).expect("valid PDF")
    }

    #[test]
    fn unescape_decodes_entities() {
        assert_eq!(
            unescape("a &amp; b &lt;c&gt; &#65; &#x42;"),
            "a & b <c> A B"
        );
    }

    /// `html_to_pdf` (no options) stays US-Letter portrait, and the configurable
    /// rich path (`html::render` with explicit dims — what the SDK's
    /// `htmlToPdf({ pageSize, landscape })` resolves to) honours a landscape size
    /// in the `/MediaBox`.
    #[test]
    fn html_to_pdf_default_letter_and_render_honours_landscape() {
        let html = "<p>hello world</p>";
        // Retro-compatible default: 612×792 (US Letter portrait).
        let media = opens(&html_to_pdf(html)).page_boxes(1).unwrap().media;
        assert_eq!(media, [0.0, 0.0, 612.0, 792.0], "default MediaBox");
        // Landscape A4 (portrait dims swapped to width ≥ height) → wide MediaBox.
        let (pw, ph) = crate::html::page_size("A4").expect("A4 resolves");
        let (lw, lh) = (pw.max(ph), pw.min(ph));
        let land = opens(&crate::html::render(html, &[], lw, lh, 36.0));
        let m = land.page_boxes(1).unwrap().media;
        assert!(m[2] > m[3], "landscape MediaBox is wide ({m:?})");
        assert!(
            (m[2] - lw).abs() < 0.01 && (m[3] - lh).abs() < 0.01,
            "MediaBox follows the requested landscape dims ({m:?})"
        );
    }

    #[test]
    fn txt_to_pdf_is_valid_and_has_text() {
        let pdf = txt_to_pdf("First line\nSecond line\nThird");
        let doc = opens(&pdf);
        assert!(doc.page_count() >= 1);
        let text = doc.to_text();
        assert!(
            text.contains("Second line"),
            "text round-trips into the PDF"
        );
    }

    #[test]
    fn txt_to_pdf_keeps_text_no_base14_font_can_encode() {
        // Hebrew, Cyrillic and Greek have no WinAnsi code point: a base-14 run
        // drops them without a word, so a Hebrew document came out as a page of
        // holes (190 of 214 words lost on a real tax form). Every word must
        // survive — a right-to-left one may come back in visual order.
        let pdf = txt_to_pdf("שלום עולם\nПривет мир\nΚαλημέρα κόσμε");
        let text = opens(&pdf).to_text();
        for word in ["שלום", "עולם", "Привет", "мир", "Καλημέρα", "κόσμε"]
        {
            let visual: String = word.chars().rev().collect();
            assert!(
                text.contains(word) || text.contains(&visual),
                "{word:?} must survive txt → PDF, got {text:?}"
            );
        }
    }

    #[test]
    fn flow_to_pdf_starts_each_section_on_a_new_page() {
        // Two non-empty sections ⇒ a page break between them: page 1 carries the
        // first section's text, page 2 the second's.
        let sections = vec![
            vec!["Section one alpha".to_string()],
            vec!["Section two beta".to_string()],
        ];
        let pdf = flow_to_pdf(&sections);
        let doc = opens(&pdf);
        assert!(doc.page_count() >= 2, "each section opens a new page");
        let all = doc.to_text();
        assert!(all.contains("Section one alpha"), "section 1 text present");
        assert!(all.contains("Section two beta"), "section 2 text present");
    }

    #[test]
    fn flow_to_pdf_wraps_long_paragraphs_onto_multiple_lines() {
        // A single very long word-stream must wrap (and may spill to a 2nd page),
        // never panicking and always preserving the words.
        let long = (0..120)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let pdf = flow_to_pdf(&[vec![long]]);
        let doc = opens(&pdf);
        let text = doc.to_text();
        assert!(text.contains("word0"), "first word present");
        assert!(text.contains("word119"), "last word present");
    }

    #[test]
    fn rtf_round_trips_text() {
        let rtf = to_rtf(&["Café déjà".to_string(), "Second \\ {brace}".to_string()]);
        let s = String::from_utf8(rtf).unwrap();
        assert!(s.starts_with("{\\rtf1"));
        let back = rtf_to_paragraphs(&s);
        assert_eq!(
            back,
            vec!["Café déjà".to_string(), "Second \\ {brace}".to_string()]
        );
    }

    #[test]
    fn rtf_from_model_emits_run_highlight() {
        use crate::model::{InlineRun, Page, Section};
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
        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();
        // The highlight colour joins the colour table…
        assert!(
            rtf.contains("\\red255\\green255\\blue0;"),
            "yellow registered in the colour table: {rtf}"
        );
        // …and the run references it via `\highlight` (1-based index).
        assert!(
            rtf.contains("\\highlight1"),
            "run carries the highlight control word: {rtf}"
        );

        // A plain run emits no highlight at all.
        let plain = String::from_utf8(rtf_from_model(&Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Paragraph(Paragraph {
                            runs: vec![Inline::Run(InlineRun {
                                text: "plain".to_string(),
                                ..Default::default()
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
        }))
        .unwrap();
        assert!(
            !plain.contains("\\highlight"),
            "a plain run carries no highlight: {plain}"
        );
    }

    // ── rich model → RTF: tables, lists, images, links (#4) ──

    /// Build a one-block document (no resources) for the structural tests.
    fn doc_with_block(kind: BlockKind) -> Document {
        use crate::model::{Page, Section};
        Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind,
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            ..Document::default()
        }
    }

    /// A plain styled run wrapped in a paragraph block.
    fn para_block(text: &str) -> Block {
        use crate::model::InlineRun;
        Block {
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: text.to_string(),
                    ..Default::default()
                })],
                ..Paragraph::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn model_slide_textboxes_emit_rtf_text() {
        use crate::model::{Slide, SlideBlock, TextBox};
        let doc = doc_with_block(BlockKind::Slide(SlideBlock {
            slides: vec![Slide {
                shapes: vec![Block {
                    kind: BlockKind::TextBox(TextBox {
                        blocks: vec![para_block("Slide shape text")],
                        paint: None,
                    }),
                    ..Block::default()
                }],
                ..Slide::default()
            }],
        }));
        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();
        assert!(rtf.contains("Slide shape text"), "shape text in RTF: {rtf}");
    }

    #[test]
    fn model_table_emits_real_rtf_row_grid() {
        use crate::model::{Cell, Row};
        let mk_cell = |t: &str| Cell {
            blocks: vec![para_block(t)],
            ..Cell::default()
        };
        let table = Table {
            rows: vec![
                Row {
                    cells: vec![mk_cell("A1"), mk_cell("B1")],
                    height: None,
                    is_header: false,
                },
                Row {
                    cells: vec![mk_cell("A2"), mk_cell("B2")],
                    height: None,
                    is_header: false,
                },
            ],
            col_widths: vec![100.0, 200.0],
            ..Table::default()
        };
        let rtf =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::Table(table)))).unwrap();

        // A true grid, not tab-separated lines.
        assert!(rtf.contains("\\trowd"), "row definition present: {rtf}");
        assert!(rtf.contains("\\cellx"), "cell boundaries present: {rtf}");
        assert!(rtf.contains("\\cell "), "cell terminators present: {rtf}");
        assert!(rtf.contains("\\row"), "row terminators present: {rtf}");
        assert_eq!(rtf.matches("\\row").count(), 2, "two rows emitted: {rtf}");
        assert_eq!(
            rtf.matches("\\cell ").count(),
            4,
            "four cells emitted: {rtf}"
        );
        // 100pt → 2000 twips; cumulative 100+200pt → 6000 twips.
        assert!(rtf.contains("\\cellx2000"), "first column edge: {rtf}");
        assert!(rtf.contains("\\cellx6000"), "second column edge: {rtf}");
        assert!(!rtf.contains("\\tab "), "no flattened tab lines: {rtf}");

        // Round-trips through the rich importer as a 2×2 table.
        let doc = crate::convert::rtf::rtf_to_model(&rtf);
        let t = doc.sections[0].pages[0]
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Table(t) => Some(t),
                _ => None,
            })
            .expect("a BlockKind::Table on re-import");
        assert_eq!(t.rows.len(), 2, "two rows round-trip");
        assert_eq!(t.rows[0].cells.len(), 2, "two cells per row round-trip");
    }

    #[test]
    fn model_ordered_nested_list_emits_numbers_and_indents() {
        use crate::model::ListItem;
        let item = |text: &str, level: u8| ListItem {
            blocks: vec![para_block(text)],
            level,
            label: None,
        };
        // 1. top-A / 2. top-B / (nested) 1. child / 3. top-C — an explicit
        // decimal marker is honoured at every depth; the nested counter restarts.
        let list = List {
            ordered: true,
            marker: ListMarker::Decimal,
            items: vec![
                item("top-A", 0),
                item("top-B", 0),
                item("child", 1),
                item("top-C", 0),
            ],

            ..Default::default()
        };
        let rtf =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::List(list)))).unwrap();

        // Ordered: running decimal at the top level (not `\bullet`).
        assert!(
            rtf.contains("\\li360\\fi-360 1.\\tab "),
            "first ordinal: {rtf}"
        );
        assert!(
            rtf.contains("\\li360\\fi-360 2.\\tab "),
            "second ordinal: {rtf}"
        );
        assert!(
            !rtf.contains("\\bullet"),
            "ordered list has no bullet: {rtf}"
        );
        // Nested item: deeper indent (2 × 360) + a restarted counter ("1.").
        assert!(
            rtf.contains("\\li720\\fi-360 1.\\tab "),
            "nested item indents deeper and restarts at 1: {rtf}"
        );
        // After the nested item, the top level resumes at 3.
        assert!(
            rtf.contains("\\li360\\fi-360 3.\\tab "),
            "top counter resumes after nesting: {rtf}"
        );

        // When the marker is *not* pinned (a bullet glyph on an ordered list),
        // the depth-cycle kicks in: level-0 decimal, level-1 lower-alpha.
        let cycle = List {
            ordered: true,
            marker: ListMarker::default(), // Bullet('•')
            items: vec![item("a", 0), item("b", 1)],

            ..Default::default()
        };
        let rtf2 =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::List(cycle)))).unwrap();
        assert!(
            rtf2.contains("\\li360\\fi-360 1.\\tab "),
            "depth-0 decimal: {rtf2}"
        );
        assert!(
            rtf2.contains("\\li720\\fi-360 a.\\tab "),
            "depth-1 lower-alpha by cycle: {rtf2}"
        );
    }

    #[test]
    fn model_unordered_list_emits_bullets() {
        use crate::model::ListItem;
        let list = List {
            ordered: false,
            marker: ListMarker::Bullet('•'),
            items: vec![
                ListItem {
                    blocks: vec![para_block("one")],
                    level: 0,
                    label: None,
                },
                ListItem {
                    blocks: vec![para_block("two")],
                    level: 0,
                    label: None,
                },
            ],

            ..Default::default()
        };
        let rtf =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::List(list)))).unwrap();
        assert_eq!(
            rtf.matches("\\bullet").count(),
            2,
            "a bullet per item: {rtf}"
        );
        assert!(
            !rtf.contains("1.\\tab"),
            "unordered list has no numbers: {rtf}"
        );
    }

    #[test]
    fn model_png_image_emits_pict_pngblip() {
        use crate::model::{ImageResource, Page, Section};
        // A real 2×2 PNG interned in the resource table.
        let rgba = vec![
            0u8, 0, 255, 255, 255, 0, 0, 255, 0, 255, 0, 255, 255, 255, 0, 255,
        ];
        let png = crate::raster::encode_png(2, 2, &rgba);
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            7u64,
            ImageResource {
                bytes: png.clone(),
                format: "png".to_string(),
            },
        );
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Image(ImageRef {
                            resource: 7,
                            alt: None,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..Document::default()
        };
        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();

        assert!(rtf.contains("{\\pict\\pngblip"), "PNG picture group: {rtf}");
        assert!(
            rtf.contains("\\picwgoal"),
            "display width goal present: {rtf}"
        );
        assert!(
            rtf.contains("\\pichgoal"),
            "display height goal present: {rtf}"
        );
        // The payload is the hex of the PNG bytes (96 dpi: 2px → 30 twips).
        assert!(rtf.contains("\\picwgoal30"), "2px → 30 twips width: {rtf}");

        // Round-trips: the importer re-interns the same PNG bytes.
        let back = crate::convert::rtf::rtf_to_model(&rtf);
        let img = back.sections[0].pages[0]
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Image(i) => Some(i),
                _ => None,
            })
            .expect("a BlockKind::Image on re-import");
        let res = back
            .resources
            .images
            .get(&img.resource)
            .expect("image bytes re-interned");
        assert_eq!(res.bytes, png, "PNG bytes survive the round-trip");
        assert_eq!(res.format, "png");
    }

    #[test]
    fn model_image_frame_drives_pict_goals() {
        use crate::model::{ImageResource, Page, Rect, Section};
        // Same 2×2 PNG as above, but the block carries a placement frame of
        // 144×72 pt: the author-intended size must drive the display goals
        // (144 pt × 20 = 2880 twips, 72 pt × 20 = 1440 twips) instead of the
        // 2-px intrinsics (which would emit 30 twips).
        let rgba = vec![
            0u8, 0, 255, 255, 255, 0, 0, 255, 0, 255, 0, 255, 255, 255, 0, 255,
        ];
        let png = crate::raster::encode_png(2, 2, &rgba);
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            7u64,
            ImageResource {
                bytes: png,
                format: "png".to_string(),
            },
        );
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        frame: Some(Rect::new(10.0, 20.0, 144.0, 72.0)),
                        kind: BlockKind::Image(ImageRef {
                            resource: 7,
                            alt: None,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..Document::default()
        };
        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();
        assert!(
            rtf.contains("\\picwgoal2880"),
            "frame width (144pt → 2880 twips): {rtf}"
        );
        assert!(
            rtf.contains("\\pichgoal1440"),
            "frame height (72pt → 1440 twips): {rtf}"
        );
    }

    /// A minimal but spec-valid 2×2 GIF89a (mirrors `raster::gif`'s own fixture)
    /// so the transcode path has real bytes to decode.
    fn sample_gif() -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(b"GIF89a");
        g.extend_from_slice(&[2, 0, 2, 0]); // 2×2
        g.push(0x80 | 0x01); // GCT flag, size 2 → 4 colours
        g.extend_from_slice(&[0, 0]); // bg, aspect
        g.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]); // GCT
        g.push(0x2C); // image descriptor
        g.extend_from_slice(&[0, 0, 0, 0, 2, 0, 2, 0, 0x00]); // 0,0 size 2×2, no LCT
                                                              // LZW min size 2: clear(4)@3b, 0,1,2,3, EOI(5).
        let codes: [(u16, u8); 6] = [(4, 3), (0, 3), (1, 3), (2, 3), (3, 4), (5, 4)];
        let (mut bits, mut acc, mut nb) = (Vec::new(), 0u32, 0u32);
        for (c, sz) in codes {
            acc |= (c as u32) << nb;
            nb += sz as u32;
            while nb >= 8 {
                bits.push((acc & 0xFF) as u8);
                acc >>= 8;
                nb -= 8;
            }
        }
        if nb > 0 {
            bits.push((acc & 0xFF) as u8);
        }
        g.push(2); // LZW min code size
        g.push(bits.len() as u8);
        g.extend_from_slice(&bits);
        g.push(0x00); // block terminator
        g.push(0x3B); // trailer
        g
    }

    /// Wrap raw image `bytes` (declared `format`) in a one-image document and
    /// return the emitted RTF.
    fn rtf_for_image(bytes: Vec<u8>, format: &str) -> String {
        use crate::model::{ImageResource, Page, Section};
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            1u64,
            ImageResource {
                bytes,
                format: format.to_string(),
            },
        );
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![Block {
                        kind: BlockKind::Image(ImageRef {
                            resource: 1,
                            alt: None,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    absolute: false,
                }],
                ..Section::default()
            }],
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..Document::default()
        };
        String::from_utf8(rtf_from_model(&doc)).unwrap()
    }

    #[test]
    fn model_gif_image_transcodes_to_pict_pngblip() {
        use crate::model::{ImageResource, Page, Section};
        // GIF has no native RTF picture encoding, so it is transcoded to PNG and
        // emitted as `\pngblip` (no longer dropped), with surrounding text kept.
        let mut images = std::collections::BTreeMap::new();
        images.insert(
            3u64,
            ImageResource {
                bytes: sample_gif(),
                format: "gif".to_string(),
            },
        );
        let doc = Document {
            sections: vec![Section {
                pages: vec![Page {
                    blocks: vec![
                        para_block("before"),
                        Block {
                            kind: BlockKind::Image(ImageRef {
                                resource: 3,
                                alt: None,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        para_block("after"),
                    ],
                    absolute: false,
                }],
                ..Section::default()
            }],
            resources: ResourceTable {
                images,
                ..Default::default()
            },
            ..Document::default()
        };
        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();
        assert!(
            rtf.contains("{\\pict\\pngblip"),
            "GIF transcoded to a PNG picture group: {rtf}"
        );
        // 2px → 30 twips display goal (the decoded GIF is 2×2).
        assert!(rtf.contains("\\picwgoal30"), "2px → 30 twips width: {rtf}");
        assert!(
            rtf.contains("before") && rtf.contains("after"),
            "surrounding text kept: {rtf}"
        );

        // Round-trips: the importer re-interns valid PNG bytes for the picture.
        let back = crate::convert::rtf::rtf_to_model(&rtf);
        let img = back.sections[0].pages[0]
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Image(i) => Some(i),
                _ => None,
            })
            .expect("a BlockKind::Image on re-import");
        let res = back
            .resources
            .images
            .get(&img.resource)
            .expect("image bytes re-interned");
        assert_eq!(res.format, "png", "transcoded picture re-imports as PNG");
        assert!(
            res.bytes.starts_with(&[0x89, b'P', b'N', b'G']),
            "re-interned bytes are a valid PNG"
        );
    }

    #[test]
    fn model_webp_and_avif_images_transcode_to_pict_pngblip() {
        // WebP (4×4) → decoded and re-encoded as PNG → `\pngblip`.
        let rgba = [9u8, 5, 3, 255].repeat(4 * 4);
        let webp = crate::raster::webp::encode_webp(4, 4, &rgba);
        let webp_rtf = rtf_for_image(webp, "webp");
        assert!(
            webp_rtf.contains("{\\pict\\pngblip"),
            "WebP transcoded to a PNG picture group: {webp_rtf}"
        );

        // AVIF (32×32 fixture shared with the raster::avif tests) → `\pngblip`.
        let avif = include_bytes!("../raster/fixtures/av1test.avif").to_vec();
        let avif_rtf = rtf_for_image(avif, "avif");
        assert!(
            avif_rtf.contains("{\\pict\\pngblip"),
            "AVIF transcoded to a PNG picture group: {avif_rtf}"
        );
    }

    #[test]
    fn model_distinct_run_fonts_build_fonttbl_and_select_fn() {
        use crate::convert::style::Generic;
        use crate::model::InlineRun;
        // Three runs in distinct families (serif, mono, sans) → three font-table
        // entries (after the default `\f0`), each carrying the matching RTF class.
        let run = |text: &str, family: &str, generic: Generic| {
            Inline::Run(InlineRun {
                text: text.to_string(),
                style: CharStyle {
                    family: family.to_string(),
                    generic,
                    ..CharStyle::default()
                },
                source_index: None,
                width_pt: None,
            })
        };
        let doc = doc_with_block(BlockKind::Paragraph(Paragraph {
            runs: vec![
                run("serif", "Times New Roman", Generic::Serif),
                run("mono", "Courier New", Generic::Mono),
                run("sans", "Arial", Generic::Sans),
            ],
            ..Paragraph::default()
        }));
        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();

        // The font table lists the default plus one entry per distinct family, in
        // first-seen order (→ f1, f2, f3), each with the right generic class.
        assert!(
            rtf.contains("{\\f0 Helvetica;}"),
            "default font slot: {rtf}"
        );
        assert!(
            rtf.contains("{\\f1\\froman Times New Roman;}"),
            "serif entry: {rtf}"
        );
        assert!(
            rtf.contains("{\\f2\\fmodern Courier New;}"),
            "mono entry: {rtf}"
        );
        assert!(rtf.contains("{\\f3\\fswiss Arial;}"), "sans entry: {rtf}");
        // …and each run selects its `\fN` slot.
        assert!(rtf.contains("\\f1"), "first run selects f1: {rtf}");
        assert!(rtf.contains("\\f2"), "second run selects f2: {rtf}");
        assert!(rtf.contains("\\f3"), "third run selects f3: {rtf}");

        // Round-trips: the importer recovers the families from the fonttbl + `\fN`.
        let back = crate::convert::rtf::rtf_to_model(&rtf);
        let families: Vec<String> = back.sections[0].pages[0]
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Paragraph(p) => Some(
                    p.runs
                        .iter()
                        .filter_map(|i| match i {
                            Inline::Run(r) => Some(r.style.family.clone()),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            })
            .expect("a paragraph on re-import");
        for fam in ["Times New Roman", "Courier New", "Arial"] {
            assert!(
                families.contains(&fam.to_string()),
                "family {fam:?} round-trips: {families:?}"
            );
        }

        // A run with no family stays on the default: only `\f0` in the table and
        // no named-family selection.
        let plain = String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::Paragraph(
            Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: "plain".to_string(),
                    ..Default::default()
                })],
                ..Paragraph::default()
            },
        ))))
        .unwrap();
        assert!(
            plain.contains("{\\fonttbl{\\f0 Helvetica;}}"),
            "only the default font slot: {plain}"
        );
        assert!(
            !plain.contains("\\f1"),
            "no named-family selection for a default run: {plain}"
        );
    }

    #[test]
    fn model_link_emits_hyperlink_field() {
        use crate::model::InlineRun;
        // A paragraph whose run is a hyperlink wrapping styled text.
        let para = Paragraph {
            runs: vec![Inline::Link {
                href: LinkTarget::Url("https://example.com".to_string()),
                children: vec![Inline::Run(InlineRun {
                    text: "click".to_string(),
                    style: CharStyle {
                        underline: true,
                        ..CharStyle::default()
                    },
                    source_index: None,
                    width_pt: None,
                })],
            }],
            ..Paragraph::default()
        };
        let rtf =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::Paragraph(para)))).unwrap();

        assert!(
            rtf.contains("{\\field{\\*\\fldinst HYPERLINK \"https://example.com\"}"),
            "HYPERLINK field instruction: {rtf}"
        );
        assert!(
            rtf.contains("\\fldrslt"),
            "field result group present: {rtf}"
        );
        assert!(rtf.contains("click"), "visible link text present: {rtf}");

        // Round-trips: the importer recovers an Inline::Link to the same URL.
        let doc = crate::convert::rtf::rtf_to_model(&rtf);
        let link = doc.sections[0].pages[0].blocks.iter().find_map(|b| {
            if let BlockKind::Paragraph(p) = &b.kind {
                p.runs.iter().find_map(|i| match i {
                    Inline::Link { href, children } => Some((href.clone(), children.clone())),
                    _ => None,
                })
            } else {
                None
            }
        });
        let (href, _children) = link.expect("an Inline::Link on re-import");
        assert_eq!(
            href,
            LinkTarget::Url("https://example.com".to_string()),
            "link target round-trips"
        );
    }

    #[test]
    fn model_link_anchor_emits_hyperlink_local_jump_switch() {
        use crate::model::InlineRun;
        // A paragraph whose run is a hyperlink to a named in-document anchor.
        let para = Paragraph {
            runs: vec![Inline::Link {
                href: LinkTarget::Anchor("section1".to_string()),
                children: vec![Inline::Run(InlineRun {
                    text: "jump".to_string(),
                    ..Default::default()
                })],
            }],
            ..Paragraph::default()
        };
        let rtf =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::Paragraph(para)))).unwrap();

        // `\l` is RTF's local-jump field switch — the canonical way to target a
        // named anchor/bookmark. This is a byte-level assertion only: the
        // importer's `HYPERLINK` miner does not currently special-case `\l`,
        // so an anchor round-trips as a plain `LinkTarget::Url`, not
        // `LinkTarget::Anchor` (a known importer limitation).
        assert!(
            rtf.contains("HYPERLINK \\l \"section1\""),
            "anchor emits the local-jump field switch: {rtf}"
        );
        assert!(rtf.contains("jump"), "visible link text present: {rtf}");

        // `Page`/`Other` targets are untouched by the anchor fix.
        let page_para = Paragraph {
            runs: vec![Inline::Link {
                href: LinkTarget::Page(0),
                children: vec![Inline::Run(InlineRun {
                    text: "go".to_string(),
                    ..Default::default()
                })],
            }],
            ..Paragraph::default()
        };
        let page_rtf = String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::Paragraph(
            page_para,
        ))))
        .unwrap();
        assert!(
            page_rtf.contains("HYPERLINK \"#page1\""),
            "page jump keeps the plain HYPERLINK form (no `\\l`): {page_rtf}"
        );
    }

    #[test]
    fn model_footnote_ref_emits_footnote_construct_round_trip() {
        use crate::model::{Footnote, InlineRun};
        let para = Paragraph {
            runs: vec![
                Inline::Run(InlineRun {
                    text: "Before".to_string(),
                    ..Default::default()
                }),
                Inline::FootnoteRef {
                    id: "myid".to_string(),
                },
                Inline::Run(InlineRun {
                    text: " after".to_string(),
                    ..Default::default()
                }),
            ],
            ..Paragraph::default()
        };
        let mut doc = doc_with_block(BlockKind::Paragraph(para));
        doc.footnotes = vec![Footnote {
            id: "myid".to_string(),
            blocks: vec![para_block("note body")],
        }];

        let rtf = String::from_utf8(rtf_from_model(&doc)).unwrap();
        assert!(
            rtf.contains("\\footnote"),
            "footnote destination emitted: {rtf}"
        );
        assert!(rtf.contains("\\chftn"), "superscript marker emitted: {rtf}");
        assert!(rtf.contains("note body"), "note body text emitted: {rtf}");

        // Round-trips: the importer recovers exactly one footnote whose body
        // contains the note text, anchored by a FootnoteRef in the host flow.
        // RTF footnotes are always auto-numbered by position, so the
        // reimported id need not match the original `Footnote::id` verbatim.
        let doc2 = crate::convert::rtf::rtf_to_model(&rtf);
        assert_eq!(doc2.footnotes.len(), 1, "one recovered footnote: {doc2:?}");
        let body_text: String = doc2.footnotes[0]
            .blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BlockKind::Paragraph(p) => Some(
                    p.runs
                        .iter()
                        .filter_map(|i| match i {
                            Inline::Run(r) => Some(r.text.clone()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect();
        assert!(
            body_text.contains("note body"),
            "note body recovered: {body_text:?}"
        );
        let has_ref = doc2.sections[0].pages[0].blocks.iter().any(|b| {
            if let BlockKind::Paragraph(p) = &b.kind {
                p.runs
                    .iter()
                    .any(|i| matches!(i, Inline::FootnoteRef { .. }))
            } else {
                false
            }
        });
        assert!(has_ref, "host paragraph still anchors a FootnoteRef");

        // A dangling FootnoteRef (no matching footnote) emits nothing, same as
        // before this case was implemented.
        let dangling = doc_with_block(BlockKind::Paragraph(Paragraph {
            runs: vec![Inline::FootnoteRef {
                id: "ghost".to_string(),
            }],
            ..Paragraph::default()
        }));
        let rtf_dangling = String::from_utf8(rtf_from_model(&dangling)).unwrap();
        assert!(
            !rtf_dangling.contains("\\footnote"),
            "dangling footnote ref emits nothing: {rtf_dangling}"
        );
    }

    #[test]
    fn model_rtl_direction_emits_rtlpar_round_trip() {
        use crate::model::{Direction, InlineRun, ParagraphStyle};
        let para = Paragraph {
            runs: vec![Inline::Run(InlineRun {
                text: "shalom".to_string(),
                ..Default::default()
            })],
            style: ParagraphStyle {
                direction: Some(Direction::Rtl),
                ..ParagraphStyle::default()
            },
            ..Paragraph::default()
        };
        let rtf =
            String::from_utf8(rtf_from_model(&doc_with_block(BlockKind::Paragraph(para)))).unwrap();
        assert!(
            rtf.contains("\\rtlpar"),
            "direction control word emitted: {rtf}"
        );

        // Round-trips: the importer reads `\rtlpar` back into the same typed
        // direction.
        let doc = crate::convert::rtf::rtf_to_model(&rtf);
        let dir = doc.sections[0].pages[0].blocks.iter().find_map(|b| {
            if let BlockKind::Paragraph(p) = &b.kind {
                Some(p.style.direction)
            } else {
                None
            }
        });
        assert_eq!(
            dir,
            Some(Some(Direction::Rtl)),
            "direction round-trips through export + reimport"
        );

        // A paragraph with no direction set (the default) emits no `\rtlpar` at
        // all — additive-only, byte-identical to before this field existed.
        let ltr =
            String::from_utf8(rtf_from_model(&doc_with_block(para_block("hello").kind))).unwrap();
        assert!(
            !ltr.contains("\\rtlpar"),
            "no direction set emits nothing: {ltr}"
        );
    }

    #[test]
    fn rtf_to_pdf_renders_styled_content_and_table() {
        // Bold + italic runs, a coloured run, and a two-cell table row — the
        // whole stateful-parser → HTML engine → PDF pipeline end to end.
        let rtf = r"{\rtf1\ansi{\colortbl ;\red255\green0\blue0;}\qc {\b Titre}\par
\ql {\i italique} et {\cf1 rouge}\par
\trowd \cell Cellule A\cell Cellule B\row}";
        let pdf = rtf_to_pdf(rtf);
        let doc = opens(&pdf);
        assert!(doc.page_count() >= 1, "valid PDF with a page");
        let text = doc.to_text();
        assert!(text.contains("Titre"), "heading text present: {text:?}");
        assert!(text.contains("italique"), "italic run present: {text:?}");
        assert!(text.contains("rouge"), "coloured run present: {text:?}");
        // Cell text may wrap across extracted lines ("Cellule\nA"); check words.
        for word in ["Cellule", "A", "B"] {
            assert!(
                text.contains(word),
                "table cell word {word:?} present: {text:?}"
            );
        }
    }

    #[test]
    fn rtf_to_pdf_decodes_cp1252_in_styled_html() {
        // The RTF layer's responsibility: \'80 → € in the styled HTML handed to
        // the renderer (the downstream PDF-text round-trip of U+20AC is a shared
        // html-engine/font concern, exercised by the html module's own tests).
        let html = super::super::rtf::rtf_to_html(r"{\rtf1\ansi Prix: 10\'80\par}");
        assert!(html.contains('€'), "euro decoded into HTML: {html}");
        // And the pipeline still yields a valid PDF.
        let pdf = rtf_to_pdf(r"{\rtf1\ansi Prix: 10\'80\par}");
        assert!(opens(&pdf).page_count() >= 1);
    }

    /// An RTF paragraph in a right-to-left language must keep its words apart in
    /// the PDF. The painter draws a right-to-left run in visual order, so a space
    /// glued to the end of such a run is drawn on the wrong side and the two
    /// neighbouring words touch — every extractor then reads them as one word.
    #[test]
    fn rtf_to_pdf_keeps_rtl_words_apart() {
        // `מדינת ישראל` — two Hebrew words in an RTL paragraph.
        let rtf = "{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0 Helvetica;}}\n\
                   \\rtlpar \\u1502?\\u1491?\\u1497?\\u1504?\\u1514? \\u1497?\\u1513?\\u1512?\\u1488?\\u1500?\\par}";
        let pdf = rtf_to_pdf(rtf);
        let doc = opens(&pdf);
        let is_rtl = |c: char| {
            matches!(
                crate::html::bidi::bidi_class(c),
                crate::html::bidi::BidiClass::R | crate::html::bidi::BidiClass::Al
            )
        };
        let runs: Vec<String> = doc
            .page_elements(1)
            .expect("page elements")
            .into_iter()
            .filter(|e| e.kind == crate::content::ElementKind::Text)
            .map(|e| e.label)
            .collect();
        for run in &runs {
            assert!(
                !(run.contains(' ') && run.chars().any(is_rtl)),
                "no drawn run may mix a space with right-to-left glyphs: {run:?} in {runs:?}"
            );
        }
        // …and the extracted text still carries both words, space included.
        let text = doc.to_text();
        assert!(
            text.contains("מדינת ישראל"),
            "both Hebrew words survive, space included: {text:?}"
        );
    }

    /// The footnote call marker must not fuse with the word it follows: an
    /// extractor that rebuilds words from glyph positions (`pdftotext` joins two
    /// boxes whose gap is under its word-break threshold) reads «note¹» as one
    /// token «note1» and the word is lost. The marker needs a real word boundary.
    #[test]
    fn rtf_to_pdf_keeps_the_footnote_marker_off_the_previous_word() {
        let rtf = r"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}\fs22 Phrase avec note{\super\chftn}{\footnote\pard{\f0 Corps de la note}}\par}";
        let pdf = rtf_to_pdf(rtf);
        let text = opens(&pdf).to_text();
        let tokens: Vec<&str> = text.split_whitespace().collect();
        assert!(
            !text.contains("note1"),
            "the call marker must not fuse with the word before it: {tokens:?}"
        );
        assert!(
            tokens.contains(&"1"),
            "the marker is a token of its own: {tokens:?}"
        );
    }

    /// A character no available face carries must still be **extractable**: the
    /// run is drawn with a covering face where one exists, and what nothing
    /// covers is painted as an invisible text layer carrying the real character,
    /// so the PDF text never loses it (only the ink is missing).
    #[test]
    fn rtf_to_pdf_keeps_glyphs_no_bundled_face_covers() {
        // CJK (U+4E2D), an emoji (U+1F600, written as a UTF-16 surrogate pair)
        // and a Latin neighbour.
        let rtf = r"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}\fs22 Avant \u20013? \u-10179?\u-8704? apres\par}";
        let pdf = rtf_to_pdf(rtf);
        let text = opens(&pdf).to_text();
        assert!(
            text.contains('\u{4E2D}'),
            "the CJK glyph survives in the text layer: {text:?}"
        );
        assert!(
            text.contains('\u{1F600}'),
            "the emoji survives in the text layer: {text:?}"
        );
        for word in ["Avant", "apres"] {
            assert!(text.contains(word), "{word:?} still present: {text:?}");
        }
    }

    /// Two text runs on the same baseline must never overlap: when a run falls
    /// back to another face at paint time, the layout has to have measured it
    /// with *that* face, otherwise the next box is placed inside it and the
    /// words fuse.
    #[test]
    fn rtf_to_pdf_never_overlaps_two_runs_of_a_line() {
        let rtf = r"{\rtf1\ansi\deff0{\fonttbl{\f0\fswiss Arial;}{\f1\fnil Symbol;}{\f2\froman Times New Roman;}}\fs22 {\f2 Symbole {\f1\'b7} puce et {\f1\'a4} losange}\par}";

        let pdf = rtf_to_pdf(rtf);
        let doc = opens(&pdf);
        let mut runs: Vec<(f64, f64, f64)> = doc
            .page_elements(1)
            .expect("page elements")
            .into_iter()
            .filter(|e| e.kind == crate::content::ElementKind::Text)
            .filter_map(|e| e.bounds.map(|b| (b.y, b.x, b.x + b.width)))
            .collect();
        runs.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap()
                .then(a.1.partial_cmp(&b.1).unwrap())
        });
        for pair in runs.windows(2) {
            let (y0, _x0, x1) = pair[0];
            let (y1, nx0, _) = pair[1];
            if (y0 - y1).abs() < 1.0 {
                assert!(
                    nx0 >= x1 - 0.01,
                    "run starting at {nx0:.2} overlaps the previous run ending at {x1:.2}"
                );
            }
        }
        let text = doc.to_text();
        assert!(
            text.split_whitespace().any(|t| t == "puce"),
            "the word after the fallback glyph is its own token: {text:?}"
        );
    }

    /// A `\binN` payload is raw bytes: the RTF must be accepted as bytes, and
    /// exactly N of them skipped, so a payload holding `{`, `}` or `\` (or bytes
    /// that are not UTF-8) never breaks the surrounding document.
    #[test]
    fn rtf_to_pdf_bytes_skips_a_binary_payload_verbatim() {
        let mut rtf: Vec<u8> = Vec::new();
        rtf.extend_from_slice(br"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}\fs22" as &[u8]);
        rtf.push(b'\n');
        rtf.extend_from_slice(br"\pard{\f0 Avant image}\par" as &[u8]);
        rtf.push(b'\n');
        rtf.extend_from_slice(br"\pard{\pict\pngblip\picwgoal800\pichgoal600\bin12 " as &[u8]);
        // 12 raw bytes: braces, a backslash, a control-word lookalike and two
        // bytes that are not valid UTF-8.
        rtf.extend_from_slice(&[
            0xff, b'A', b'B', b'C', b'D', b'E', b'F', b'G', b'H', b'I', b'{', b'Z',
        ]);
        rtf.extend_from_slice(br"}\par" as &[u8]);
        rtf.push(b'\n');
        rtf.extend_from_slice(br"\pard{\f0 Apres image}\par}" as &[u8]);
        let pdf = rtf_to_pdf_bytes(&rtf);
        let text = opens(&pdf).to_text();
        for word in ["Avant", "image", "Apres"] {
            assert!(
                text.contains(word),
                "{word:?} survives the binary payload: {text:?}"
            );
        }
        assert!(
            !text.contains("ABCDEFGHI"),
            "the payload is skipped, never decoded as text: {text:?}"
        );
    }

    /// When the host supplies a face that carries a glyph the bundled faces lack,
    /// the run must be **inked with that face** — not painted « ? » over an
    /// invisible text layer. This is what lets the engine's script → family
    /// fallback (host-downloaded through `needed_fonts`) reach the RTF path.
    #[test]
    fn rtf_to_pdf_with_fonts_inks_a_glyph_the_bundled_faces_lack() {
        // U+F004 is carried by the bundled serif only — a stand-in for a script
        // no bundled face covers (the repo ships no CJK face).
        let rtf = r"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}\fs22 Avant \u-4092? apres\par}";
        let host = crate::html::ProvidedFont {
            family: "Host Fallback".to_string(),
            weight: 400,
            italic: false,
            ttf: crate::font::bundled::SERIF_TTF.to_vec(),
        };
        let pdf = rtf_to_pdf_with_fonts(rtf, std::slice::from_ref(&host));
        let text = opens(&pdf).to_text();
        assert!(
            text.contains('\u{F004}'),
            "the glyph is still extractable: {text:?}"
        );
        assert!(
            !pdf.windows(3).any(|w| w == b"GpU"),
            "the glyph is inked with the host face — no invisible text layer"
        );
        // Without the host face the glyph falls back to « ? » + an invisible layer.
        let bare = rtf_to_pdf(rtf);
        assert!(
            bare.windows(3).any(|w| w == b"GpU"),
            "without a covering face the glyph goes to the invisible-layer fallback"
        );
    }

    #[test]
    fn long_paragraph_wraps_across_lines() {
        let lines = wrap(&"word ".repeat(60), 40);
        assert!(lines.len() > 1, "wrapped into multiple lines");
        assert!(lines.iter().all(|l| l.chars().count() <= 40));
    }

    #[test]
    fn image_to_pdf_embeds_a_png() {
        // A 4×3 opaque red PNG → a valid one-page PDF carrying an image XObject.
        let rgba = [255u8, 0, 0, 255].repeat(4 * 3);
        let png = crate::raster::png::encode_png(4, 3, &rgba);
        let pdf = image_to_pdf(&png).expect("png → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1, "one-page document");
        // The image is embedded as a real /Image XObject (DeviceRGB stream).
        let imgs = doc.page_image_elements(1);
        assert!(!imgs.is_empty(), "image embedded on the page");

        // Garbage is rejected.
        assert!(image_to_pdf(b"not an image").is_none());
    }

    #[test]
    fn image_to_pdf_embeds_a_transparent_rgba_png() {
        // 8×8 RGBA with half the pixels semi-transparent → exercises the SMask
        // (soft-mask) path: the image must still embed and the PDF be valid.
        let mut rgba = Vec::new();
        for i in 0..(8 * 8) {
            rgba.extend_from_slice(&[
                (i * 3) as u8,
                (i * 5) as u8,
                (i * 7) as u8,
                if i % 2 == 0 { 128 } else { 255 },
            ]);
        }
        let png = crate::raster::png::encode_png(8, 8, &rgba);
        let pdf = image_to_pdf(&png).expect("transparent RGBA png → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "RGBA image embedded on the page"
        );
    }

    #[test]
    fn image_to_pdf_embeds_a_16bit_rgba_png() {
        // Forge a 2×2, 16-bit RGBA PNG (real tools emit depth-16); it must no
        // longer yield an empty buffer.
        let png = make_test_png_16bit_rgba();
        let pdf = image_to_pdf(&png).expect("16-bit RGBA png → pdf (no empty buffer)");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "16-bit image embedded on the page"
        );
    }

    #[test]
    fn image_to_pdf_embeds_a_greyscale_png() {
        // 4×4, 8-bit greyscale (colour type 0) PNG → opaque grey image.
        let png = make_test_png_grey_8bit(4, 4);
        let pdf = image_to_pdf(&png).expect("greyscale png → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "greyscale image embedded on the page"
        );
    }

    // ── Tiny spec-conformant PNG forgers (filter-0 + zlib-stored IDAT) ─────

    fn png_crc32(bytes: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xFFFF_FFFF
    }

    fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_in = Vec::new();
        crc_in.extend_from_slice(kind);
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&png_crc32(&crc_in).to_be_bytes());
    }

    fn png_zlib_store(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01, 0x01];
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(data.len() as u16)).to_le_bytes());
        out.extend_from_slice(data);
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + byte as u32) % 65521;
            b = (b + a) % 65521;
        }
        out.extend_from_slice(&((b << 16) | a).to_be_bytes());
        out
    }

    fn make_test_png(w: u32, h: u32, depth: u8, ct: u8, idat: &[u8]) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[depth, ct, 0, 0, 0]);
        png_chunk(&mut out, b"IHDR", &ihdr);
        png_chunk(&mut out, b"IDAT", &png_zlib_store(idat));
        png_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn make_test_png_16bit_rgba() -> Vec<u8> {
        // 2×2, each pixel 4 channels × 2 bytes, filter byte 0 per row.
        let mut idat = Vec::new();
        for _row in 0..2 {
            idat.push(0u8);
            for px in 0..2u16 {
                for ch in 0..4u16 {
                    // (px+1)*(ch+1)*8000 ≤ 64000 < 65536, fits a 16-bit sample.
                    let v: u16 = (px + 1) * (ch + 1) * 8000;
                    idat.extend_from_slice(&v.to_be_bytes());
                }
            }
        }
        make_test_png(2, 2, 16, 6, &idat)
    }

    fn make_test_png_grey_8bit(w: u32, h: u32) -> Vec<u8> {
        let mut idat = Vec::new();
        for y in 0..h {
            idat.push(0u8);
            for x in 0..w {
                idat.push(((x * y) & 0xFF) as u8);
            }
        }
        make_test_png(w, h, 8, 0, &idat)
    }

    #[test]
    fn transcoded_transparent_webp_keeps_alpha_as_smask() {
        // A WebP (transcode path) with semi-transparent pixels must end up with
        // an /SMask soft mask in the PDF — i.e. transparency is NOT flattened.
        let mut rgba = Vec::new();
        for i in 0..(4 * 4) {
            rgba.extend_from_slice(&[
                (i * 9) as u8,
                (i * 5) as u8,
                (i * 3) as u8,
                if i % 2 == 0 { 64 } else { 255 },
            ]);
        }
        let webp = crate::raster::webp::encode_webp(4, 4, &rgba);
        let pdf = image_to_pdf(&webp).expect("transparent webp → pdf");
        assert!(pdf.starts_with(b"%PDF-"));
        let has_smask = pdf.windows(6).any(|w| w == b"/SMask");
        assert!(
            has_smask,
            "transparent WebP must embed an /SMask (alpha preserved, not flattened)"
        );
    }

    #[test]
    fn image_to_pdf_transcodes_avif() {
        // AVIF is decoded to RGBA and re-encoded as PNG before embedding (the
        // 32×32 still fixture shared with the raster::avif tests).
        let avif = include_bytes!("../raster/fixtures/av1test.avif");
        let pdf = image_to_pdf(avif).expect("avif → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "transcoded AVIF embedded as an image"
        );
    }

    #[test]
    fn image_to_pdf_transcodes_webp() {
        // WebP (VP8 lossy fixture) → decoded to RGBA → re-encoded PNG → embedded.
        let webp = include_bytes!("../raster/fixtures/vp8test.webp");
        let pdf = image_to_pdf(webp).expect("webp → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "transcoded WebP embedded as an image"
        );
    }

    #[test]
    fn image_to_pdf_transcodes_tiff() {
        // A 2×1 uncompressed RGB TIFF (the format the PDF embedder already
        // decodes) must now also flow through image_to_pdf via embeddable_image.
        let strip = [255u8, 0, 0, 0, 255, 0]; // red, green
        let tiff = make_rgb_tiff_le(2, 1, &strip);
        let pdf = image_to_pdf(&tiff).expect("tiff → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "transcoded TIFF embedded as an image"
        );
    }

    /// Append a second RGB page to a TIFF built by [`make_rgb_tiff_le`],
    /// patching the first IFD's next-IFD offset to chain to it.
    fn append_rgb_tiff_page(page1: &mut Vec<u8>, w: u16, h: u16, strip: &[u8]) {
        // First IFD has 9 entries; its next-IFD field sits at 8+2+9*12 = 118.
        let ifd2_off = page1.len() as u32;
        page1[118..122].copy_from_slice(&ifd2_off.to_le_bytes());
        let strip_off = ifd2_off + 2 + 9 * 12 + 4;
        let entries: [(u16, u16, u32, u32); 9] = [
            (256, 3, 1, w as u32),
            (257, 3, 1, h as u32),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 1, strip_off),
            (277, 3, 1, 3),
            (278, 3, 1, h as u32),
            (279, 4, 1, strip.len() as u32),
        ];
        page1.extend_from_slice(&9u16.to_le_bytes());
        for &(tag, ty, cnt, val) in &entries {
            page1.extend_from_slice(&tag.to_le_bytes());
            page1.extend_from_slice(&ty.to_le_bytes());
            page1.extend_from_slice(&cnt.to_le_bytes());
            page1.extend_from_slice(&val.to_le_bytes());
        }
        page1.extend_from_slice(&0u32.to_le_bytes()); // no further page
        page1.extend_from_slice(strip);
    }

    #[test]
    fn image_to_pdf_multi_page_tiff_one_pdf_page_per_ifd() {
        // A two-page TIFF (2×1 red/green, then 1×1 blue) becomes a TWO-page
        // PDF, each page embedding its own transcoded image — never silently
        // dropping the pages after the first.
        let mut tiff = make_rgb_tiff_le(2, 1, &[255, 0, 0, 0, 255, 0]);
        append_rgb_tiff_page(&mut tiff, 1, 1, &[0, 0, 255]);
        let pdf = image_to_pdf(&tiff).expect("multi-page tiff → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 2, "one PDF page per TIFF page");
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "page 1 embeds TIFF page 1"
        );
        assert!(
            !doc.page_image_elements(2).is_empty(),
            "page 2 embeds TIFF page 2"
        );
    }

    #[test]
    fn image_to_pdf_transcodes_gif() {
        // A minimal 1×1 GIF87a (single global-palette pixel) → embedded.
        let gif = tiny_gif_1x1();
        let pdf = image_to_pdf(&gif).expect("gif → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "transcoded GIF embedded as an image"
        );
    }

    #[test]
    fn image_to_pdf_embeds_a_jpeg_verbatim() {
        // A real baseline JPEG passes through under /DCTDecode (no transcode).
        let jpeg = baseline_jpeg_2x2();
        let pdf = image_to_pdf(&jpeg).expect("jpeg → pdf");
        assert!(pdf.starts_with(b"%PDF-"), "valid PDF header");
        let doc = opens(&pdf);
        assert_eq!(doc.page_count(), 1);
        assert!(
            !doc.page_image_elements(1).is_empty(),
            "JPEG embedded as an image"
        );
    }

    /// A 2×1 uncompressed little-endian RGB TIFF, BitsPerSample inline = 8,
    /// SamplesPerPixel = 3, PhotometricInterpretation = RGB. `strip` is the
    /// row-major RGB byte buffer.
    fn make_rgb_tiff_le(w: u16, h: u16, strip: &[u8]) -> Vec<u8> {
        // II 42, IFD at offset 8.
        let mut out: Vec<u8> = vec![b'I', b'I', 0x2A, 0x00, 8, 0, 0, 0];
        let entries: [(u16, u16, u32, u32); 9] = [
            (256, 3, 1, w as u32),
            (257, 3, 1, h as u32),
            (258, 3, 1, 8),
            (259, 3, 1, 1), // uncompressed
            (262, 3, 1, 2), // RGB
            (273, 4, 1, 0), // StripOffsets — patched below
            (277, 3, 1, 3),
            (278, 3, 1, h as u32),
            (279, 4, 1, strip.len() as u32),
        ];
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        // Strip data goes right after the IFD: header(8) + count(2) +
        // entries(12·n) + next-ifd(4).
        let strip_off = 8 + 2 + entries.len() * 12 + 4;
        for &(tag, ty, cnt, val) in &entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&ty.to_le_bytes());
            out.extend_from_slice(&cnt.to_le_bytes());
            let v = if tag == 273 { strip_off as u32 } else { val };
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes()); // no next IFD
        out.extend_from_slice(strip);
        out
    }

    /// A minimal valid 1×1 GIF87a with a 2-colour global palette and one pixel.
    fn tiny_gif_1x1() -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(b"GIF87a");
        g.extend_from_slice(&1u16.to_le_bytes()); // width 1
        g.extend_from_slice(&1u16.to_le_bytes()); // height 1
        g.push(0x80); // global color table, 2 entries
        g.push(0); // background color index
        g.push(0); // pixel aspect ratio
        g.extend_from_slice(&[0xFF, 0, 0]); // palette[0] = red
        g.extend_from_slice(&[0, 0, 0]); // palette[1] = black
        g.push(0x2C); // image separator
        g.extend_from_slice(&[0, 0, 0, 0]); // left/top
        g.extend_from_slice(&1u16.to_le_bytes()); // width 1
        g.extend_from_slice(&1u16.to_le_bytes()); // height 1
        g.push(0); // no local color table
        g.push(0x02); // LZW minimum code size
        g.push(0x02); // sub-block length
        g.extend_from_slice(&[0x44, 0x01]); // LZW: clear, index 0, end
        g.push(0x00); // block terminator
        g.push(0x3B); // trailer
        g
    }

    /// A real 2×2 baseline JPEG (encoded by the crate's own encoder via a PNG
    /// round-trip is not available; instead reuse the raster jpeg test encoder).
    fn baseline_jpeg_2x2() -> Vec<u8> {
        // Encode a 2×2 solid image to JPEG using the in-crate encoder.
        let rgba = [10u8, 20, 30, 255].repeat(4);
        crate::raster::jpeg::encode_jpeg(2, 2, &rgba, 90)
    }
}
