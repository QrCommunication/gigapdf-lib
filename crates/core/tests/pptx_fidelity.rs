//! Contract of the 1:1 PDF → PPTX export (`Document::to_pptx_fixed`).
//!
//! A converted deck must be a real, editable presentation that renders the
//! source page 1:1:
//!
//! * one slide per source page, at the source page size;
//! * every **visible** text run emitted **exactly once**, as an editable
//!   DrawingML text box whose frame is the run's own box (left edge = pen
//!   origin, top edge = baseline + one em, so a renderer that drops the first
//!   baseline one em below the frame top lands the glyphs on the source
//!   baseline) — within ±0.5 pt;
//! * nothing emitted twice: not the page background, not an annotation's text;
//! * text the rasteriser does not paint (invisible rendering mode, zero alpha,
//!   covered by later opaque content) is kept **under** the opaque background
//!   picture — present in the deck, never visible on the slide;
//! * a run whose glyphs are placed by the PDF at explicit positions
//!   (justified / kerned) keeps one box per positioned fragment, while a line
//!   drawn glyph by glyph at its natural advance stays a single editable box;
//! * fonts are carried over (embedded) so the renderer uses the source glyphs.
//!
//! These tests were written before the exporter (TDD) and drive its design.

use gigapdf_core::convert::zip::read_zip;
use gigapdf_core::Document;

// ───────────────────────────── PDF fixture builder ─────────────────────────

/// Assemble a classic-xref PDF from `(object number, body)` pairs.
fn build_pdf(objects: &[(u32, String)]) -> Vec<u8> {
    let mut out: Vec<u8> = b"%PDF-1.7\n".to_vec();
    let mut offsets = std::collections::BTreeMap::new();
    for (num, body) in objects {
        offsets.insert(*num, out.len());
        out.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
    }
    let max = objects.iter().map(|(n, _)| *n).max().unwrap_or(0);
    let xref_pos = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", max + 1).as_bytes());
    for n in 1..=max {
        match offsets.get(&n) {
            Some(off) => out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes()),
            None => out.extend_from_slice(b"0000000000 65535 f \n"),
        }
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            max + 1
        )
        .as_bytes(),
    );
    out
}

fn stream_obj(body: &str) -> String {
    format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len())
}

/// A document with one page per entry: `(media box, content stream, rotate)`.
fn pdf_pages(pages: &[([f64; 4], String, i32)]) -> Vec<u8> {
    let mut objects: Vec<(u32, String)> = vec![
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (
            4,
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ),
        (
            5,
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>".into(),
        ),
        (
            6,
            "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman >>".into(),
        ),
    ];
    let mut kids = String::new();
    let mut next = 10u32;
    for (mb, content, rotate) in pages {
        let page_id = next;
        let content_id = next + 1;
        next += 2;
        kids.push_str(&format!("{page_id} 0 R "));
        objects.push((
            page_id,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [{} {} {} {}] /Rotate {rotate} \
                 /Resources << /Font << /F1 4 0 R /F2 5 0 R /F3 6 0 R >> >> \
                 /Contents {content_id} 0 R >>",
                mb[0], mb[1], mb[2], mb[3]
            ),
        ));
        objects.push((content_id, stream_obj(content)));
    }
    objects.push((
        2,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.trim_end(),
            pages.len()
        ),
    ));
    build_pdf(&objects)
}

fn one_page(content: &str) -> Vec<u8> {
    pdf_pages(&[([0.0, 0.0, 400.0, 300.0], content.to_string(), 0)])
}

// ───────────────────────────── PPTX inspection ─────────────────────────────

#[derive(Debug, Clone)]
struct Box {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    rot: i64,
    runs: Vec<Run>,
}

#[derive(Debug, Clone)]
struct Run {
    text: String,
    typeface: String,
    size_pt: f64,
    bold: bool,
    italic: bool,
    color: String,
    rtl: bool,
}

