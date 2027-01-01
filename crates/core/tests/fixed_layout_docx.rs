//! Contract tests for the **fixed-layout** (1:1) DOCX export — `Document::to_docx_fixed`.
//!
//! The flowing export (`to_docx`) rebuilds paragraphs and throws the page
//! geometry away; this one must keep it: one page per source page at the source
//! page size, a text-free page picture behind, and one absolutely positioned
//! text box per visible text fragment at the fragment's exact box.

mod common;

use gigapdf_core::convert::zip::read_zip;
use gigapdf_core::Document;

const EMU_PER_PT: f64 = 12700.0;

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

fn doc_xml(docx: &[u8]) -> String {
    let parts = read_zip(docx);
    String::from_utf8(
        parts
            .get("word/document.xml")
            .expect("word/document.xml")
            .clone(),
    )
    .expect("document.xml is UTF-8")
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

/// One anchored drawing (`<wp:anchor>…</wp:anchor>`) of the emitted document.
#[derive(Debug, Default)]
struct Anchor {
    behind: bool,
    relative_height: usize,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    text_box: bool,
    text: String,
}

fn anchors(xml: &str) -> Vec<Anchor> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<wp:anchor") {
        let after = &rest[start..];
        let end = after
            .find("</wp:anchor>")
            .map(|e| e + "</wp:anchor>".len())
            .unwrap_or(after.len());
        let block = &after[..end];
        rest = &after[end..];
        let mut a = Anchor {
            behind: attr(block, "behindDoc").as_deref() == Some("1"),
            relative_height: attr(block, "relativeHeight")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            ..Default::default()
        };
        if let Some(extent) = block.find("<wp:extent") {
            let e = &block[extent..];
            let e = &e[..e.find("/>").unwrap_or(e.len())];
            a.w = attr(e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0.0) / EMU_PER_PT;
            a.h = attr(e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0.0) / EMU_PER_PT;
        }
        let offsets: Vec<f64> = block
            .match_indices("<wp:posOffset>")
            .map(|(i, _)| {
                let tail = &block[i + "<wp:posOffset>".len()..];
                let end = tail.find('<').unwrap_or(tail.len());
                tail[..end].trim().parse::<f64>().unwrap_or(0.0) / EMU_PER_PT
            })
            .collect();
        if offsets.len() >= 2 {
            a.x = offsets[0];
            a.y = offsets[1];
        }
        a.text_box = block.contains("<wps:txbx>");
        let mut text = String::new();
        let mut cursor = 0usize;
        while let Some(offset) = block[cursor..].find("<w:t") {
            let start = cursor + offset;
            let after = &block[start + 4..];
            // `<w:t>` or `<w:t xml:space="preserve">` — never `<w:txbx…>`.
            if !(after.starts_with('>') || after.starts_with(' ')) {
                cursor = start + 4;
                continue;
            }
            let Some(gt) = block[start..].find('>') else {
                break;
            };
            let body = &block[start + gt + 1..];
            let Some(close) = body.find("</w:t>") else {
                break;
            };
            text.push_str(&body[..close]);
            cursor = start + gt + 1 + close + "</w:t>".len();
        }
        a.text = text
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">");
        out.push(a);
    }
    out
}

fn text_boxes(xml: &str) -> Vec<Anchor> {
    anchors(xml).into_iter().filter(|a| a.text_box).collect()
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("read fixture {path}: {e}"))
}

// ── the contract ────────────────────────────────────────────────────────────

#[test]
fn one_section_per_source_page_at_the_source_page_size() {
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

    let xml = doc_xml(&doc.to_docx_fixed());

    assert_eq!(
        count(&xml, "<w:sectPr"),
        3,
        "one section per source page: {xml}"
    );
    for (w, h) in [(200.0f64, 300.0f64), (400.0, 500.0), (612.0, 792.0)] {
        let tw = (w * 20.0).round() as i64;
        let th = (h * 20.0).round() as i64;
        assert!(
            xml.contains(&format!("w:w=\"{tw}\" w:h=\"{th}\"")),
            "page {w}x{h} pt must become a {tw}x{th} twip section"
        );
    }
}

