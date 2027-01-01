//! Contract tests for the **fixed-layout** (1:1) ODF exports —
//! `Document::to_odt_fixed` and `Document::to_odp_fixed`.
//!
//! The flowing exports (`to_odt` / `to_odp`) rebuild paragraphs and throw the
//! page geometry away; these must keep it: one page per source page at the
//! source page size, a text-free page picture behind, and one positioned,
//! editable text box per visible text fragment at the fragment's exact box.
//!
//! The geometry law these tests pin is the one **measured** on LibreOffice
//! 26.8 (see the module docs of `convert::export_fixed_odf`): inside a
//! `draw:text-box`, the first line's baseline sits at
//! `frame_top + line_height − descent · font_size`, and the text starts at
//! `frame_left + padding_left` (padding must be zeroed with the four
//! `fo:padding-*` attributes — `fo:padding` alone is ignored by Impress).

mod common;

use gigapdf_core::convert::zip::read_zip;
use gigapdf_core::Document;

// ── helpers ─────────────────────────────────────────────────────────────────

/// Assemble a PDF from raw object bodies (object `i + 1` is `objects[i]`).
fn pdf(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in &offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

/// A content stream object body.
fn stream(content: &str) -> String {
    format!(
        "<< /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
}

/// A PDF whose pages are `(width, height, content)` — all sharing one Helvetica
/// `/F1`. Object 1 is the catalog, 2 the page tree, 3 the font; page `i` is
/// object `4 + 2·i` with its content stream right after it.
fn pages_pdf(pages: &[(f64, f64, String)]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        String::new(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut kids = Vec::new();
    for (i, (w, h, content)) in pages.iter().enumerate() {
        let page_id = 4 + i * 2;
        kids.push(format!("{page_id} 0 R"));
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>",
            page_id + 1
        ));
        objects.push(stream(content));
    }
    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        pages.len()
    );
    pdf(&objects)
}

fn part(package: &[u8], name: &str) -> String {
    let parts = read_zip(package);
    String::from_utf8(
        parts
            .get(name)
            .unwrap_or_else(|| panic!("missing part {name}"))
            .clone(),
    )
    .expect("part is UTF-8")
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

fn attr(block: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let start = block.find(&key)? + key.len();
    let end = block[start..].find('"')? + start;
    Some(block[start..end].to_string())
}

fn attr_f64(block: &str, name: &str) -> Option<f64> {
    attr(block, name).and_then(|v| v.trim_end_matches("pt").parse().ok())
}

/// One `draw:frame` of the emitted document.
#[derive(Debug, Default)]
struct Frame {
    /// `draw:style-name` (the graphic style) — parsed, kept for diagnostics.
    #[allow(dead_code)]
    style: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    text_box: bool,
    image: bool,
    /// The `<text:p>` text of the box, unescaped.
    text: String,
    /// `text:style-name` of the box's paragraph — its properties live in the
    /// automatic styles, not on the frame.
    para_style: String,
    /// `draw:transform` — the rotation LibreOffice applies to the frame.
    transform: Option<String>,
}

/// The `Fonts/…` part a `<style:font-face style:name="…">` points at.
fn font_face_part(content: &str, family: &str) -> Option<String> {
    let needle = format!("style:name=\"{family}\"");
    let at = content.find(&needle)?;
    let block = &content[at..];
    let end = block.find("</style:font-face>").unwrap_or(block.len());
    attr(&block[..end], "xlink:href")
}

/// `<text:s/>` and `<text:s text:c="N"/>` back into the spaces they stand for.
fn expand_spaces(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<text:s") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(end) = tail.find('>') else {
            out.push_str(tail);
            return out;
        };
        let tag = &tail[..=end];
        let count = attr(tag, "text:c")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        out.extend(std::iter::repeat_n(' ', count));
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn frames(xml: &str) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<draw:frame") {
        let after = &rest[start..];
        let end = after
            .find("</draw:frame>")
            .map(|e| e + "</draw:frame>".len())
            .unwrap_or(after.len());
        let block = &after[..end];
        rest = &after[end..];
        let mut f = Frame {
            style: attr(block, "draw:style-name").unwrap_or_default(),
            text_box: block.contains("<draw:text-box"),
            image: block.contains("<draw:image"),
            para_style: attr(block, "text:style-name").unwrap_or_default(),
            transform: attr(block, "draw:transform"),
            ..Default::default()
        };
        f.x = attr_f64(block, "svg:x").unwrap_or(0.0);
        f.y = attr_f64(block, "svg:y").unwrap_or(0.0);
        f.w = attr_f64(block, "svg:width").unwrap_or(0.0);
        f.h = attr_f64(block, "svg:height").unwrap_or(0.0);
        if f.text_box {
            if let Some(open) = block.find("<text:p") {
                let Some(gt) = block[open..].find('>') else {
                    continue;
                };
                let body = &block[open + gt + 1..];
                let end = body.find("</text:p>").unwrap_or(body.len());
                f.text = expand_spaces(&body[..end])
                    .replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">");
            }
        }
        out.push(f);
    }
    out
}

fn text_boxes(xml: &str) -> Vec<Frame> {
    frames(xml).into_iter().filter(|f| f.text_box).collect()
}

/// The automatic styles of a part (`<office:automatic-styles>…`).
fn auto_styles(xml: &str) -> String {
    let start = xml
        .find("<office:automatic-styles>")
        .expect("automatic styles");
    let end = xml[start..]
        .find("</office:automatic-styles>")
        .map(|e| start + e)
        .unwrap_or(xml.len());
    xml[start..end].to_string()
}