/// `true` when the box sits **under** the background picture (before the
/// `p:pic` in the shape tree), `false` when it is painted on top of it.
fn is_hidden(slide_xml: &str, marker: &str) -> Option<bool> {
    let box_at = slide_xml.find(&format!("<a:t>{marker}</a:t>"))?;
    let pic_at = slide_xml.find("<p:pic>")?;
    Some(box_at < pic_at)
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!(" {name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_string())
}

fn emu(v: &str) -> f64 {
    v.parse::<f64>().unwrap_or(0.0) / 12700.0
}

/// Every text box (`p:sp` with `txBox="1"`) of a slide part.
fn text_boxes(slide_xml: &str) -> Vec<Box> {
    let mut out = Vec::new();
    for chunk in slide_xml.split("<p:sp>").skip(1) {
        let chunk = chunk.split("</p:sp>").next().unwrap_or(chunk);
        if !chunk.contains("txBox=\"1\"") {
            continue;
        }
        let xfrm = chunk
            .split("<a:xfrm")
            .nth(1)
            .and_then(|s| s.split('>').next())
            .unwrap_or("");
        let off = chunk
            .split("<a:off")
            .nth(1)
            .and_then(|s| s.split("/>").next())
            .unwrap_or("");
        let ext = chunk
            .split("<a:ext")
            .nth(1)
            .and_then(|s| s.split("/>").next())
            .unwrap_or("");
        let rtl = chunk.contains("rtl=\"1\"");
        let mut runs = Vec::new();
        for rchunk in chunk.split("<a:r>").skip(1) {
            let rchunk = rchunk.split("</a:r>").next().unwrap_or(rchunk);
            let rpr = rchunk
                .split("<a:rPr")
                .nth(1)
                .and_then(|s| s.split('>').next())
                .unwrap_or("");
            let text = rchunk
                .split("<a:t>")
                .nth(1)
                .and_then(|s| s.split("</a:t>").next())
                .unwrap_or("")
                .to_string();
            let typeface = rchunk
                .split("<a:latin typeface=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or("")
                .to_string();
            let color = rchunk
                .split("<a:srgbClr val=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or("")
                .to_string();
            runs.push(Run {
                text,
                typeface,
                size_pt: attr(rpr, "sz")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0)
                    / 100.0,
                bold: attr(rpr, "b").as_deref() == Some("1"),
                italic: attr(rpr, "i").as_deref() == Some("1"),
                color,
                rtl,
            });
        }
        out.push(Box {
            x: attr(off, "x").map(|v| emu(&v)).unwrap_or(0.0),
            y: attr(off, "y").map(|v| emu(&v)).unwrap_or(0.0),
            w: attr(ext, "cx").map(|v| emu(&v)).unwrap_or(0.0),
            h: attr(ext, "cy").map(|v| emu(&v)).unwrap_or(0.0),
            rot: attr(xfrm, "rot").and_then(|v| v.parse().ok()).unwrap_or(0),
            runs,
        });
    }
    out
}

fn slide_xml(pptx: &[u8], n: usize) -> String {
    let zip = read_zip(pptx);
    let bytes = zip
        .get(&format!("ppt/slides/slide{n}.xml"))
        .unwrap_or_else(|| panic!("slide {n} missing"));
    String::from_utf8(bytes.clone()).expect("slide xml is utf-8")
}

fn all_slide_text(pptx: &[u8]) -> Vec<String> {
    let zip = read_zip(pptx);
    let mut out = Vec::new();
    for (name, bytes) in &zip {
        if !name.starts_with("ppt/slides/slide") || !name.ends_with(".xml") {
            continue;
        }
        let xml = String::from_utf8(bytes.clone()).unwrap();
        for b in text_boxes(&xml) {
            for r in b.runs {
                out.push(r.text);
            }
        }
    }
    out
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 0.5
}

/// The box whose frame matches `(x, y, w, h)` (slide points, top-left origin).
fn find_box(boxes: &[Box], x: f64, y: f64, w: f64, h: f64) -> Option<&Box> {
    boxes
        .iter()
        .find(|b| close(b.x, x) && close(b.y, y) && close(b.w, w) && close(b.h, h))
}

// ───────────────────────────────── contract ────────────────────────────────

#[test]
fn one_slide_per_source_page_at_the_source_page_size() {
    let pdf = pdf_pages(&[
        (
            [0.0, 0.0, 400.0, 300.0],
            "BT /F1 12 Tf 40 200 Td (one) Tj ET".into(),
            0,
        ),
        (
            [0.0, 0.0, 400.0, 300.0],
            "BT /F1 12 Tf 40 200 Td (two) Tj ET".into(),
            0,
        ),
        (
            [0.0, 0.0, 400.0, 300.0],
            "BT /F1 12 Tf 40 200 Td (three) Tj ET".into(),
            0,
        ),
    ]);
    let doc = Document::open(&pdf).unwrap();
    let pptx = doc.to_pptx_fixed();
    let zip = read_zip(&pptx);
    let slides: Vec<&String> = zip
        .keys()
        .filter(|k| {
            k.starts_with("ppt/slides/slide") && k.ends_with(".xml") && !k.contains("_rels")
        })
        .collect();
    assert_eq!(slides.len(), 3, "one slide per source page: {slides:?}");
    let presentation = String::from_utf8(zip["ppt/presentation.xml"].clone()).unwrap();
    assert!(
        presentation.contains("<p:sldSz cx=\"5080000\" cy=\"3810000\"/>"),
        "deck size is the source page size (400x300 pt): {presentation}"
    );
    for (i, word) in ["one", "two", "three"].iter().enumerate() {
        let texts = all_slide_text(&pptx);
        assert_eq!(
            texts.iter().filter(|t| t.as_str() == *word).count(),
            1,
            "page {} word {word} emitted exactly once",
            i + 1
        );
    }
}

#[test]
fn every_visible_run_lands_on_its_own_box_within_half_a_point() {
    // Four runs: plain, bold + coloured, small, and rotated 90° CCW.
    let content = "\
BT /F1 12 Tf 50 200 Td (Hello) Tj ET
BT /F2 18 Tf 120 150 Td 0.8 0.1 0.2 rg (Bold) Tj ET
BT /F1 6 Tf 200 100 Td (tiny) Tj ET
BT /F1 10 Tf 1 0 0 1 300 60 Tm 0 1 -1 0 300 60 Tm (Side) Tj ET";
    let doc = Document::open(&one_page(content)).unwrap();
    let els = doc.page_text_elements(1);
    assert_eq!(els.len(), 4, "fixture has four runs: {els:?}");
    let pptx = doc.to_pptx_fixed();
    let boxes = text_boxes(&slide_xml(&pptx, 1));
    assert_eq!(boxes.len(), 4, "one box per run: {boxes:?}");

    let page_h = 300.0;
    for el in &els {
        if el.rotation_deg != 0.0 {
            continue;
        }
        let top = page_h - (el.y + el.height);
        let found = find_box(&boxes, el.x, top, el.width, el.height)
            .unwrap_or_else(|| panic!("no box at run {:?} ({}, {top})", el.text, el.x));
        let run = &found.runs[0];
        assert_eq!(run.text, el.text, "box carries the run's own text");
        assert!(
            close(run.size_pt, el.font_size),
            "font size {} vs {}",
            run.size_pt,
            el.font_size
        );
        assert_eq!(run.bold, el.bold, "bold flag for {:?}", el.text);
        assert_eq!(run.italic, el.italic, "italic flag for {:?}", el.text);
    }
    // The rotated run: its frame is the *unrotated* em box (pen origin
    // (300, 60), 10 pt, Helvetica advance of "Side") turned by the rotation.
    let side = boxes
        .iter()
        .find(|b| b.runs[0].text == "Side")
        .expect("rotated run emitted");
    let advance: f64 = "Side".chars().map(helvetica_advance).sum::<f64>() * 10.0;
    // The frame's top-left corner is one em "up" from the pen origin, and for a
    // run turned 90° counter-clockwise "up" is −x.
    assert!(close(side.x, 300.0 - 10.0), "frame origin: {}", side.x);
    assert!(close(side.y, page_h - 60.0), "frame origin: {}", side.y);
    assert!(close(side.w, advance), "width {} vs {advance}", side.w);
    assert!(close(side.h, 12.0), "em box height");
    assert_eq!(side.rot, 16_200_000, "90° CCW becomes 270° clockwise");
    // Colours survive.
    let bold = boxes.iter().find(|b| b.runs[0].text == "Bold").unwrap();
    assert_eq!(bold.runs[0].color, "CC1A33", "0.8/0.1/0.2 sRGB");
}

#[test]
fn text_stays_editable_drawingml_with_the_source_font() {
    let doc = Document::open(&one_page("BT /F1 12 Tf 50 200 Td (Editable) Tj ET")).unwrap();
    let pptx = doc.to_pptx_fixed();
    let xml = slide_xml(&pptx, 1);
    assert!(
        xml.contains("<a:t>Editable</a:t>"),
        "real text, not a picture"
    );
    assert!(
        xml.contains("<a:latin typeface=\"Helvetica\"/>"),
        "run keeps its font family: {xml}"
    );
    // A text box never wraps and has no inset, so the run starts on its box.
    assert!(xml.contains("wrap=\"none\""), "no wrapping");
    assert!(
        xml.contains("lIns=\"0\"") && xml.contains("tIns=\"0\""),
        "zero insets"
    );
}

#[test]
fn invisible_text_is_kept_under_the_background_and_blank_runs_are_dropped() {
    let content = "\
BT /F1 12 Tf 50 200 Td (Visible) Tj ET
BT /F1 12 Tf 50 150 Td 3 Tr (Invisible) Tj ET
BT /F1 12 Tf 50 100 Td (   ) Tj ET
BT /F1 12 Tf 50 50 Td () Tj ET";
    let doc = Document::open(&one_page(content)).unwrap();
    let pptx = doc.to_pptx_fixed();
    let xml = slide_xml(&pptx, 1);
    let texts = all_slide_text(&pptx);
    assert_eq!(
        texts,
        vec!["Invisible".to_string(), "Visible".to_string()],
        "no blank run; the hidden one first (it sits under the picture): {texts:?}"
    );
    assert_eq!(
        is_hidden(&xml, "Visible"),
        Some(false),
        "painted text on top"
    );
    assert_eq!(
        is_hidden(&xml, "Invisible"),
        Some(true),
        "invisible-mode text sits under the background picture"
    );
}

#[test]
fn text_hidden_behind_later_opaque_content_is_not_emitted() {
    // "Hidden" is painted, then fully covered by an opaque white rectangle;
    // "Half" is only half covered, so it must stay.
    let content = "\
BT /F1 12 Tf 50 200 Td (Hidden) Tj ET
BT /F1 12 Tf 50 120 Td (Half) Tj ET
1 1 1 rg 40 190 120 30 re f
1 1 1 rg 40 110 12 30 re f";
    let doc = Document::open(&one_page(content)).unwrap();
    let pptx = doc.to_pptx_fixed();
    let xml = slide_xml(&pptx, 1);
    let texts = all_slide_text(&pptx);
    assert_eq!(
        texts.iter().filter(|t| t.as_str() == "Hidden").count(),
        1,
        "covered text is kept once, never duplicated: {texts:?}"
    );
    assert_eq!(
        is_hidden(&xml, "Hidden"),
        Some(true),
        "covered text must not resurface on top of its cover"
    );
    assert_eq!(
        is_hidden(&xml, "Half"),
        Some(false),
        "partly visible text stays on top"
    );
}

#[test]
fn annotation_text_is_emitted_exactly_once() {
    // A FreeText annotation whose appearance stream draws "Note".
    let appearance = "BT /F1 12 Tf 10 12 Td (Note) Tj ET";
    let annot = "<< /Type /Annot /Subtype /FreeText /Rect [100 100 300 140] /F 4 \
                 /AP << /N 9 0 R >> /Contents (Note) >>";
    let form = format!(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 200 40] \
         /Resources << /Font << /F1 4 0 R >> >> /Length {} >>\nstream\n{appearance}\nendstream",
        appearance.len()
    );
    let mut objects: Vec<(u32, String)> = vec![
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] \
             /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R /Annots [8 0 R] >>"
                .into(),
        ),
        (
            4,
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ),
        (5, stream_obj("BT /F1 12 Tf 50 250 Td (Body) Tj ET")),
        (8, annot.into()),
        (9, form),
    ];
    objects.sort_by_key(|(n, _)| *n);
    let pdf = build_pdf(&objects);
    let doc = Document::open(&pdf).unwrap();
    let pptx = doc.to_pptx_fixed();
    let texts = all_slide_text(&pptx);
    assert_eq!(
        texts.iter().filter(|t| t.as_str() == "Note").count(),
        1,
        "annotation text emitted once, not baked and re-drawn: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "Body"), "page text kept");
}