#[test]
fn page_margins_are_zero() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let xml = doc_xml(&doc.to_docx_fixed());

    let mars: Vec<&str> = xml
        .match_indices("<w:pgMar")
        .map(|(i, _)| &xml[i..])
        .collect();
    assert!(!mars.is_empty(), "the export must set page margins");
    for m in mars {
        let m = &m[..m.find("/>").unwrap_or(m.len())];
        for side in ["w:top", "w:right", "w:bottom", "w:left"] {
            assert_eq!(attr(m, side).as_deref(), Some("0"), "{side} must be zero");
        }
    }
}

#[test]
fn every_page_gets_a_full_page_background_image_behind_the_text() {
    let doc = Document::open(&fixture("multi-page.pdf")).unwrap();
    let docx = doc.to_docx_fixed();
    let xml = doc_xml(&docx);
    let pages = doc.page_count();

    let backgrounds: Vec<Anchor> = anchors(&xml).into_iter().filter(|a| !a.text_box).collect();
    assert_eq!(backgrounds.len(), pages, "one background picture per page");
    for bg in &backgrounds {
        assert!(bg.behind, "the page picture must sit behind the text boxes");
        assert!(
            bg.x.abs() < 0.5 && bg.y.abs() < 0.5,
            "page picture at the page origin, got {bg:?}"
        );
        assert!(
            (bg.w - 612.0).abs() < 0.5 && (bg.h - 792.0).abs() < 0.5,
            "page picture covers the page, got {bg:?}"
        );
    }
    let parts = read_zip(&docx);
    let media = parts
        .keys()
        .filter(|k| k.starts_with("word/media/"))
        .count();
    assert_eq!(media, pages, "one image part per page");
}

#[test]
fn every_visible_fragment_gets_exactly_one_text_box() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let xml = doc_xml(&doc.to_docx_fixed());
    let expected: Vec<String> = doc
        .page_text_elements(1)
        .into_iter()
        .filter(|e| !e.text.trim().is_empty())
        .map(|e| e.text)
        .collect();

    let boxes = text_boxes(&xml);
    assert_eq!(boxes.len(), expected.len(), "one box per visible run");
    for text in &expected {
        let hits = boxes.iter().filter(|b| &b.text == text).count();
        assert_eq!(hits, 1, "{text:?} must be emitted exactly once");
    }
}

#[test]
fn text_box_geometry_matches_the_engine_box() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let xml = doc_xml(&doc.to_docx_fixed());
    let boxes = text_boxes(&xml);
    let page_h = 792.0;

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
            (b.w - run.width).abs() <= 0.5,
            "width of {:?}: {} vs engine {}",
            run.text,
            b.w,
            run.width
        );
        // The box bottom carries the baseline: engine box = [baseline − 0.2·size,
        // baseline + size], so the baseline sits at y + height/6 in page space.
        let baseline = page_h - (run.y + run.height / 6.0);
        let bottom = b.y + b.h;
        assert!(
            bottom >= baseline + 0.05 * run.font_size - 0.5
                && bottom <= baseline + 0.40 * run.font_size + 0.5,
            "box bottom {bottom} must sit one font descent below the baseline {baseline} for {:?}",
            run.text
        );
    }
}

#[test]
fn justified_run_is_tiled_per_segment_without_duplicating_the_run() {
    // One `TJ` with a real jump → the engine reports two positioned segments.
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

    let xml = doc_xml(&doc.to_docx_fixed());
    let boxes = text_boxes(&xml);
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
fn invisible_text_is_kept_under_the_background() {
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

    let xml = doc_xml(&doc.to_docx_fixed());
    let boxes = text_boxes(&xml);
    let visible = boxes
        .iter()
        .find(|b| b.text == "VISIBLE")
        .expect("visible box");
    assert!(!visible.behind, "visible text stays above the background");
    let hidden = boxes
        .iter()
        .find(|b| b.text == "HIDDEN")
        .expect("hidden text remains extractable");
    assert!(
        hidden.behind && hidden.relative_height < 1,
        "invisible text sits below the background"
    );
}

#[test]
fn invisible_text_is_extractable_after_rendering_without_adding_ink() {
    if !common::can_convert() {
        eprintln!("skipped: LibreOffice or pdftotext missing");
        return;
    }
    let _guard = common::SOFFICE.lock().expect("soffice lock");
    let source = pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (VISIBLE) Tj ET \
         BT 3 Tr /F1 12 Tf 72 650 Td (HIDDEN) Tj ET"
            .to_string(),
    )]);
    let pdf = common::render(&Document::open(&source).unwrap().to_docx_fixed(), "docx")
        .expect("LibreOffice renders the DOCX");
    let words = common::words(&pdf);
    for expected in ["VISIBLE", "HIDDEN"] {
        assert!(
            words.iter().any(|(text, ..)| text == expected),
            "missing {expected}: {words:?}"
        );
    }
    let visible_only = pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (VISIBLE) Tj ET".to_string(),
    )]);
    let visible_pdf = common::render(
        &Document::open(&visible_only).unwrap().to_docx_fixed(),
        "docx",
    )
    .expect("LibreOffice renders the visible-only DOCX");
    let expected = ink_bbox(&visible_pdf);
    let found = ink_bbox(&pdf);
    assert_eq!(expected, found, "invisible text must add no ink");
}