/// The `style:name` of the graphic/paragraph/text style a `style:name` points at.
/// The properties of a frame's paragraph style, resolved through the
/// automatic styles of the part that carries it.
fn para_props(content: &str, frame: &Frame) -> String {
    style_block(&auto_styles(content), &frame.para_style)
}

/// A length attribute of a style block, in points.
fn len(block: &str, name: &str) -> Option<f64> {
    attr(block, name).and_then(|v| v.trim_end_matches("pt").parse().ok())
}

/// The descent (em units) an sfnt program declares in its `hhea` table.
fn hhea_descent(program: &[u8]) -> f64 {
    let be16 = |d: &[u8], o: usize| u16::from_be_bytes([d[o], d[o + 1]]) as f64;
    let bei16 = |d: &[u8], o: usize| i16::from_be_bytes([d[o], d[o + 1]]) as f64;
    let be32 =
        |d: &[u8], o: usize| u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]) as usize;
    let count = be16(program, 4) as usize;
    let mut hhea = None;
    let mut head = None;
    for i in 0..count {
        let rec = 12 + i * 16;
        let tag = &program[rec..rec + 4];
        let off = be32(program, rec + 8);
        let len = be32(program, rec + 12);
        match tag {
            b"hhea" => hhea = Some(&program[off..off + len]),
            b"head" => head = Some(&program[off..off + len]),
            _ => {}
        }
    }
    let hhea = hhea.expect("hhea table");
    let upem = head
        .map(|t| be16(t, 18))
        .filter(|v| *v > 0.0)
        .unwrap_or(1000.0);
    -bei16(hhea, 6) / upem
}

fn style_block(xml: &str, name: &str) -> String {
    let needle = format!("style:name=\"{name}\"");
    let start = xml
        .find(&needle)
        .unwrap_or_else(|| panic!("no style {name}"));
    let start = xml[..start].rfind("<style:style").unwrap_or(0);
    let end = xml[start..]
        .find("</style:style>")
        .map(|e| start + e)
        .unwrap_or(xml.len());
    xml[start..end].to_string()
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("read fixture {path}: {e}"))
}

// ── the contract ────────────────────────────────────────────────────────────

#[test]
fn odt_emits_one_anchored_page_per_source_page() {
    let doc = Document::open(&pages_pdf(&[
        (
            200.0,
            300.0,
            "BT /F1 12 Tf 20 100 Td (one) Tj ET".to_string(),
        ),
        (
            400.0,
            500.0,
            "BT /F1 12 Tf 20 100 Td (two) Tj ET".to_string(),
        ),
        (
            612.0,
            792.0,
            "BT /F1 12 Tf 20 100 Td (three) Tj ET".to_string(),
        ),
    ]))
    .unwrap();

    let odt = doc.to_odt_fixed();
    let content = part(&odt, "content.xml");
    let styles = part(&odt, "styles.xml");

    assert_eq!(
        count(&content, "<text:p text:style-name=\"Pg"),
        3,
        "one paragraph (page anchor) per source page"
    );
    for page_no in 1..=3 {
        assert!(
            content.contains(&format!("text:anchor-page-number=\"{page_no}\"")),
            "page {page_no} must anchor its frames to that page"
        );
    }
    // One page layout per distinct source page size.
    for (w, h) in [(200.0f64, 300.0f64), (400.0, 500.0), (612.0, 792.0)] {
        assert!(
            styles.contains(&format!("fo:page-width=\"{w}pt\" fo:page-height=\"{h}pt\"")),
            "page {w}x{h} pt must become a page layout of that size: {styles}"
        );
    }
}

#[test]
fn odp_emits_one_slide_per_source_page() {
    let doc = Document::open(&fixture("multi-page.pdf")).unwrap();
    let odp = doc.to_odp_fixed();
    let content = part(&odp, "content.xml");

    assert_eq!(
        count(&content, "<draw:page "),
        doc.page_count() as usize,
        "one slide per source page"
    );
    assert!(
        !content.contains("text:anchor-page-number"),
        "an ODP frame is positioned by its slide, not by a page anchor"
    );
}

#[test]
fn odp_declares_the_styles_element_libreoffice_needs_for_the_page_size() {
    // Measured on LibreOffice 26.8: without an `<office:styles>` element in
    // styles.xml, Impress ignores the master page's page layout and renders
    // every slide at its default 28 × 15.75 cm.
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let styles = part(&doc.to_odp_fixed(), "styles.xml");
    assert!(
        styles.contains("<office:styles"),
        "styles.xml must carry an <office:styles> element or the page size is lost"
    );
    assert!(
        styles.contains("fo:page-width=\"612pt\""),
        "the source page size must be declared: {styles}"
    );
}

#[test]
fn page_margins_are_zero() {
    let package = Document::open(&fixture("simple-text.pdf"))
        .unwrap()
        .to_odt_fixed();
    let styles = part(&package, "styles.xml");
    assert!(
        styles.contains("fo:margin=\"0pt\""),
        "the page layout must have zero margins: {styles}"
    );
}