#[test]
fn positioned_fragments_keep_one_box_each() {
    // A justified run: one TJ with a two-em jump between the two words.
    let content = "BT /F1 12 Tf 50 200 Td [(Hello) -2000 (World)] TJ ET";
    let doc = Document::open(&one_page(content)).unwrap();
    let els = doc.page_text_elements(1);
    let segs = &els[0].segments;
    assert_eq!(segs.len(), 2, "fixture splits into two fragments: {els:?}");
    let pptx = doc.to_pptx_fixed();
    let boxes = text_boxes(&slide_xml(&pptx, 1));
    assert_eq!(boxes.len(), 2, "one box per positioned fragment: {boxes:?}");
    for seg in segs {
        let top = 300.0 - (seg.bounds.y + seg.bounds.height);
        let found = find_box(
            &boxes,
            seg.bounds.x,
            top,
            seg.bounds.width,
            seg.bounds.height,
        )
        .unwrap_or_else(|| panic!("no box for fragment {:?}", seg.text));
        assert_eq!(found.runs[0].text, seg.text);
    }
}

#[test]
fn glyph_by_glyph_line_stays_one_editable_box() {
    // A line drawn one glyph per `Tj` at its natural Helvetica advance —
    // what PostScript producers emit. It must stay ONE box holding the line.
    let text = "Hi there";
    let mut x = 60.0f64;
    let mut content = String::new();
    for ch in text.chars() {
        let adv = helvetica_advance(ch) * 12.0;
        content.push_str(&format!("BT /F1 12 Tf {x:.3} 200 Td ({ch}) Tj ET\n"));
        x += adv;
    }
    let doc = Document::open(&one_page(&content)).unwrap();
    let pptx = doc.to_pptx_fixed();
    let boxes = text_boxes(&slide_xml(&pptx, 1));
    assert_eq!(boxes.len(), 1, "one box for the whole line: {boxes:?}");
    let joined: String = boxes[0].runs.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(joined, text, "line text is preserved, spaces included");
    assert!(close(boxes[0].x, 60.0), "box starts on the first glyph");
    assert!(
        close(boxes[0].y, 300.0 - (200.0 + 12.0)),
        "box top is one em above the baseline: {}",
        boxes[0].y
    );
}