#[test]
fn occluded_text_stays_searchable_and_only_its_visible_suffix_is_painted() {
    let visible_suffix = "HIDDEN....";
    let content = format!(
        "BT /F1 12 Tf 50 200 Td ({visible_suffix}) Tj ET \
         BT /F1 12 Tf 50 120 Td (GONE) Tj ET \
         1 1 1 rg 45 190 45 30 re f \
         1 1 1 rg 40 110 120 30 re f"
    );
    let doc = Document::open(&pages_pdf(&[(612.0, 792.0, content)])).unwrap();
    let run = &doc.page_text_elements(1)[0];
    assert!(
        run.x < 95.0 && run.x + run.width > 95.0,
        "the first cover is partial"
    );

    let docx = doc.to_docx_fixed();
    let xml = doc_xml(&docx);
    let boxes = text_boxes(&xml);
    for text in [visible_suffix, "GONE"] {
        let hidden = boxes
            .iter()
            .find(|b| b.text == text)
            .unwrap_or_else(|| panic!("missing {text}"));
        assert!(
            hidden.behind && hidden.relative_height < 1,
            "{text} must stay below its cover"
        );
    }

    let blank = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "1 1 1 rg 45 190 45 30 re f 1 1 1 rg 40 110 120 30 re f".to_string(),
    )]))
    .unwrap();
    assert_ne!(
        picture(&docx),
        picture(&blank.to_docx_fixed()),
        "the visible dotted suffix must survive in the page picture"
    );
}

#[test]
fn empty_and_whitespace_runs_are_not_emitted() {
    let doc = Document::open(&pages_pdf(&[(
        612.0,
        792.0,
        "BT /F1 12 Tf 72 700 Td (KEPT) Tj ET BT /F1 12 Tf 72 650 Td (   ) Tj ET".to_string(),
    )]))
    .unwrap();
    let xml = doc_xml(&doc.to_docx_fixed());
    assert_eq!(text_boxes(&xml).len(), 1);
}

#[test]
fn form_field_values_are_emitted_once_as_editable_text() {
    // The appearance's borders stay in the picture, but its value must be real
    // text — baking it into the picture makes it disappear from text extraction.
    let doc = Document::open(&fixture("with-forms.pdf")).unwrap();
    let xml = doc_xml(&doc.to_docx_fixed());
    assert_eq!(
        count(&xml, "John Doe"),
        1,
        "a widget value must be emitted exactly once as editable text: {xml}"
    );
}