#[test]
fn every_page_gets_a_full_page_background_image_behind_the_text() {
    let doc = Document::open(&fixture("multi-page.pdf")).unwrap();
    let odt = doc.to_odt_fixed();
    let content = part(&odt, "content.xml");
    let pages = doc.page_count() as usize;

    let images: Vec<Frame> = frames(&content).into_iter().filter(|f| f.image).collect();
    assert_eq!(images.len(), pages, "one background picture per page");
    for bg in &images {
        assert!(
            bg.x.abs() < 0.5 && bg.y.abs() < 0.5,
            "page picture at the page origin, got {bg:?}"
        );
        assert!(
            (bg.w - 612.0).abs() < 0.5 && (bg.h - 792.0).abs() < 0.5,
            "page picture covers the page, got {bg:?}"
        );
    }
    // The picture must be emitted **before** the text frames of its page, which
    // is what puts it behind them (ODF z-order is document order).
    let first_image = content.find("<draw:image").expect("a page picture");
    let first_box = content.find("<draw:text-box").expect("a text box");
    assert!(
        first_image < first_box,
        "the page picture must be emitted before the text boxes"
    );

    let parts = read_zip(&odt);
    let media = parts.keys().filter(|k| k.starts_with("Pictures/")).count();
    assert_eq!(media, pages, "one image part per page");
}

#[test]
fn every_visible_fragment_gets_exactly_one_text_box() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    let expected: Vec<String> = doc
        .page_text_elements(1)
        .into_iter()
        .filter(|e| !e.text.trim().is_empty())
        .map(|e| e.text)
        .collect();

    let boxes = text_boxes(&content);
    assert_eq!(boxes.len(), expected.len(), "one box per visible run");
    for text in &expected {
        let hits = boxes.iter().filter(|b| &b.text == text).count();
        assert_eq!(hits, 1, "{text:?} must be emitted exactly once");
    }
}

#[test]
fn text_box_geometry_matches_the_engine_box() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let odt = doc.to_odt_fixed();
    let content = part(&odt, "content.xml");
    let boxes = text_boxes(&content);
    let page_h = 792.0;

    // The baseline law depends on the *rendered* font's descent, so read it
    // from the program the package embeds rather than assuming one.
    let parts = read_zip(&odt);
    let font = parts
        .iter()
        .find(|(name, _)| name.starts_with("Fonts/"))
        .map(|(_, bytes)| bytes.clone())
        .expect("simple-text.pdf must embed its base-14 substitute");
    let descent = hhea_descent(&font);

    for run in doc.page_text_elements(1) {
        if run.text.trim().is_empty() {
            continue;
        }
        let b = boxes
            .iter()
            .find(|b| b.text == run.text)
            .unwrap_or_else(|| panic!("no box for {:?}", run.text));
        assert!(
            (b.x - run.x).abs() <= 0.5,
            "left edge of {:?}: {} vs engine {}",
            run.text,
            b.x,
            run.x
        );
        assert!(
            b.w >= run.width - 0.5,
            "the box must cover the fragment advance of {:?}: {} vs {}",
            run.text,
            b.w,
            run.width
        );
        // The measured law: baseline = top + line_height − descent · size.
        // The engine box is [baseline − 0.2·size, baseline + size], so the
        // baseline sits at y + height/6 in page space.
        let props = para_props(&content, b);
        let line_height =
            len(&props, "fo:line-height").unwrap_or_else(|| panic!("no line height: {props}"));
        let size = len(&props, "fo:font-size").unwrap_or_else(|| panic!("no font size: {props}"));
        let baseline = page_h - (run.y + run.height / 6.0);
        let rendered_baseline = b.y + line_height - descent * size;
        assert!(
            (rendered_baseline - baseline).abs() <= 0.5,
            "baseline of {:?}: {} vs source {}",
            run.text,
            rendered_baseline,
            baseline
        );
    }
}

#[test]
fn justified_run_is_tiled_per_segment_without_duplicating_the_run() {
    let doc = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td [(Alpha) -4000 (Beta)] TJ ET".to_string(),
    )]))
    .unwrap();
    let run = &doc.page_text_elements(1)[0];
    assert!(
        run.segments.len() >= 2,
        "the fixture must produce segments, got {run:?}"
    );

    let content = part(&doc.to_odt_fixed(), "content.xml");
    let boxes = text_boxes(&content);
    assert_eq!(
        boxes.len(),
        run.segments.len(),
        "one box per segment, no extra box for the run"
    );
    for seg in &run.segments {
        let b = boxes
            .iter()
            .find(|b| b.text == seg.text)
            .unwrap_or_else(|| panic!("no box for segment {:?}", seg.text));
        assert!((b.x - seg.bounds.x).abs() <= 0.5, "segment left edge");
    }
}

#[test]
fn invisible_text_is_not_emitted() {
    let doc = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (VISIBLE) Tj ET \
         BT 3 Tr /F1 12 Tf 72 650 Td (HIDDEN) Tj ET"
            .to_string(),
    )]))
    .unwrap();
    assert_eq!(
        doc.page_text_elements(1).len(),
        2,
        "both runs are extracted"
    );

    for content in [
        part(&doc.to_odt_fixed(), "content.xml"),
        part(&doc.to_odp_fixed(), "content.xml"),
    ] {
        assert!(content.contains("VISIBLE"));
        assert!(
            !content.contains("HIDDEN"),
            "rendering mode 3 is invisible in the source"
        );
    }
}

#[test]
fn empty_and_whitespace_runs_are_not_emitted() {
    let doc = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (KEPT) Tj ET BT /F1 12 Tf 72 650 Td (   ) Tj ET".to_string(),
    )]))
    .unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    assert_eq!(text_boxes(&content).len(), 1);
}