#[test]
fn far_apart_runs_stay_separate_boxes() {
    // Two words two em apart with no space glyph: they are separate fragments.
    let content = "\
BT /F1 12 Tf 50 200 Td (Left) Tj ET
BT /F1 12 Tf 200 200 Td (Right) Tj ET";
    let doc = Document::open(&one_page(content)).unwrap();
    let pptx = doc.to_pptx_fixed();
    let boxes = text_boxes(&slide_xml(&pptx, 1));
    assert_eq!(boxes.len(), 2, "two boxes: {boxes:?}");
    assert!(close(boxes[0].x, 50.0) && close(boxes[1].x, 200.0));
}

/// A one-page PDF whose `/F4` is a Helvetica carrying a `/ToUnicode` that maps
/// codes `A`, `B`, `C` to Hebrew letters — the only way to put real RTL text in
/// a hand-written fixture.
fn hebrew_pdf(content: &str) -> Vec<u8> {
    let cmap = "/CIDInit /ProcSet findresource begin\n\
12 dict begin\n\
begincmap\n\
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
/CMapName /Adobe-Identity-UCS def\n\
/CMapType 2 def\n\
1 begincodespacerange\n\
<00> <FF>\n\
endcodespacerange\n\
3 beginbfchar\n\
<41> <05E9>\n\
<42> <05DC>\n\
<43> <05D5>\n\
endbfchar\n\
endcmap\n\
CMapName currentdict /CMap defineresource pop\n\
end\n\
end";
    let objects: Vec<(u32, String)> = vec![
        (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] \
             /Resources << /Font << /F4 6 0 R >> >> /Contents 5 0 R >>"
                .into(),
        ),
        (5, stream_obj(content)),
        (
            6,
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 7 0 R >>".into(),
        ),
        (7, stream_obj(cmap)),
    ];
    build_pdf(&objects)
}