#[test]
fn form_field_values_become_editable_when_widget_appearances_are_dropped() {
    let doc = Document::open(&fixture("with-forms.pdf")).unwrap();
    let opts = gigapdf_core::convert::export_fixed::FixedLayoutOptions {
        background_keeps_widget_appearances: false,
        ..Default::default()
    };
    let xml = doc_xml(&doc.to_docx_fixed_with_options(&opts));
    assert!(
        xml.contains("John Doe"),
        "with widget appearances out of the picture, the value must become a text box"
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
    let xml = doc_xml(&doc.to_docx_fixed());
    assert!(
        !xml.contains("<w:bidi/>"),
        "an LTR run must not be marked bidi"
    );
    assert!(!xml.contains('\u{202D}'), "an LTR run needs no override");

    // A Hebrew run through a ToUnicode-mapped Type0 font.
    let hebrew = hebrew_pdf();
    let doc = Document::open(&hebrew).unwrap();
    let run = &doc.page_text_elements(1)[0];
    assert_eq!(
        run.direction,
        gigapdf_core::Direction::Rtl,
        "fixture must be RTL: {run:?}"
    );

    // Default: the fragment is laid out from its drawn order inside a
    // left-to-right override, so no consumer bidi pass can re-order or mirror it.
    let xml = doc_xml(&doc.to_docx_fixed());
    assert!(
        xml.contains('\u{202D}') && xml.contains('\u{202C}'),
        "an RTL fragment is written in drawn order inside an LRO override"
    );
    assert!(
        !xml.contains("<w:bidi/>"),
        "a drawn-order fragment is not a bidi paragraph"
    );

    // Opting into logical order switches to the bidi markup instead.
    let options = gigapdf_core::convert::export_fixed::FixedLayoutOptions {
        rtl_text_order: gigapdf_core::convert::export_fixed::RtlTextOrder::Logical,
        ..Default::default()
    };
    let xml = doc_xml(&doc.to_docx_fixed_with_options(&options));
    assert!(
        xml.contains("<w:bidi/>"),
        "a logical-order fragment needs a bidi paragraph"
    );
    assert!(
        xml.contains("<w:rtl/>"),
        "a logical-order fragment needs an rtl run"
    );
    assert!(
        !xml.contains('\u{202D}'),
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

/// A page whose only run is drawn with the PDF text matrix `matrix`.
fn rotated_page(matrix: &str, text: &str) -> Vec<u8> {
    pages_pdf(&[(
        612.0,
        792.0,
        format!("BT /F1 12 Tf {matrix} 100 600 Tm ({text}) Tj ET"),
    )])
}

/// The page picture of a package (`word/media/image1.png`).
fn picture(docx: &[u8]) -> Vec<u8> {
    read_zip(docx)
        .get("word/media/image1.png")
        .expect("the page picture")
        .clone()
}

#[test]
fn quarter_turn_runs_are_emitted_as_vertical_text_boxes() {
    // Measured on LibreOffice 26.8: an ordinary Writer text box is not drawn
    // rotated (`a:xfrm@rot`, VML `rotation`, a group rotation and
    // `wps:bodyPr@rot` are ignored), but `wps:bodyPr@vert` turns the text: `vert270`
    // runs it bottom-to-top, `vert` top-to-bottom.
    let up = Document::open(&rotated_page("0 1 -1 0", "SIDE")).unwrap();
    let blank = Document::open(&rotated_page("0 1 -1 0", "")).unwrap();
    let run = &up.page_text_elements(1)[0];
    assert!(
        (run.rotation_deg.abs() - 90.0).abs() < 0.01,
        "the fixture turns the run a quarter turn: {run:?}"
    );

    let xml = doc_xml(&up.to_docx_fixed());
    assert!(
        xml.contains("SIDE"),
        "the quarter-turn run is editable text: {xml}"
    );
    assert!(
        xml.contains("vert=\"vert270\""),
        "a run drawn upwards is a bottom-to-top text box: {xml}"
    );
    assert_eq!(
        picture(&up.to_docx_fixed()),
        picture(&blank.to_docx_fixed()),
        "the quarter-turn run must not be painted into the page picture"
    );

    // The mirror case: a run turned the other way runs top-to-bottom.
    let down = Document::open(&rotated_page("0 -1 1 0", "SIDE")).unwrap();
    let xml = doc_xml(&down.to_docx_fixed());
    assert!(
        xml.contains("vert=\"vert\""),
        "a run drawn downwards is a top-to-bottom text box: {xml}"
    );
}

#[test]
fn arbitrary_angle_runs_keep_source_ink_and_a_searchable_underlay() {
    let tilted = Document::open(&rotated_page("0.866 0.5 -0.5 0.866", "TILTED")).unwrap();
    let blank = Document::open(&rotated_page("0.866 0.5 -0.5 0.866", "")).unwrap();
    let docx = tilted.to_docx_fixed();
    let xml = doc_xml(&docx);
    let boxes: Vec<Anchor> = text_boxes(&xml)
        .into_iter()
        .filter(|b| b.text == "TILTED")
        .collect();
    assert_eq!(
        boxes.len(),
        1,
        "one searchable copy of the rotated run: {xml}"
    );
    assert!(
        boxes[0].behind && boxes[0].relative_height < 1,
        "the searchable copy sits below the background"
    );
    assert!(
        !xml.contains("fromWordArt=\"1\""),
        "WordArt distorts the source glyphs: {xml}"
    );
    assert_ne!(
        picture(&docx),
        picture(&blank.to_docx_fixed()),
        "the picture keeps the exact rotated source ink"
    );
}

fn ink_bbox(pdf: &std::path::Path) -> (f64, f64, f64, f64) {
    let rendered = std::process::Command::new("pdftoppm")
        .args(["-f", "1", "-l", "1", "-r", "72", "-gray", "-singlefile"])
        .arg(pdf)
        .output()
        .expect("pdftoppm");
    assert!(rendered.status.success(), "pdftoppm failed");
    let data = rendered.stdout;
    let mut cursor = 0usize;
    let mut token = || {
        while data[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let start = cursor;
        while !data[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        &data[start..cursor]
    };
    assert_eq!(token(), b"P5");
    let w = String::from_utf8_lossy(token()).parse::<usize>().unwrap();
    let h = String::from_utf8_lossy(token()).parse::<usize>().unwrap();
    assert_eq!(token(), b"255");
    let pixels = &data[cursor + 1..];
    assert_eq!(pixels.len(), w * h);

    let mut bbox = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for y in 0..h {
        for x in 0..w {
            if pixels[y * w + x] < 200 {
                bbox.0 = bbox.0.min(x as f64);
                bbox.1 = bbox.1.min(y as f64);
                bbox.2 = bbox.2.max(x as f64 + 1.0);
                bbox.3 = bbox.3.max(y as f64 + 1.0);
            }
        }
    }
    bbox
}

#[test]
fn arbitrary_angle_run_keeps_its_ink_and_stays_searchable() {
    if !common::can_convert() {
        eprintln!("skipped: LibreOffice or pdftotext missing");
        return;
    }
    let _guard = common::SOFFICE.lock().expect("soffice lock");
    let source = rotated_page("0.866 0.5 -0.5 0.866", "TILTED");
    let pdf = common::render(&Document::open(&source).unwrap().to_docx_fixed(), "docx")
        .expect("LibreOffice renders the DOCX");
    assert!(
        common::words(&pdf)
            .iter()
            .any(|(text, ..)| text == "TILTED"),
        "the searchable underlay survives the DOCX → PDF round-trip"
    );

    let dir = std::env::temp_dir().join(format!("gigapdf-arbitrary-src-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let source_pdf = dir.join("source.pdf");
    std::fs::write(&source_pdf, &source).expect("write source");
    let expected = ink_bbox(&source_pdf);
    let found = ink_bbox(&pdf);
    for (name, a, b) in [
        ("left", expected.0, found.0),
        ("top", expected.1, found.1),
        ("right", expected.2, found.2),
        ("bottom", expected.3, found.3),
    ] {
        assert!(
            (a - b).abs() <= 2.0,
            "{name} ink edge differs: source {a}, output {b}"
        );
    }
}

#[test]
fn a_quarter_turn_box_lands_on_the_source_pen_after_rendering() {
    if !common::can_render() {
        eprintln!("skipped: LibreOffice, qpdf or pdftotext missing");
        return;
    }
    let _guard = common::SOFFICE.lock().expect("soffice lock");
    let source = rotated_page("0 1 -1 0", "SIDE");
    let dir = std::env::temp_dir().join(format!("gigapdf-rot-docx-src-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let source_pdf = dir.join("source.pdf");
    std::fs::write(&source_pdf, &source).expect("write source");
    let (angle, origin) = common::show_pose(common::first_show(&source_pdf).expect("source text"));

    let pdf = common::render(&Document::open(&source).unwrap().to_docx_fixed(), "docx")
        .expect("LibreOffice renders the DOCX");
    assert!(
        common::words(&pdf).iter().any(|(text, ..)| text == "SIDE"),
        "the DOCX keeps the word as text"
    );
    let (found_angle, found) = common::show_pose(common::first_show(&pdf).expect("rendered text"));
    let error = ((found.0 - origin.0).powi(2) + (found.1 - origin.1).powi(2)).sqrt();
    assert!(
        error <= 0.5,
        "the quarter-turn pen lands {error:.2} pt from the source ({found:?} vs {origin:?})"
    );
    assert!(
        (found_angle - angle).abs() <= 0.05,
        "the quarter-turn keeps the source angle ({found_angle} vs {angle})"
    );
}

#[test]
fn used_font_programs_are_embedded() {
    let doc = Document::open(&fixture("embedded-fonts.pdf")).unwrap();
    let docx = doc.to_docx_fixed();
    let parts = read_zip(&docx);

    let fonts: Vec<&String> = parts
        .keys()
        .filter(|k| k.starts_with("word/fonts/"))
        .collect();
    assert!(
        !fonts.is_empty(),
        "the run's embedded program must be embedded in the DOCX"
    );
    let table = String::from_utf8(parts["word/fontTable.xml"].clone()).unwrap();
    assert!(
        table.contains("<w:embedRegular"),
        "fontTable declares the face: {table}"
    );
    assert!(parts.contains_key("word/_rels/fontTable.xml.rels"));
}

#[test]
fn output_weight_stays_bounded() {
    let doc = Document::open(&fixture("multi-page.pdf")).unwrap();
    let docx = doc.to_docx_fixed();
    // 5 A4 pages of background at the default scale must stay far below a megabyte
    // per page — a 21-page document must not weigh hundreds of megabytes.
    assert!(
        docx.len() < 5 * 1024 * 1024,
        "5 pages produced {} bytes",
        docx.len()
    );
}

#[test]
fn the_flowing_export_is_untouched() {
    let doc = Document::open(&fixture("simple-text.pdf")).unwrap();
    let xml = doc_xml(&doc.to_docx());
    assert!(
        !xml.contains("<wp:anchor"),
        "to_docx must keep producing flowing paragraphs, not positioned drawings"
    );
}

#[test]
fn flowing_pdf_blocks_do_not_reflow_through_detected_columns() {
    let block = gigapdf_core::model::Block {
        kind: gigapdf_core::model::BlockKind::Paragraph(gigapdf_core::model::Paragraph {
            style: gigapdf_core::model::ParagraphStyle {
                indent_left_pt: 630.0,
                ..Default::default()
            },
            runs: vec![gigapdf_core::model::Inline::Run(
                gigapdf_core::model::InlineRun {
                    text: "Branded content factory".to_string(),
                    ..Default::default()
                },
            )],
            ..Default::default()
        }),
        paint_order: Some(0),
        ..Default::default()
    };
    let mut section = gigapdf_core::model::Section {
        pages: vec![gigapdf_core::model::Page {
            blocks: vec![block],
            absolute: false,
        }],
        ..Default::default()
    };
    section.geometry.column_count = 2;
    let model = gigapdf_core::model::Document {
        sections: vec![section],
        ..Default::default()
    };

    let xml = doc_xml(&gigapdf_core::convert::export_model::docx_from_model(
        &model,
    ));
    assert!(
        !xml.contains("<w:cols"),
        "PDF blocks already carry their horizontal position; a column flow moves and clips them: {xml}"
    );
}

#[test]
fn rotated_pages_are_exported_in_the_displayed_frame() {
    let doc = Document::open(&fixture("rotated-pages.pdf")).unwrap();
    let xml = doc_xml(&doc.to_docx_fixed());
    let (_, _, rotation) = doc.page_info(2).unwrap();
    let (w, h, _) = doc.page_info(2).unwrap();
    let (disp_w, disp_h): (f64, f64) = if rotation % 180 == 90 { (h, w) } else { (w, h) };
    let tw = (disp_w * 20.0).round() as i64;
    let th = (disp_h * 20.0).round() as i64;
    assert!(
        xml.contains(&format!("w:w=\"{tw}\" w:h=\"{th}\"")),
        "a /Rotate {rotation} page must be exported in its displayed frame ({disp_w}x{disp_h} pt)"
    );
}