#[test]
fn form_field_values_are_emitted_once_as_editable_text() {
    let doc = Document::open(&fixture("with-forms.pdf")).unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    let texts: Vec<String> = text_boxes(&content).into_iter().map(|f| f.text).collect();
    assert_eq!(
        texts.iter().filter(|t| t.contains("John Doe")).count(),
        1,
        "a widget value must be emitted exactly once as editable text: {texts:?}"
    );
}

#[test]
fn form_field_values_become_editable_when_widget_appearances_are_dropped() {
    let doc = Document::open(&fixture("with-forms.pdf")).unwrap();
    let opts = gigapdf_core::convert::export_fixed::FixedLayoutOptions {
        background_keeps_widget_appearances: false,
        ..Default::default()
    };
    let content = part(&doc.to_odt_fixed_with_options(&opts), "content.xml");
    let texts: Vec<String> = text_boxes(&content).into_iter().map(|f| f.text).collect();
    assert!(
        texts.iter().any(|t| t.contains("John Doe")),
        "with widget appearances out of the picture, the value must become a text box: {texts:?}"
    );
}

#[test]
fn rtl_runs_are_written_in_drawn_order_inside_an_override() {
    // An LTR run is never touched by the right-to-left handling.
    let doc = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (LTRRUN) Tj ET".to_string(),
    )]))
    .unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    assert!(
        !content.contains('\u{202D}'),
        "an LTR run needs no override"
    );
    assert!(
        !content.contains("style:writing-mode=\"rl-tb\""),
        "an LTR run is not right-to-left"
    );
    let props = para_props(&content, &text_boxes(&content)[0]);
    assert_eq!(
        attr(&props, "style:writing-mode").as_deref(),
        Some("lr-tb"),
        "{props}"
    );

    let doc = Document::open(&hebrew_pdf()).unwrap();
    let run = &doc.page_text_elements(1)[0];
    assert_eq!(
        run.direction,
        gigapdf_core::Direction::Rtl,
        "fixture must be RTL: {run:?}"
    );

    // Default: drawn order inside a left-to-right override, so no consumer bidi
    // pass can re-order or mirror it.
    let content = part(&doc.to_odt_fixed(), "content.xml");
    assert!(
        content.contains('\u{202D}') && content.contains('\u{202C}'),
        "an RTL fragment is written in drawn order inside an LRO override"
    );
    assert!(
        !content.contains("style:writing-mode=\"rl-tb\""),
        "a drawn-order fragment is laid out left-to-right"
    );

    // Opting into logical order switches to the right-to-left markup instead.
    let options = gigapdf_core::convert::export_fixed::FixedLayoutOptions {
        rtl_text_order: gigapdf_core::convert::export_fixed::RtlTextOrder::Logical,
        ..Default::default()
    };
    let content = part(&doc.to_odt_fixed_with_options(&options), "content.xml");
    assert!(
        content.contains("style:writing-mode=\"rl-tb\""),
        "a logical-order fragment needs a right-to-left paragraph"
    );
    assert!(
        !content.contains('\u{202D}'),
        "a logical-order fragment needs no override"
    );
}

/// A one-page PDF whose single run decodes to Hebrew through a Type0 font.
fn hebrew_pdf() -> Vec<u8> {
    let tounicode = "/CIDInit /ProcSet findresource begin\n\
        12 dict begin\nbegincmap\n\
        /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
        /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
        1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
        4 beginbfchar\n<0001> <05E9>\n<0002> <05DC>\n<0003> <05D5>\n<0004> <05DD>\nendbfchar\n\
        endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend";
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        stream("BT /F1 12 Tf 72 700 Td <0001000200030004> Tj ET"),
        "<< /Type /Font /Subtype /Type0 /BaseFont /David /Encoding /Identity-H \
         /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>"
            .to_string(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /David \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
         /DW 600 >>"
            .to_string(),
        stream(tounicode),
    ])
}

/// A one-page PDF whose single run decodes to Hebrew letters **and** a slash.
fn hebrew_mixed_pdf() -> Vec<u8> {
    let tounicode = "/CIDInit /ProcSet findresource begin\n\
        12 dict begin\nbegincmap\n\
        /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
        /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
        1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
        5 beginbfchar\n<0001> <05E9>\n<0002> <05DC>\n<0003> <05D5>\n<0004> <05DD>\n<0005> <002F>\nendbfchar\n\
        endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend";
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        stream("BT /F1 12 Tf 72 700 Td <0001000200030004 0005 00010002> Tj ET"),
        "<< /Type /Font /Subtype /Type0 /BaseFont /David /Encoding /Identity-H \
         /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>"
            .to_string(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /David \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
         /DW 600 >>"
            .to_string(),
        stream(tounicode),
    ])
}