#[test]
fn right_to_left_run_keeps_its_direction() {
    // A Hebrew run: logical order must be preserved and the paragraph marked RTL.
    let doc = Document::open(&hebrew_pdf("BT /F4 12 Tf 100 200 Td (ABC) Tj ET")).unwrap();
    let els = doc.page_text_elements(1);
    assert_eq!(els.len(), 1);
    assert!(
        els[0]
            .text
            .chars()
            .any(|c| ('\u{0590}'..='\u{05FF}').contains(&c)),
        "fixture decodes to Hebrew: {:?}",
        els[0].text
    );
    let pptx = doc.to_pptx_fixed();
    let boxes = text_boxes(&slide_xml(&pptx, 1));
    assert_eq!(boxes.len(), 1, "one box for the RTL run: {boxes:?}");
    assert!(boxes[0].runs[0].rtl, "paragraph marked right-to-left");
    assert_eq!(boxes[0].runs[0].text, els[0].text, "same logical text");
    assert!(
        close(boxes[0].x, els[0].x),
        "box starts on the visual left edge"
    );
}

#[test]
fn rotated_page_is_exported_in_the_displayed_frame() {
    // /Rotate 90: the visible page is 300x400 and the unrotated bottom-left
    // corner lands top-right.
    let content = "BT /F1 12 Tf 40 60 Td (Turned) Tj ET";
    let pdf = pdf_pages(&[([0.0, 0.0, 400.0, 300.0], content.to_string(), 90)]);
    let doc = Document::open(&pdf).unwrap();
    let pptx = doc.to_pptx_fixed();
    let zip = read_zip(&pptx);
    let presentation = String::from_utf8(zip["ppt/presentation.xml"].clone()).unwrap();
    assert!(
        presentation.contains("<p:sldSz cx=\"3810000\" cy=\"5080000\"/>"),
        "slide is the displayed (rotated) page: {presentation}"
    );
    let boxes = text_boxes(&slide_xml(&pptx, 1));
    assert_eq!(boxes.len(), 1, "text emitted once: {boxes:?}");
    // Page point (x, y) maps to display (y, x) for a 90° clockwise turn, and the
    // box top is one em "up" from the baseline, i.e. towards -x in the display.
    let el = &doc.page_text_elements(1)[0];
    assert!(
        close(boxes[0].x, el.y + el.height),
        "baseline at display x = y + em: {} vs {}",
        boxes[0].x,
        el.y + el.height
    );
    assert!(close(boxes[0].y, el.x), "display y = page x");
    assert_eq!(
        boxes[0].rot, 5_400_000,
        "run rotated a further 90° clockwise"
    );
}

#[test]
fn a_rotated_run_is_an_editable_rotated_box_not_picture_ink() {
    // Measured on LibreOffice 26.8: Impress applies `a:xfrm@rot` to the shape
    // *and* its text, so a rotated run stays editable text drawn rotated.
    let content = "BT /F1 12 Tf 1 0 0 1 300 60 Tm 0 1 -1 0 300 60 Tm (Side) Tj ET";
    let doc = Document::open(&one_page(content)).unwrap();
    let blank = Document::open(&one_page("")).unwrap();
    let pptx = doc.to_pptx_fixed();
    let xml = slide_xml(&pptx, 1);
    let side = text_boxes(&xml)
        .into_iter()
        .find(|b| b.runs[0].text == "Side")
        .expect("the rotated run is an editable box");
    assert_eq!(side.rot, 16_200_000, "90° CCW becomes 270° clockwise");
    assert!(
        !is_hidden(&xml, "Side").expect("the box exists"),
        "a painted run sits on top of the background picture"
    );
    // The background picture must carry no ink of the run at all.
    assert_eq!(
        read_zip(&pptx)["ppt/media/bg1.png"],
        read_zip(&blank.to_pptx_fixed())["ppt/media/bg1.png"],
        "the rotated run must not be painted into the background picture"
    );
}