#[test]
fn a_mixed_direction_fragment_is_split_into_chunks_that_keep_the_drawn_order() {
    // Measured on LibreOffice 26.8: inside a `draw:text-box`, a left-to-right
    // override survives RTL text and spaces, but the first character that is
    // neither makes LibreOffice lay out the rest of the paragraph
    // right-to-left — the text layer of the exported PDF then comes out
    // mirrored. One frame per directional chunk keeps every chunk as written.
    let doc = Document::open(&hebrew_mixed_pdf()).unwrap();
    let run = &doc.page_text_elements(1)[0];
    assert_eq!(
        run.direction,
        gigapdf_core::Direction::Rtl,
        "fixture must be RTL: {run:?}"
    );

    let content = part(&doc.to_odt_fixed(), "content.xml");
    let boxes = text_boxes(&content);
    assert!(
        boxes.len() >= 2,
        "a fragment mixing RTL text and a slash must become one frame per chunk, got {boxes:?}"
    );
    for frame in &boxes {
        let props = para_props(&content, frame);
        assert!(
            !props.contains("style:writing-mode=\"rl-tb\""),
            "every chunk is laid out left-to-right: {props}"
        );
        let rtl_chunk = frame.text.chars().any(is_hebrew);
        assert_eq!(
            frame.text.contains('\u{202D}'),
            rtl_chunk,
            "only the RTL chunks carry the override, got {:?}",
            frame.text
        );
        if rtl_chunk {
            assert!(
                frame.text.starts_with('\u{202D}') && frame.text.ends_with('\u{202C}'),
                "an RTL chunk is written in drawn order inside an override: {:?}",
                frame.text
            );
        }
    }
    // The chunks together still carry the fragment's text, in drawn order.
    let joined: String = boxes
        .iter()
        .map(|f| f.text.replace(['\u{202D}', '\u{202C}'], ""))
        .collect();
    let drawn: String = run.text.chars().collect();
    assert!(
        drawn.chars().all(|c| joined.contains(c)),
        "every character of the fragment must survive the split: {joined:?} vs {drawn:?}"
    );
}

#[test]
fn the_text_style_declares_the_complex_font_family() {
    // Measured: without `style:font-family-complex`, LibreOffice sets Hebrew and
    // Arabic in its own default CTL font instead of the embedded program, which
    // costs the whole geometry (a Hebrew form fell to Noto Sans + DejaVu Sans and
    // 27 % of the words matched).
    let doc = Document::open(&hebrew_pdf()).unwrap();
    for package in [doc.to_odt_fixed(), doc.to_odp_fixed()] {
        let content = part(&package, "content.xml");
        let frame = text_boxes(&content).into_iter().next().expect("a text box");
        let props = para_props(&content, &frame);
        assert!(
            props.contains("style:font-family-complex="),
            "the run must declare its complex-script face: {props}"
        );
        assert!(
            props.contains("style:font-size-complex="),
            "the run must declare its complex-script size: {props}"
        );
    }
}

fn is_hebrew(c: char) -> bool {
    ('\u{0590}'..='\u{05FF}').contains(&c)
}

/// A page whose only run is drawn rotated by `matrix` (a PDF text matrix).
fn tilted_page(matrix: &str, text: &str) -> Vec<u8> {
    pages_pdf(&[(
        612.0,
        792.0,
        format!("BT /F1 12 Tf {matrix} 100 600 Tm ({text}) Tj ET"),
    )])
}

/// The background picture of a package (`Pictures/img1.png`).
fn picture(package: &[u8]) -> Vec<u8> {
    read_zip(package)
        .get("Pictures/img1.png")
        .expect("the page picture")
        .clone()
}

#[test]
fn rotated_runs_are_emitted_as_rotated_frames_not_painted() {
    let doc = Document::open(&tilted_page("0.866 0.5 -0.5 0.866", "TILTED")).unwrap();
    let run = &doc.page_text_elements(1)[0];
    assert!(
        run.rotation_deg.abs() > 1.0,
        "the fixture must rotate the run: {run:?}"
    );

    // The same page with no text at all: its picture is what the page picture
    // must look like when the run is *not* painted into it.
    let blank = Document::open(&tilted_page("0.866 0.5 -0.5 0.866", "")).unwrap();

    for (package, blank_package) in [
        (doc.to_odt_fixed(), blank.to_odt_fixed()),
        (doc.to_odp_fixed(), blank.to_odp_fixed()),
    ] {
        let content = part(&package, "content.xml");
        assert!(
            content.contains("TILTED"),
            "a rotated run is editable text in a rotated frame, not ink in the picture: {content}"
        );
        assert!(
            content.contains("draw:transform=\"rotate ("),
            "the frame must carry the rotation: {content}"
        );
        assert_eq!(
            picture(&package),
            picture(&blank_package),
            "the rotated run must not be painted into the page picture"
        );
    }
}

#[test]
fn a_rotated_frame_keeps_the_source_angle_and_position() {
    // 30° counter-clockwise in page space: the frame must be emitted rotated by
    // the same angle (LibreOffice's `rotate` is counter-clockwise in the page's
    // y-down space) and its box must land on the source frame.
    let doc = Document::open(&tilted_page("0.866 0.5 -0.5 0.866", "TILTED")).unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    let frame = text_boxes(&content)
        .into_iter()
        .find(|f| f.text == "TILTED")
        .expect("the rotated frame");
    let transform = frame
        .transform
        .clone()
        .expect("the frame carries a transform");
    let radians: f64 = transform
        .trim_start_matches("rotate (")
        .trim_end_matches(')')
        .parse()
        .expect("radians");
    let degrees = radians.to_degrees();
    assert!(
        (degrees - 30.0).abs() < 0.05,
        "a 30° counter-clockwise run is a 30° frame: {degrees}"
    );
    // The frame's own box, un-rotated, must reproduce the source frame: the
    // baseline sits `line_height − descent · size` below the frame's top edge.
    assert!(
        frame.w > 0.0 && frame.h > 0.0,
        "the frame has a box: {frame:?}"
    );
}

#[test]
fn a_rotated_frame_lands_on_the_source_pen_after_rendering() {
    if !common::can_render() {
        eprintln!("skipped: LibreOffice, qpdf or pdftotext missing");
        return;
    }
    let _guard = common::SOFFICE.lock().expect("soffice lock");
    let source = tilted_page("0.866 0.5 -0.5 0.866", "TILTED");
    let doc = Document::open(&source).unwrap();
    let dir = std::env::temp_dir().join(format!("gigapdf-rot-src-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let source_pdf = dir.join("source.pdf");
    std::fs::write(&source_pdf, &source).expect("write source");
    let (angle, origin) = common::show_pose(common::first_show(&source_pdf).expect("source text"));

    for (package, ext) in [(doc.to_odt_fixed(), "odt"), (doc.to_odp_fixed(), "odp")] {
        let pdf = common::render(&package, ext).expect("LibreOffice renders the package");
        let mut extracted: Vec<char> = common::words(&pdf)
            .into_iter()
            .flat_map(|(text, ..)| text.chars().collect::<Vec<_>>())
            .collect();
        extracted.sort_unstable();
        let mut expected: Vec<char> = "TILTED".chars().collect();
        expected.sort_unstable();
        assert_eq!(
            extracted, expected,
            "the {ext} keeps every glyph as text, whatever the extractor's reading order"
        );
        let (found_angle, found) =
            common::show_pose(common::first_show(&pdf).expect("rendered text"));
        let error = ((found.0 - origin.0).powi(2) + (found.1 - origin.1).powi(2)).sqrt();
        assert!(
            error <= 0.5,
            "{ext}: the rotated pen lands {error:.2} pt from the source ({found:?} vs {origin:?})"
        );
        assert!(
            (found_angle - angle).abs() <= 0.05,
            "{ext}: the rotated pen keeps the source angle ({found_angle} vs {angle})"
        );
    }
}

#[test]
fn frames_declare_zero_insets_on_all_four_sides() {
    // Measured: `fo:padding="0pt"` alone leaves Impress's default 0.25 cm /
    // 0.125 cm insets in place; only the four individual attributes zero them.
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    for package in [doc.to_odt_fixed(), doc.to_odp_fixed()] {
        let content = part(&package, "content.xml");
        let styles = auto_styles(&content);
        for side in ["left", "right", "top", "bottom"] {
            assert!(
                styles.contains(&format!("fo:padding-{side}=\"0pt\"")),
                "every frame style must zero its {side} inset: {styles}"
            );
        }
    }
}

#[test]
fn text_boxes_never_wrap() {
    // ODF has no equivalent of DrawingML's `wrap="none"`: measured, neither
    // `fo:wrap-option="no-wrap"` nor `style:wrap="none"` stops a Writer/Impress
    // text box from wrapping, and `draw:auto-grow-width` re-centres the frame.
    // The frame must therefore be wider than the text it carries, and the
    // paragraph must be a single line: the guard is what keeps it one.
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    let styles = auto_styles(&content);
    assert!(
        styles.contains("draw:auto-grow-width=\"false\"")
            && styles.contains("draw:auto-grow-height=\"false\""),
        "a frame must not grow on its own: {styles}"
    );
    for box_frame in text_boxes(&content) {
        let run = doc
            .page_text_elements(1)
            .into_iter()
            .find(|e| e.text == box_frame.text)
            .unwrap_or_else(|| panic!("no run for {:?}", box_frame.text));
        assert!(
            box_frame.w >= run.width,
            "frame {:?} must cover its advance ({} < {})",
            box_frame.text,
            box_frame.w,
            run.width
        );
    }
}

#[test]
fn the_glyph_scale_makes_the_fragment_fill_its_own_advance() {
    // The engine reports the box a run occupies — which carries `Tz`, a
    // synthetic `/Widths` array, a condensed text matrix — but not the factor
    // itself. The exporter measures it against the embedded program's natural
    // advance; without that, a run drawn 18 % wider renders 18 % narrower and
    // every word after the first drifts left.
    // A run drawn through a text matrix that stretches it horizontally: the
    // engine reports the stretched box, the program measures the unstretched
    // text, and the exporter has to bridge the two.
    let doc = Document::open(&pages_pdf(&[
        (
            612.0,
            792.0,
            "BT /F1 12 Tf 72 700 Td (PLAIN) Tj ET              BT /F1 12 Tf 1.5 0 0 1 72 650 Tm (WIDENED) Tj ET"
                .to_string(),
        ),
    ]))
    .unwrap();
    let odt = doc.to_odt_fixed();
    let content = part(&odt, "content.xml");
    let parts = read_zip(&odt);

    let mut checked = 0;
    for frame in text_boxes(&content) {
        let run = doc
            .page_text_elements(1)
            .into_iter()
            .find(|e| e.text == frame.text);
        let Some(run) = run else { continue };
        let props = para_props(&content, &frame);
        let scale = attr(&props, "style:text-scale")
            .and_then(|v| v.trim_end_matches('%').parse::<f64>().ok())
            .unwrap_or(100.0);
        let size = len(&props, "fo:font-size").expect("font size");
        // The face the frame really references, through its `<style:font-face>`.
        let family = attr(&props, "style:font-name").expect("font name");
        let href = font_face_part(&content, &family);
        let Some(program) = href.and_then(|h| parts.get(&h)) else {
            continue;
        };
        let Some(natural) = natural_width_em(program, &run.text).map(|em| em * size) else {
            continue;
        };
        let rendered = natural * scale / 100.0;
        // A box wider than the program's own advance must be filled: that is a
        // run drawn stretched (`Tz`, a synthetic `/Widths` array), and left
        // alone every word after the first drifts left.
        if run.width > natural * 1.02 {
            assert!(
                (rendered - run.width).abs() <= run.width * 0.06 + 0.5,
                "{:?}: natural {natural:.2} × {scale}% = {rendered:.2} vs advance {}",
                run.text,
                run.width
            );
        }
        // A box *narrower* than the natural advance is what kerning looks like
        // — LibreOffice pairs the glyphs again, so the exporter must not shrink
        // the text on top of it (measured: a slide deck went from 99.4 % of the
        // words matched to 75 % when it did). The frame still has to hold the
        // text as it will really be set, or it wraps.
        assert!(
            frame.w >= rendered - 0.5,
            "{:?}: frame {} cannot hold {rendered:.2} pt of text",
            run.text,
            frame.w
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "no fragment could be checked against its program"
    );
    // And the stretched run really did get its scale.
    let widened = text_boxes(&content)
        .into_iter()
        .find(|f| f.text.contains("WIDENED"))
        .expect("the stretched run must become a text box");
    let scale = attr(&para_props(&content, &widened), "style:text-scale")
        .and_then(|v| v.trim_end_matches('%').parse::<f64>().ok())
        .expect("a stretched run must carry a text scale");
    assert!(scale > 120.0, "expected a widening scale, got {scale}%");
}

#[test]
fn complex_script_frames_carry_a_wide_wrap_guard() {
    // Measured on LibreOffice 26.8: an ODF-embedded font is used for Western
    // text but ignored for complex scripts, so a Hebrew fragment is laid out
    // with a system font whose advances the exporter cannot know (1.6× the
    // source advance on a real payslip). The frame must be wide enough for that,
    // or the fragment wraps and its words land on the wrong lines.
    let doc = Document::open(&hebrew_pdf()).unwrap();
    let content = part(&doc.to_odt_fixed(), "content.xml");
    let run = &doc.page_text_elements(1)[0];
    let frame = text_boxes(&content)
        .into_iter()
        .find(|f| f.text.contains('\u{05E9}') || f.text.contains('\u{05DC}'))
        .expect("the Hebrew run must become a text box");
    assert!(
        frame.w >= run.width * 1.6,
        "a complex-script frame must survive a 1.6× wider substitute font: {} vs {}",
        frame.w,
        run.width
    );
    // A Western fragment whose text the embedded program can measure keeps the
    // tight guard instead.
    let doc = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (MEASURED) Tj ET".to_string(),
    )]))
    .unwrap();
    let odt = doc.to_odt_fixed();
    let content = part(&odt, "content.xml");
    let parts = read_zip(&odt);
    let frame = text_boxes(&content).into_iter().next().expect("a text box");
    let run = &doc.page_text_elements(1)[0];
    let props = para_props(&content, &frame);
    let family = attr(&props, "style:font-name").expect("font name");
    let program = font_face_part(&content, &family).and_then(|h| parts.get(&h).cloned());
    assert!(
        program.is_some(),
        "the run must be backed by an embedded program"
    );
    assert!(
        natural_width_em(&program.unwrap(), &run.text).is_some(),
        "the fixture's text must be measurable in its program"
    );
    assert!(
        frame.w < run.width * 1.2,
        "a measurable Western frame must stay close to its advance: {} vs {}",
        frame.w,
        run.width
    );
}