#[test]
fn background_is_one_picture_covering_the_page() {
    let doc = Document::open(&one_page(
        "0 0 1 rg 10 10 100 100 re f BT /F1 12 Tf 50 200 Td (Hi) Tj ET",
    ))
    .unwrap();
    let pptx = doc.to_pptx_fixed();
    let zip = read_zip(&pptx);
    let media: Vec<&String> = zip.keys().filter(|k| k.starts_with("ppt/media/")).collect();
    assert_eq!(media.len(), 1, "one background picture per page: {media:?}");
    assert!(
        zip[media[0]].starts_with(&[0x89, b'P', b'N', b'G']),
        "background is a PNG"
    );
    let xml = slide_xml(&pptx, 1);
    assert!(xml.contains("<p:pic>"), "slide carries the picture");
    assert!(
        xml.contains("<a:off x=\"0\" y=\"0\"/><a:ext cx=\"5080000\" cy=\"3810000\"/>"),
        "picture covers the whole slide"
    );
    let rels = String::from_utf8(zip["ppt/slides/_rels/slide1.xml.rels"].clone()).unwrap();
    assert!(
        rels.contains("relationships/image"),
        "picture relationship: {rels}"
    );
    assert!(rels.contains("slideLayout"), "slide keeps its layout");
}

#[test]
fn embedded_fonts_are_carried_over() {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("../../fixtures/embedded-fonts.pdf");
    let bytes = std::fs::read(&path).expect("fixture");
    let doc = Document::open(&bytes).unwrap();
    let els = doc.page_text_elements(1);
    assert!(!els.is_empty(), "fixture has text");
    let pptx = doc.to_pptx_fixed();
    let zip = read_zip(&pptx);
    let fonts: Vec<&String> = zip.keys().filter(|k| k.ends_with(".fntdata")).collect();
    assert!(
        !fonts.is_empty(),
        "font programs embedded: {:?}",
        zip.keys()
    );
    for name in &fonts {
        let part = &zip[*name];
        let le32 = |o: usize| u32::from_le_bytes([part[o], part[o + 1], part[o + 2], part[o + 3]]);
        assert_eq!(
            le32(0) as usize,
            part.len(),
            "{name}: EOTSize covers the part"
        );
        assert_eq!(le32(8), 0x0002_0001, "{name}: EOT version");
        assert_eq!(le32(12), 0, "{name}: uncompressed, unencrypted");
        assert_eq!(
            u16::from_le_bytes([part[34], part[35]]),
            0x504C,
            "{name}: EOT magic"
        );
        let program = &part[part.len() - le32(4) as usize..];
        assert!(!program.is_empty(), "{name} carries a font program");
        assert!(
            program.starts_with(&[0, 1, 0, 0])
                || program.starts_with(b"OTTO")
                || program.starts_with(b"ttcf")
                || program.starts_with(b"true")
                || program.starts_with(&[0x80, 0x01]),
            "{name} carries a font program the renderer can load: {:?}",
            &program[..4.min(program.len())]
        );
    }
    let presentation = String::from_utf8(zip["ppt/presentation.xml"].clone()).unwrap();
    assert!(presentation.contains("embedTrueTypeFonts=\"1\""));
    assert!(presentation.contains("<p:embeddedFontLst>"));
    // Every run references a family the deck either embeds or names as a
    // standard face — never an empty typeface.
    for text in all_slide_text(&pptx) {
        assert!(!text.is_empty());
    }
    for b in text_boxes(&slide_xml(&pptx, 1)) {
        for r in b.runs {
            assert!(!r.typeface.is_empty(), "run {:?} has a typeface", r.text);
        }
    }
}

#[test]
fn export_is_deterministic() {
    let content = "BT /F1 12 Tf 50 200 Td (Same) Tj ET 0 0 1 rg 10 10 50 50 re f";
    let doc = Document::open(&one_page(content)).unwrap();
    assert_eq!(
        doc.to_pptx_fixed(),
        doc.to_pptx_fixed(),
        "two exports of one document match"
    );
}

/// Helvetica AFM advance (1000-unit em) for the ASCII characters used here.
fn helvetica_advance(c: char) -> f64 {
    const HELV: [u16; 95] = [
        278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722,
        722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556,
        556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500,
        500, 334, 260, 334, 584,
    ];
    let idx = (c as usize).saturating_sub(0x20);
    HELV.get(idx).copied().unwrap_or(556) as f64 / 1000.0
}