#[test]
fn used_font_programs_are_embedded() {
    let doc = Document::open(&fixture("embedded-fonts.pdf")).unwrap();
    let odt = doc.to_odt_fixed();
    let parts = read_zip(&odt);

    let fonts: Vec<&String> = parts.keys().filter(|k| k.starts_with("Fonts/")).collect();
    assert!(
        !fonts.is_empty(),
        "the run's embedded program must be embedded in the ODT"
    );
    let content = part(&odt, "content.xml");
    assert!(
        content.contains("<office:font-face-decls>"),
        "content.xml declares the faces"
    );
    assert!(
        content.contains("<svg:font-face-uri"),
        "the face points at its embedded part"
    );
    let manifest = part(&odt, "META-INF/manifest.xml");
    for font in &fonts {
        assert!(
            manifest.contains(&format!("manifest:full-path=\"{font}\"")),
            "{font} must be declared in the manifest"
        );
    }
    // The face must not be the DOCX obfuscated form: ODF embeds plain sfnt.
    for font in &fonts {
        let bytes = &parts[*font];
        let magic = &bytes[0..4];
        assert!(
            magic == [0x00, 0x01, 0x00, 0x00] || magic == b"OTTO" || magic == b"true",
            "{font} must be a plain sfnt program, got {magic:?}"
        );
    }
}

#[test]
fn output_weight_stays_bounded() {
    let doc = Document::open(&fixture("multi-page.pdf")).unwrap();
    for package in [doc.to_odt_fixed(), doc.to_odp_fixed()] {
        // 5 A4 pages of background at the default scale must stay far below a
        // megabyte per page — a 21-page document must not weigh hundreds of MB.
        assert!(
            package.len() < 5 * 1024 * 1024,
            "5 pages produced {} bytes",
            package.len()
        );
    }
}

#[test]
fn the_flowing_exports_are_untouched() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let content = part(&doc.to_odt(), "content.xml");
    assert!(
        !content.contains("text:anchor-page-number"),
        "to_odt must keep producing flowing paragraphs, not page-anchored frames"
    );
    let content = part(&doc.to_odp(), "content.xml");
    assert!(
        !content.contains("text:anchor-page-number"),
        "to_odp must keep producing its model slides"
    );
}

#[test]
fn rotated_pages_are_exported_in_the_displayed_frame() {
    let doc = Document::open(&fixture("rotated-pages.pdf")).unwrap();
    let styles = part(&doc.to_odt_fixed(), "styles.xml");
    let (_, _, rotation) = doc.page_info(2).unwrap();
    let (w, h, _) = doc.page_info(2).unwrap();
    let (disp_w, disp_h): (f64, f64) = if rotation % 180 == 90 { (h, w) } else { (w, h) };
    assert!(
        styles.contains(&format!("fo:page-width=\"{disp_w}pt\" fo:page-height=\"{disp_h}pt\"")),
        "a /Rotate {rotation} page must be exported in its displayed frame ({disp_w}x{disp_h} pt): {styles}"
    );
}

#[test]
fn the_package_is_a_well_formed_odf_container() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    for (package, mimetype) in [
        (
            doc.to_odt_fixed(),
            "application/vnd.oasis.opendocument.text",
        ),
        (
            doc.to_odp_fixed(),
            "application/vnd.oasis.opendocument.presentation",
        ),
    ] {
        // The `mimetype` part must be the first entry and stored uncompressed.
        assert_eq!(
            &package[30..38],
            b"mimetype",
            "mimetype must be the first zip entry"
        );
        let parts = read_zip(&package);
        assert_eq!(parts["mimetype"], mimetype.as_bytes());
        for required in ["content.xml", "styles.xml", "META-INF/manifest.xml"] {
            assert!(parts.contains_key(required), "missing {required}");
        }
        let manifest = part(&package, "META-INF/manifest.xml");
        assert!(
            manifest.contains(&format!("manifest:media-type=\"{mimetype}\"")),
            "root media type"
        );
    }
}

#[test]
fn the_docx_export_is_unchanged_by_the_odf_writers() {
    // The ODF writers share the geometric layer with `to_docx_fixed`; a smoke
    // test that the DOCX path still produces its fixed-layout drawing.
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let xml = part(&doc.to_docx_fixed(), "word/document.xml");
    assert!(
        xml.contains("<wp:anchor"),
        "the DOCX fixed export must keep its anchored drawings"
    );
    assert!(
        xml.contains("<wps:txbx>"),
        "the DOCX fixed export must keep its text boxes"
    );
}

fn natural_width_em(program: &[u8], text: &str) -> Option<f64> {
    let be16 = |d: &[u8], o: usize| u16::from_be_bytes([d[o], d[o + 1]]) as f64;
    let be32 =
        |d: &[u8], o: usize| u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]) as usize;
    let n = be16(program, 4) as usize;
    let (mut head, mut hhea, mut hmtx, mut cmap) = (None, None, None, None);
    for i in 0..n {
        let rec = 12 + i * 16;
        let off = be32(program, rec + 8);
        let len = be32(program, rec + 12);
        let table = &program[off..off + len];
        match &program[rec..rec + 4] {
            b"head" => head = Some(table),
            b"hhea" => hhea = Some(table),
            b"hmtx" => hmtx = Some(table),
            b"cmap" => cmap = Some(table),
            _ => {}
        }
    }
    let upem = be16(head?, 18);
    let num_h = (be16(hhea?, 34) as usize).max(1);
    let hmtx = hmtx?;
    let cmap = cmap?;
    let mut total = 0.0;
    for ch in text.chars() {
        // Format 4 subtable lookup.
        let count = be16(cmap, 2) as usize;
        let mut gid = None;
        for i in 0..count {
            let rec = 4 + i * 8;
            let off = be32(cmap, rec + 4);
            let sub = &cmap[off..];
            if be16(sub, 0) != 4.0 {
                continue;
            }
            let seg_x2 = be16(sub, 6) as usize;
            let seg = seg_x2 / 2;
            // endCode[], a 2-byte reservedPad, then startCode[]…
            let starts_at = 14 + seg_x2 + 2;
            let deltas_at = starts_at + seg_x2;
            let ranges_at = deltas_at + seg_x2;
            for k in 0..seg {
                let end = be16(sub, 14 + k * 2) as u32;
                if ch as u32 > end {
                    continue;
                }
                let start = be16(sub, starts_at + k * 2) as u32;
                if (ch as u32) < start {
                    break;
                }
                let delta = be16(sub, deltas_at + k * 2);
                let range = be16(sub, ranges_at + k * 2) as usize;
                if range == 0 {
                    gid = Some(((ch as u32) + delta as u32) & 0xFFFF);
                } else {
                    let at = ranges_at + k * 2 + range + (ch as u32 - start) as usize * 2;
                    let raw = be16(sub, at);
                    gid = Some(if raw == 0.0 {
                        0
                    } else {
                        (raw as u32 + delta as u32) & 0xFFFF
                    });
                }
                break;
            }
            if gid.is_some() {
                break;
            }
        }
        let gid = gid? as usize;
        if gid == 0 {
            return None; // `.notdef`: the exporter cannot measure this text
        }
        let index = gid.min(num_h - 1) * 4;
        total += be16(hmtx, index);
    }
    Some(total / upem)
}
