//! Contract tests for the **Office → PDF** import of *fixed-layout* containers —
//! the shape `to_docx_fixed` / the fixed ODF exporters emit: every visible
//! fragment is an absolutely-positioned text box anchored to its page, and each
//! page is delimited by a section break (DOCX `w:sectPr`) or a master-page
//! paragraph (ODF `fo:break-before="page"`).
//!
//! These are the round-trip guarantees the importer owes that shape: every
//! fragment lands on **its own page** at **its own coordinates**, with the box's
//! declared decoration (no fill, no line, zero insets) and its `wrap="none"`
//! no-wrap contract — a fixed-layout page is a picture of the source page, so a
//! substitute border, a substitute inset or a re-wrapped line is a visible
//! regression.

use gigapdf_core::convert::office_import::office_to_pdf_opts;
use gigapdf_core::convert::zip::ZipWriter;
use gigapdf_core::Document;

const EMU_PER_PT: f64 = 12700.0;
const TWIPS_PER_PT: f64 = 20.0;

// ── DOCX ────────────────────────────────────────────────────────────────────

const DOCX_CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;

const DOCX_ROOT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

const DOCX_DOC_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
</Relationships>"#;

/// One anchored `wps:wsp` text box at `(x, y)` pt, sized `(w, h)` pt — the exact
/// shape `to_docx_fixed` emits (`wrap="none"`, zero insets, no fill, no line).
fn docx_textbox(id: usize, x: f64, y: f64, w: f64, h: f64, text: &str) -> String {
    format!(
        r#"<w:r><w:drawing><wp:anchor distT="0" distB="0" distL="0" distR="0" simplePos="0" relativeHeight="{id}" behindDoc="0" locked="0" layoutInCell="0" allowOverlap="1"><wp:simplePos x="0" y="0"/><wp:positionH relativeFrom="page"><wp:posOffset>{ox}</wp:posOffset></wp:positionH><wp:positionV relativeFrom="page"><wp:posOffset>{oy}</wp:posOffset></wp:positionV><wp:extent cx="{cx}" cy="{cy}"/><wp:effectExtent l="0" t="0" r="0" b="0"/><wp:wrapNone/><wp:docPr id="{id}" name="tx{id}"/><wp:cNvGraphicFramePr/><a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/word/2010/wordprocessingShape"><wps:wsp><wps:cNvSpPr txBox="1"/><wps:spPr><a:xfrm rot="0"><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/><a:ln><a:noFill/></a:ln></wps:spPr><wps:txbx><w:txbxContent><w:p><w:pPr><w:spacing w:before="0" w:after="0"/><w:jc w:val="left"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="Helvetica" w:hAnsi="Helvetica" w:cs="Helvetica"/><w:sz w:val="24"/><w:szCs w:val="24"/><w:color w:val="000000"/></w:rPr><w:t xml:space="preserve">{text}</w:t></w:r></w:p></w:txbxContent></wps:txbx><wps:bodyPr spcFirstLastPara="0" vertOverflow="overflow" horzOverflow="overflow" vert="horz" wrap="none" lIns="0" tIns="0" rIns="0" bIns="0" numCol="1" spcCol="0" rtlCol="0" fromWordArt="0" anchor="b" anchorCtr="0" forceAA="0" compatLnSpc="1"><a:prstTxWarp prst="textNoShape"><a:avLst/></a:prstTxWarp><a:noAutofit/></wps:bodyPr></wps:wsp></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r>"#,
        id = id,
        ox = (x * EMU_PER_PT) as i64,
        oy = (y * EMU_PER_PT) as i64,
        cx = (w * EMU_PER_PT) as i64,
        cy = (h * EMU_PER_PT) as i64,
        text = text,
    )
}

fn docx_sect_pr(w_pt: f64, h_pt: f64) -> String {
    format!(
        r#"<w:sectPr><w:type w:val="nextPage"/><w:pgSz w:w="{}" w:h="{}"/><w:pgMar w:top="0" w:right="0" w:bottom="0" w:left="0" w:header="0" w:footer="0" w:gutter="0"/><w:cols w:space="0"/><w:docGrid w:linePitch="360"/></w:sectPr>"#,
        (w_pt * TWIPS_PER_PT) as i64,
        (h_pt * TWIPS_PER_PT) as i64,
    )
}

/// A fixed-layout DOCX: `pages[i]` is the list of anchored boxes on page `i`.
fn docx(pages: &[Vec<String>], page_w: f64, page_h: f64) -> Vec<u8> {
    let mut body = String::new();
    for page in pages {
        body.push_str(&format!(
            r#"<w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/><w:rPr><w:sz w:val="2"/><w:szCs w:val="2"/></w:rPr>{}</w:pPr>{}</w:p>"#,
            docx_sect_pr(page_w, page_h),
            page.concat(),
        ));
    }
    body.push_str(&docx_sect_pr(page_w, page_h));
    let doc = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="wps"><w:body>{body}</w:body></w:document>"#
    );
    let mut z = ZipWriter::new();
    z.add_deflated("[Content_Types].xml", DOCX_CONTENT_TYPES.as_bytes());
    z.add_deflated("_rels/.rels", DOCX_ROOT_RELS.as_bytes());
    z.add_deflated("word/document.xml", doc.as_bytes());
    z.add_deflated("word/_rels/document.xml.rels", DOCX_DOC_RELS.as_bytes());
    z.finish()
}

// ── ODT ─────────────────────────────────────────────────────────────────────

const ODT_MIMETYPE: &str = "application/vnd.oasis.opendocument.text";

/// One page-anchored `draw:frame` text box at `(x, y)` pt, sized `(w, h)` pt —
/// the exact shape the fixed ODF exporter emits (`style:wrap="none"`, zero
/// padding, no fill, no stroke).
fn odt_frame(id: usize, x: f64, y: f64, w: f64, h: f64, page: usize, text: &str) -> String {
    format!(
        r#"<draw:frame draw:style-name="frTx" draw:name="tx{id}" text:anchor-type="page" text:anchor-page-number="{page}" svg:x="{x}pt" svg:y="{y}pt" svg:width="{w}pt" svg:height="{h}pt"><draw:text-box><text:p text:style-name="P0">{text}</text:p></draw:text-box></draw:frame>"#,
        id = id,
        page = page,
        x = x,
        y = y,
        w = w,
        h = h,
        text = text,
    )
}

/// A fixed-layout ODT: `pages[i]` is the list of anchored frames on page `i + 1`.
fn odt(pages: &[Vec<String>], page_w: f64, page_h: f64) -> Vec<u8> {
    odt_with_images(pages, page_w, page_h, &[])
}

fn odt_with_images(
    pages: &[Vec<String>],
    page_w: f64,
    page_h: f64,
    images: &[(&str, &[u8])],
) -> Vec<u8> {
    let mut body = String::new();
    for page in pages {
        body.push_str(&format!(
            r#"<text:p text:style-name="Pg1">{}</text:p>"#,
            page.concat()
        ));
    }
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:xlink="http://www.w3.org/1999/xlink" office:version="1.3"><office:automatic-styles><style:style style:name="frTx" style:family="graphic"><style:graphic-properties draw:fill="none" draw:stroke="none" fo:padding="0pt" fo:padding-left="0pt" fo:padding-right="0pt" fo:padding-top="0pt" fo:padding-bottom="0pt" draw:auto-grow-width="false" draw:auto-grow-height="false" draw:textarea-vertical-align="top" style:wrap="none" style:vertical-pos="from-top" style:vertical-rel="page" style:horizontal-pos="from-left" style:horizontal-rel="page"/></style:style><style:style style:name="P0" style:family="paragraph"><style:paragraph-properties fo:margin="0pt"/><style:text-properties fo:font-size="12pt" style:font-name="Helvetica"/></style:style><style:style style:name="Pg1" style:family="paragraph"><style:paragraph-properties style:master-page-name="Standard" fo:break-before="page" fo:line-height="1pt" fo:margin="0pt"/><style:text-properties fo:font-size="1pt"/></style:style></office:automatic-styles><office:body><office:text>{body}</office:text></office:body></office:document-content>"#
    );
    let styles = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" office:version="1.3"><office:automatic-styles><style:page-layout style:name="pm1"><style:page-layout-properties fo:page-width="{page_w}pt" fo:page-height="{page_h}pt" fo:margin="0pt" style:print-orientation="portrait"/></style:page-layout></office:automatic-styles><office:styles/><office:master-styles><style:master-page style:name="Standard" style:page-layout-name="pm1"/></office:master-styles></office:document-styles>"#
    );
    let mut z = ZipWriter::new();
    // The ODF `mimetype` entry must be first and stored.
    z.add_stored("mimetype", ODT_MIMETYPE.as_bytes());
    z.add_deflated("content.xml", content.as_bytes());
    z.add_deflated("styles.xml", styles.as_bytes());
    for (name, bytes) in images {
        z.add_deflated(name, bytes);
    }
    z.finish()
}

fn odt_image_frame(id: usize, page: usize, page_w: f64, page_h: f64, href: &str) -> String {
    format!(
        r#"<draw:frame draw:style-name="frTx" draw:name="bg{id}" text:anchor-type="page" text:anchor-page-number="{page}" svg:x="0pt" svg:y="0pt" svg:width="{page_w}pt" svg:height="{page_h}pt"><draw:image xlink:href="{href}"/></draw:frame>"#
    )
}

// ── assertions ──────────────────────────────────────────────────────────────

/// Every text element of `pdf`, as `(page, text, x, y_top)` with the origin at
/// the page's top-left (PDF `y` is the baseline, counted from the bottom).
fn text_elements(pdf: &[u8]) -> Vec<(usize, String, f64, f64)> {
    let doc = Document::open(pdf).expect("open rendered pdf");
    let mut out = Vec::new();
    for page in 1..=doc.page_count() as u32 {
        let media = doc.page_media_box(page).unwrap_or([0.0, 0.0, 595.0, 842.0]);
        for e in doc.page_text_elements(page) {
            out.push((page as usize, e.text.clone(), e.x, media[3] - e.y));
        }
    }
    out
}

/// The page a given fragment landed on, or `None` when it is missing.
fn page_of(pdf: &[u8], needle: &str) -> Option<usize> {
    text_elements(pdf)
        .into_iter()
        .find(|(_, t, _, _)| t.contains(needle))
        .map(|(p, _, _, _)| p)
}

/// The left edge of the first text element containing `needle`.
fn left_of(pdf: &[u8], needle: &str) -> Option<f64> {
    text_elements(pdf)
        .into_iter()
        .find(|(_, t, _, _)| t.contains(needle))
        .map(|(_, _, x, _)| x)
}

fn left_of_on_page(pdf: &[u8], page: usize, needle: &str) -> Option<f64> {
    text_elements(pdf)
        .into_iter()
        .find(|(p, t, _, _)| *p == page && t.contains(needle))
        .map(|(_, _, x, _)| x)
}

// ── the contract ────────────────────────────────────────────────────────────

/// A fixed-layout DOCX has one page per section: every anchored box must land on
/// the page its own section declares, not stacked on the first one.
///
/// Regression: an anchor-only paragraph emits no in-flow box, so the flow
/// cursor never advances and `page-break-before: always` is a no-op
/// (`break_to_next_page` leaves a `y` already at a page boundary alone) — every
/// page's boxes collapsed onto page 1 and a 14-page deck rendered as one page.
#[test]
fn docx_fixed_layout_keeps_one_page_per_section() {
    let bytes = docx(
        &[
            vec![docx_textbox(1, 72.0, 72.0, 200.0, 20.0, "Page one text")],
            vec![docx_textbox(2, 72.0, 72.0, 200.0, 20.0, "Page two text")],
            vec![docx_textbox(3, 72.0, 72.0, 200.0, 20.0, "Page three text")],
        ],
        595.3,
        841.9,
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("docx converts");
    let doc = Document::open(&pdf).expect("open");
    assert_eq!(doc.page_count(), 3, "one page per section");
    assert_eq!(page_of(&pdf, "Page one text"), Some(1));
    assert_eq!(page_of(&pdf, "Page two text"), Some(2));
    assert_eq!(page_of(&pdf, "Page three text"), Some(3));
}

/// A fixed-layout text box declares `lIns="0"` and `a:noFill`/`a:ln><a:noFill/>`:
/// its text must start at the box's own left edge with no substitute border or
/// inset in the way.
///
/// Regression: `w:txbxContent` was rendered inside a hard-coded
/// `border:1px solid #000;padding:2pt` div, pushing every fragment 2.75 pt
/// right/down and drawing a box the source page never had.
#[test]
fn docx_textbox_honours_zero_insets_and_no_fill() {
    let bytes = docx(
        &[vec![docx_textbox(
            1,
            100.0,
            200.0,
            200.0,
            20.0,
            "Inset free",
        )]],
        595.3,
        841.9,
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("docx converts");
    let x = left_of(&pdf, "Inset free").expect("fragment rendered");
    assert!(
        (x - 100.0).abs() < 1.0,
        "text must start at the box's left edge (100 pt), got {x}"
    );
}

/// A fixed-layout text box declares `wrap="none"`: a fragment wider than its
/// box overflows on one line instead of being re-wrapped (the exporter sizes the
/// box to the fragment, so a metric drift of a fraction of a point would
/// otherwise split every line and scramble an RTL fragment's visual order).
#[test]
fn docx_textbox_wrap_none_keeps_one_line() {
    let bytes = docx(
        &[vec![docx_textbox(
            1,
            72.0,
            72.0,
            40.0,
            20.0,
            "A very long single line of text",
        )]],
        595.3,
        841.9,
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("docx converts");
    let ys: Vec<f64> = text_elements(&pdf)
        .into_iter()
        .filter(|(_, t, _, _)| t.chars().any(|c| c.is_alphabetic()))
        .map(|(_, _, _, y)| y)
        .collect();
    let first = ys.first().copied().expect("fragment rendered");
    assert!(
        ys.iter().all(|y| (y - first).abs() < 1.0),
        "wrap=\"none\" must keep the fragment on one line, got baselines {ys:?}"
    );
}

/// The ODT counterpart: a page-anchored `draw:frame` must be rendered at its
/// `svg:x`/`svg:y` box on its own page.
///
/// Regression: `odf_walk`/`odf_inline` had no `draw:frame` case at all, so every
/// frame's `text:p` text leaked into the enclosing paragraph as one run of
/// in-flow text — a one-page fixed ODT came back as seven pages of flowing
/// text with no fragment at its declared position.
#[test]
fn odt_fixed_layout_places_page_anchored_frames() {
    let bytes = odt(
        &[
            vec![odt_frame(
                1,
                100.0,
                200.0,
                200.0,
                20.0,
                1,
                "First page frame",
            )],
            vec![odt_frame(
                2,
                100.0,
                200.0,
                200.0,
                20.0,
                2,
                "Second page frame",
            )],
        ],
        595.3,
        841.9,
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("odt converts");
    let doc = Document::open(&pdf).expect("open");
    assert_eq!(doc.page_count(), 2, "one page per master-page paragraph");
    assert_eq!(page_of(&pdf, "First page frame"), Some(1));
    assert_eq!(page_of(&pdf, "Second page frame"), Some(2));
    let x = left_of(&pdf, "First page frame").expect("frame rendered");
    assert!(
        (x - 100.0).abs() < 1.0,
        "frame text must start at svg:x (100 pt), got {x}"
    );
}

/// The paragraph style inside a positioned frame carries the fragment's font
/// size; dropping it leaves every fixed-layout ODT run at the body default.
#[test]
fn odt_frame_applies_its_paragraph_text_style() {
    let bytes = odt(
        &[vec![odt_frame(
            1,
            100.0,
            200.0,
            200.0,
            40.0,
            1,
            "Styled frame",
        )]],
        595.3,
        841.9,
    );
    let mut parts = gigapdf_core::convert::zip::read_zip(&bytes);
    let content = String::from_utf8(parts.remove("content.xml").expect("content part"))
        .expect("utf8 content")
        .replace("fo:font-size=\"12pt\"", "fo:font-size=\"30.6pt\"");
    parts.insert("content.xml".into(), content.into_bytes());
    let mut z = ZipWriter::new();
    for (name, data) in parts {
        if name == "mimetype" {
            z.add_stored(&name, &data);
        } else {
            z.add_deflated(&name, &data);
        }
    }
    let pdf = office_to_pdf_opts(&z.finish(), &[], false).expect("odt converts");
    let doc = Document::open(&pdf).expect("open");
    let size = doc
        .page_text_elements(1)
        .into_iter()
        .find(|e| e.text.contains("Styled frame"))
        .expect("frame rendered")
        .font_size;
    assert!((size - 30.6).abs() < 0.2, "P0 declares 30.6 pt, got {size}");
}

/// An ODT frame declares `style:wrap="none"`: a fragment wider than its frame
/// overflows on one line rather than being re-wrapped.
#[test]
fn odt_frame_wrap_none_keeps_one_line() {
    let bytes = odt(
        &[vec![odt_frame(
            1,
            72.0,
            72.0,
            40.0,
            20.0,
            1,
            "A very long single line of text",
        )]],
        595.3,
        841.9,
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("odt converts");
    let ys: Vec<f64> = text_elements(&pdf)
        .into_iter()
        .filter(|(_, t, _, _)| t.chars().any(|c| c.is_alphabetic()))
        .map(|(_, _, _, y)| y)
        .collect();
    let first = ys.first().copied().expect("fragment rendered");
    assert!(
        ys.iter().all(|y| (y - first).abs() < 1.0),
        "style:wrap=\"none\" must keep the fragment on one line, got baselines {ys:?}"
    );
}

// ── spreadsheets: declared / default page setup ─────────────────────────────

const XLSX_CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;

const XLSX_ROOT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

const XLSX_WORKBOOK_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;

/// A one-sheet XLSX whose `sheet1.xml` carries `page_setup` verbatim (empty for a
/// sheet that declares none).
fn xlsx(page_setup: &str) -> Vec<u8> {
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Cell A1</t></is></c></row></sheetData>{page_setup}</worksheet>"#
    );
    let mut z = ZipWriter::new();
    z.add_deflated("[Content_Types].xml", XLSX_CONTENT_TYPES.as_bytes());
    z.add_deflated("_rels/.rels", XLSX_ROOT_RELS.as_bytes());
    z.add_deflated("xl/workbook.xml", workbook.as_bytes());
    z.add_deflated("xl/_rels/workbook.xml.rels", XLSX_WORKBOOK_RELS.as_bytes());
    z.add_deflated("xl/worksheets/sheet1.xml", sheet.as_bytes());
    z.finish()
}

fn page_size_of(pdf: &[u8]) -> (f64, f64) {
    let doc = Document::open(pdf).expect("open");
    let m = doc.page_media_box(1).expect("media box");
    (m[2] - m[0], m[3] - m[1])
}

/// A spreadsheet that declares no page setup prints the way a spreadsheet
/// application prints it by default: A4 **portrait**. The engine fell back to a
/// landscape "tabular" page, which is not what any renderer does — the same
/// sheet came out 44 pages instead of 188, every word off by ~140 pt.
#[test]
fn xlsx_without_page_setup_defaults_to_a4_portrait() {
    let pdf = office_to_pdf_opts(&xlsx(""), &[], false).expect("xlsx converts");
    let (w, h) = page_size_of(&pdf);
    assert!(
        w < h,
        "a sheet with no pageSetup must print portrait (A4), got {w} x {h}"
    );
    assert!(
        (w - 595.3).abs() < 2.0 && (h - 841.9).abs() < 2.0,
        "A4: {w} x {h}"
    );
}

/// A sheet that declares `pageSetup@orientation="landscape"` must print
/// landscape — the declared page setup is the strongest signal of intended
/// geometry.
#[test]
fn xlsx_honours_declared_landscape_page_setup() {
    let pdf = office_to_pdf_opts(
        &xlsx(r#"<pageSetup paperSize="9" orientation="landscape"/>"#),
        &[],
        false,
    )
    .expect("xlsx converts");
    let (w, h) = page_size_of(&pdf);
    assert!(
        w > h,
        "pageSetup orientation=\"landscape\" must print landscape, got {w} x {h}"
    );
}

/// A sheet that declares `pageSetup@orientation="portrait"` must print
/// portrait, whatever the engine's own tabular default is.
#[test]
fn xlsx_honours_declared_portrait_page_setup() {
    let pdf = office_to_pdf_opts(
        &xlsx(r#"<pageSetup paperSize="9" orientation="portrait"/>"#),
        &[],
        false,
    )
    .expect("xlsx converts");
    let (w, h) = page_size_of(&pdf);
    assert!(
        w < h,
        "pageSetup orientation=\"portrait\" must print portrait, got {w} x {h}"
    );
}

// ── spreadsheets: the grid a spreadsheet application prints ─────────────────
//
// A sheet is not an HTML table: it prints on the paper its page setup declares
// (A4 portrait by default), at the column widths and row heights the
// application gives it, with no gridlines, 0.99 pt of cell padding and
// bottom-aligned cell content. Every one of those was measured against
// LibreOffice on the same file before the fix.

/// The left margin / cell padding / default column width / default row height a
/// spreadsheet application prints, in points (measured on LibreOffice).
const XLSX_MARGIN_X: f64 = 53.858;
const XLSX_MARGIN_Y: f64 = 70.866;
const XLSX_COL_W: f64 = 47.2047;
const ODS_MARGIN: f64 = 56.693;
const ODS_COL_W: f64 = 63.978;
const XLSX_ROW_H: f64 = 13.778;
const CELL_PAD: f64 = 0.99;

/// An XLSX whose `sheet1.xml` carries `sheet_body` inside `<worksheet>`.
fn xlsx_sheet(sheet_body: &str) -> Vec<u8> {
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">{sheet_body}</worksheet>"#
    );
    let mut z = ZipWriter::new();
    z.add_deflated("[Content_Types].xml", XLSX_CONTENT_TYPES.as_bytes());
    z.add_deflated("_rels/.rels", XLSX_ROOT_RELS.as_bytes());
    z.add_deflated("xl/workbook.xml", workbook.as_bytes());
    z.add_deflated("xl/_rels/workbook.xml.rels", XLSX_WORKBOOK_RELS.as_bytes());
    z.add_deflated("xl/worksheets/sheet1.xml", sheet.as_bytes());
    z.finish()
}

fn xlsx_with_absolute_image() -> Vec<u8> {
    let base = xlsx_sheet(
        r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Cell A1</t></is></c><c r="B1" t="inlineStr"><is><t>B</t></is></c></row></sheetData><drawing r:id="rIdDrawing" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/>"#,
    );
    let mut parts = gigapdf_core::convert::zip::read_zip(&base);
    for (name, replacement) in [
        (
            "xl/workbook.xml",
            "<sheet name=\"Empty\" sheetId=\"2\" r:id=\"rId2\"/></sheets>",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet2.xml\"/></Relationships>",
        ),
    ] {
        let data = parts.get_mut(name).expect("workbook part");
        let xml = String::from_utf8(data.clone()).expect("utf8 workbook");
        let closing = if name.ends_with("workbook.xml") {
            "</sheets>"
        } else {
            "</Relationships>"
        };
        *data = xml.replace(closing, replacement).into_bytes();
    }
    parts.insert(
        "xl/worksheets/sheet2.xml".into(),
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"></row></sheetData><drawing r:id="rIdDrawing" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/></worksheet>"#.to_vec(),
    );
    let mut z = ZipWriter::new();
    for (name, data) in parts {
        z.add_deflated(&name, &data);
    }
    z.add_deflated(
        "xl/worksheets/_rels/sheet1.xml.rels",
        br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdDrawing" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/></Relationships>"#,
    );
    z.add_deflated(
        "xl/drawings/drawing1.xml",
        br#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><xdr:absoluteAnchor><xdr:pos x="0" y="0"/><xdr:ext cx="12192000" cy="6858000"/><xdr:pic><xdr:nvPicPr><xdr:cNvPr id="1" name="Background"/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rIdImage"/></xdr:blipFill></xdr:pic></xdr:absoluteAnchor></xdr:wsDr>"#,
    );
    z.add_deflated(
        "xl/drawings/_rels/drawing1.xml.rels",
        br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImage" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/></Relationships>"#,
    );
    z.add_deflated(
        "xl/worksheets/_rels/sheet2.xml.rels",
        br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdDrawing" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing2.xml"/></Relationships>"#,
    );
    z.add_deflated(
        "xl/drawings/drawing2.xml",
        br#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><xdr:absoluteAnchor><xdr:pos x="-47625" y="0"/><xdr:ext cx="12192000" cy="6858000"/><xdr:pic><xdr:nvPicPr><xdr:cNvPr id="2" name="Empty background"/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rIdImage"/></xdr:blipFill></xdr:pic></xdr:absoluteAnchor></xdr:wsDr>"#,
    );
    z.add_deflated(
        "xl/drawings/_rels/drawing2.xml.rels",
        br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImage" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/></Relationships>"#,
    );
    let rgba = [255u8, 0, 0, 255].repeat(16);
    let png = gigapdf_core::raster::png::encode_png(4, 4, &rgba);
    z.add_deflated("xl/media/image1.png", &png);
    z.finish()
}

fn xlsx_add_sheet(bytes: &[u8], number: usize, sheet_xml: &str) -> Vec<u8> {
    let mut parts = gigapdf_core::convert::zip::read_zip(bytes);
    for (name, replacement) in [
        (
            "xl/workbook.xml",
            format!(
                "<sheet name=\"Extra\" sheetId=\"{number}\" r:id=\"rId{number}\"/></sheets>"
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            format!(
                "<Relationship Id=\"rId{number}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{number}.xml\"/></Relationships>"
            ),
        ),
    ] {
        let data = parts.get_mut(name).expect("workbook part");
        let xml = String::from_utf8(data.clone()).expect("utf8 workbook");
        let closing = if name.ends_with("workbook.xml") {
            "</sheets>"
        } else {
            "</Relationships>"
        };
        *data = xml.replace(closing, &replacement).into_bytes();
    }
    parts.insert(
        format!("xl/worksheets/sheet{number}.xml"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{sheet_xml}</worksheet>"
        )
        .into_bytes(),
    );
    let mut z = ZipWriter::new();
    for (name, data) in parts {
        z.add_deflated(&name, &data);
    }
    z.finish()
}

fn xlsx_two_axis_rows() -> String {
    let text = "Wide ".repeat(35);
    let mut rows =
        format!("<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>{text}</t></is></c></row>");
    for row in 2..52 {
        rows.push_str(&format!("<row r=\"{row}\"></row>"));
    }
    rows.push_str(
        "<row r=\"52\"><c r=\"A52\" t=\"inlineStr\"><is><t>Second band</t></is></c></row>",
    );
    format!("<sheetData>{rows}</sheetData>")
}

/// An absolute drawing is out of flow: its 540 pt height must not inflate the
/// anchor row and push its bottom-aligned text 535 pt below the page margin.
#[test]
fn xlsx_absolute_drawing_does_not_move_anchor_cell_text() {
    let pdf = office_to_pdf_opts(&xlsx_with_absolute_image(), &[], false).expect("xlsx converts");
    let y = top_of(&pdf, "Cell A1").expect("anchor text rendered");
    let without_image = xlsx_sheet(
        r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Cell A1</t></is></c></row></sheetData>"#,
    );
    let baseline = office_to_pdf_opts(&without_image, &[], false).expect("plain xlsx converts");
    let expected = top_of(&baseline, "Cell A1").expect("plain anchor text rendered");
    assert!(
        (y - expected).abs() < 0.1,
        "the absolute image moved A1 from y={expected} to y={y}"
    );
}

/// A 960 pt absolute background crosses three ten-column print blocks. The
/// image-only second sheet is omitted, as it is when LibreOffice prints the
/// workbook, and the last block still carries its clipped red strip.
#[test]
fn xlsx_absolute_drawing_prints_horizontal_overflow() {
    let pdf = office_to_pdf_opts(&xlsx_with_absolute_image(), &[], false).expect("xlsx converts");
    let doc = Document::open(&pdf).expect("open");
    assert_eq!(
        doc.page_count(),
        3,
        "three horizontal blocks, no empty sheet"
    );
    assert_eq!(page_of(&pdf, "Cell A1"), Some(1));
    let (_, _, pixels) = doc
        .render_page_no_text_rgba(3, 0.25)
        .expect("rasterise last block");
    assert!(
        pixels
            .chunks_exact(4)
            .any(|p| p[0] > 200 && p[1] < 50 && p[2] < 50),
        "the last block must retain the background's clipped red strip"
    );
}

/// A cell-less sheet whose absolute drawing starts at a positive origin still
/// contributes its print pages; only the negative-origin empty deck fillers are
/// omitted by the workbook print path.
#[test]
fn xlsx_empty_sheet_with_positive_absolute_image_is_printed() {
    let bytes = xlsx_with_absolute_image();
    let mut parts = gigapdf_core::convert::zip::read_zip(&bytes);
    let drawing = parts
        .get_mut("xl/drawings/drawing2.xml")
        .expect("empty sheet drawing");
    *drawing = String::from_utf8(drawing.clone())
        .expect("utf8 drawing")
        .replace("x=\"-47625\"", "x=\"0\"")
        .into_bytes();
    let mut z = ZipWriter::new();
    for (name, data) in parts {
        z.add_deflated(&name, &data);
    }
    let pdf = office_to_pdf_opts(&z.finish(), &[], false).expect("xlsx converts");
    assert_eq!(
        Document::open(&pdf).expect("open").page_count(),
        4,
        "the positive-origin empty sheet keeps one page beside the three-page grid"
    );
}

/// Text overflow on a fixed drawing canvas creates horizontal pages, but only
/// on vertical bands occupied by that overflow or by content in the block.
#[test]
fn xlsx_text_overflow_paginates_only_occupied_vertical_bands() {
    let bytes = xlsx_add_sheet(&xlsx_with_absolute_image(), 3, &xlsx_two_axis_rows());
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("xlsx converts");
    let doc = Document::open(&pdf).expect("open");
    assert_eq!(
        doc.page_count(),
        7,
        "three canvas pages plus two vertical bands on the first column block only"
    );
    assert_eq!(page_of(&pdf, "Wide"), Some(4));
    assert_eq!(page_of(&pdf, "Second band"), Some(5));
}

/// Without a fixed drawing canvas, unbounded no-wrap prose must not manufacture
/// empty horizontal pages on every vertical band.
#[test]
fn xlsx_unbounded_text_does_not_multiply_vertical_pages() {
    let pdf =
        office_to_pdf_opts(&xlsx_sheet(&xlsx_two_axis_rows()), &[], false).expect("xlsx converts");
    let doc = Document::open(&pdf).expect("open");
    assert_eq!(doc.page_count(), 2, "only the two occupied vertical bands");
    assert_eq!(page_of(&pdf, "Wide"), Some(1));
    assert_eq!(page_of(&pdf, "Second band"), Some(2));
}

/// Empty reserve columns needed by a drawing must not reweight the populated
/// columns: the table grid has as many columns as its colgroup.
#[test]
fn xlsx_horizontal_reserve_keeps_populated_column_widths() {
    let pdf = office_to_pdf_opts(&xlsx_with_absolute_image(), &[], false).expect("xlsx converts");
    let a = left_of(&pdf, "Cell A1").expect("A1 rendered");
    let b = left_of_on_page(&pdf, 1, "B").expect("B1 rendered on the first block");
    assert!(
        (b - a - 47.2047).abs() < 0.2,
        "reserve columns changed B1's offset to {} pt",
        b - a
    );
}

/// The default column width measured on LibreOffice is 47.2047 pt (1665
/// hundredths of a millimetre), not the old 48.189 pt approximation.
#[test]
fn xlsx_default_column_width_matches_calc() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>A</t></is></c><c r="B1" t="inlineStr"><is><t>B</t></is></c></row></sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let a = left_of(&pdf, "A").expect("A rendered");
    let b = left_of(&pdf, "B").expect("B rendered");
    assert!(
        (b - a - 47.2047).abs() < 0.2,
        "default column pitch must be 47.2047 pt, got {}",
        b - a
    );
}

/// A minimal ODS carrying `content_xml` verbatim and **no** `styles.xml` page
/// layout — the shape a spreadsheet application prints on its own default page
/// style (A4 portrait, 2 cm margins, running header + footer).
fn ods(content_xml: &str) -> Vec<u8> {
    let mut z = ZipWriter::new();
    z.add_stored(
        "mimetype",
        b"application/vnd.oasis.opendocument.spreadsheet",
    );
    z.add_deflated("content.xml", content_xml.as_bytes());
    z.add_deflated(
        "styles.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?><office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" office:version="1.3"><office:styles/><office:master-styles/></office:document-styles>"#,
    );
    z.finish()
}

/// The top edge (from the page top) of the first text element containing `needle`.
fn top_of(pdf: &[u8], needle: &str) -> Option<f64> {
    text_elements(pdf)
        .into_iter()
        .find(|(_, t, _, _)| t.contains(needle))
        .map(|(_, _, _, y)| y)
}

/// Every text element of `pdf`, joined.
fn all_text(pdf: &[u8]) -> String {
    text_elements(pdf)
        .into_iter()
        .map(|(_, t, _, _)| t)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A sheet's columns print at the width the application gives them: a column
/// that declares no `<cols>` width is 47.2047 pt wide, and its text starts one
/// cell padding inside it. The engine sized every column from its content, so a
/// two-column sheet came out with the second column anywhere on the page.
#[test]
fn xlsx_columns_print_at_the_application_width() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData><row r="1">
                 <c r="A1" t="inlineStr"><is><t>AAA</t></is></c>
                 <c r="B1" t="inlineStr"><is><t>BBB</t></is></c>
               </row></sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let a = left_of(&pdf, "AAA").expect("A1 rendered");
    let b = left_of(&pdf, "BBB").expect("B1 rendered");
    assert!(
        (a - (XLSX_MARGIN_X + CELL_PAD)).abs() < 1.5,
        "column A starts at the default left margin + cell padding, got {a}"
    );
    assert!(
        (b - a - XLSX_COL_W).abs() < 1.5,
        "column B starts one default column width right of A, got {b} (A at {a})"
    );
}

/// The default XLSX grid starts at Calc's top margin, without the generic HTML
/// table margin, and uses the 13.78 pt row pitch measured on LibreOffice.
#[test]
fn xlsx_default_grid_uses_calc_margin_and_row_pitch() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>One</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Two</t></is></c></row></sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let one = top_of(&pdf, "One").expect("row 1 rendered");
    let two = top_of(&pdf, "Two").expect("row 2 rendered");
    assert!(
        (one - (XLSX_MARGIN_Y + 12.0)).abs() < 1.0,
        "the first baseline must not include the 6 pt HTML table margin: {one}"
    );
    assert!(
        (two - one - 13.78).abs() < 0.2,
        "default row pitch must be 13.78 pt, got {}",
        two - one
    );
}

/// An RTL row with mixed Hebrew and digits uses the content height measured on
/// LibreOffice (16.42 pt), rather than the fixed Latin/default row height.
#[test]
fn xlsx_rtl_rows_use_content_auto_height() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>3 ביוני, 2026</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>3 ביוני, 2026</t></is></c></row></sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let one = top_of(&pdf, "3").expect("row 1 rendered");
    let two = text_elements(&pdf)
        .into_iter()
        .filter(|(_, t, _, _)| t.contains("3"))
        .nth(1)
        .map(|(_, _, _, y)| y)
        .expect("row 2 rendered");
    assert!(
        (two - one - 16.42).abs() < 0.3,
        "RTL auto-height pitch must be 16.42 pt, got {}",
        two - one
    );
}

/// A row that declares `ht` prints at that height. Two declared rows of 100 pt
/// and 20 pt, both bottom-aligned: the second row's text sits exactly one
/// declared height below the first's. The engine ignored `<tr>` height entirely,
/// so every row was sized by its content.
#[test]
fn xlsx_declared_row_height_is_honoured() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData>
                 <row r="1" ht="100" customHeight="1">
                   <c r="A1" t="inlineStr"><is><t>Tall</t></is></c>
                 </row>
                 <row r="2" ht="20" customHeight="1">
                   <c r="A2" t="inlineStr"><is><t>Short</t></is></c>
                 </row>
               </sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let tall = top_of(&pdf, "Tall").expect("row 1 rendered");
    let short = top_of(&pdf, "Short").expect("row 2 rendered");
    assert!(
        (short - tall - 20.0).abs() < 2.0,
        "row 2's text sits one declared row height (20 pt) below row 1's, got {tall} → {short}"
    );
}

/// A row that declares no height prints at the application default (12.785 pt).
#[test]
fn xlsx_rows_without_height_print_at_the_application_default() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData>
                 <row r="1"><c r="A1" t="inlineStr"><is><t>One</t></is></c></row>
                 <row r="2"><c r="A2" t="inlineStr"><is><t>Two</t></is></c></row>
               </sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let one = top_of(&pdf, "One").expect("row 1 rendered");
    let two = top_of(&pdf, "Two").expect("row 2 rendered");
    assert!(
        (two - one - XLSX_ROW_H).abs() < 1.5,
        "rows are one default row height (12.785 pt) apart, got {one} → {two}"
    );
}

/// Cell content is **bottom**-aligned by default, as every spreadsheet
/// application prints it — a short line in a tall row sits at the row's bottom,
/// not at its top (the engine's HTML table default).
#[test]
fn xlsx_cell_content_is_bottom_aligned() {
    let pdf = office_to_pdf_opts(
        &xlsx_sheet(
            r#"<sheetData><row r="1" ht="100" customHeight="1">
                 <c r="A1" t="inlineStr"><is><t>Bottom</t></is></c>
               </row></sheetData>"#,
        ),
        &[],
        false,
    )
    .expect("xlsx converts");
    let y = top_of(&pdf, "Bottom").expect("cell rendered");
    assert!(
        y > XLSX_MARGIN_Y + 60.0,
        "a short line in a 100 pt row must sit at the row's bottom, got {y}"
    );
}

/// An ODS that declares no page layout prints on the application's default page
/// style: A4 **portrait**, 2 cm margins, and a running header (the sheet name)
/// and footer (the page number) in the margins.
#[test]
fn ods_without_page_layout_prints_a4_portrait_with_running_bands() {
    let content = r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.3"><office:body><office:spreadsheet><table:table table:name="Sheet1"><table:table-column/><table:table-row><table:table-cell office:value-type="string"><text:p>Cell</text:p></table:table-cell></table:table-row></office:spreadsheet></office:body></office:document-content>"#;
    let pdf = office_to_pdf_opts(&ods(content), &[], false).expect("ods converts");
    let (w, h) = page_size_of(&pdf);
    assert!(
        (w - 595.3).abs() < 2.0 && (h - 841.9).abs() < 2.0,
        "an ODS with no page layout prints A4 portrait, got {w} x {h}"
    );
    let text = all_text(&pdf);
    assert!(
        text.contains("Sheet1"),
        "the default page style's running header carries the sheet name: {text}"
    );
    let normalised = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        normalised.contains("Page 1"),
        "the default page style's running footer carries the page number: {text}"
    );
}

/// An ODS column that declares no width prints at the application default
/// (2.26 cm = 63.978 pt), on the 2 cm default margin.
#[test]
fn ods_columns_print_at_the_application_width() {
    let content = r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.3"><office:body><office:spreadsheet><table:table table:name="Sheet1"><table:table-column/><table:table-column/><table:table-row><table:table-cell office:value-type="string"><text:p>AAA</text:p></table:table-cell><table:table-cell office:value-type="string"><text:p>BBB</text:p></table:table-cell></table:table-row></office:spreadsheet></office:body></office:document-content>"#;
    let pdf = office_to_pdf_opts(&ods(content), &[], false).expect("ods converts");
    let a = left_of(&pdf, "AAA").expect("A1 rendered");
    let b = left_of(&pdf, "BBB").expect("B1 rendered");
    assert!(
        (a - (ODS_MARGIN + CELL_PAD)).abs() < 1.5,
        "column A starts at the 2 cm default margin + cell padding, got {a}"
    );
    assert!(
        (b - a - ODS_COL_W).abs() < 1.5,
        "column B starts one default column width (63.978 pt) right of A, got {b} (A at {a})"
    );
}

/// A fragment stored in **visual** order under an explicit `LRO` override — the
/// shape the fixed-layout DOCX exporter writes for every right-to-left fragment
/// — must be painted as stored. The engine mirrored all of them: the layout
/// handed the already-visual run to a writer that mirrors every run carrying a
/// right-to-left character, so the whole Hebrew corpus came out mirrored and
/// its words matched nothing.
#[test]
fn lro_wrapped_visual_fragment_is_painted_as_stored() {
    // "םולש" is the visual (pre-reversed) order of the logical "שלום".
    let stored = "\u{202D}\u{05DD}\u{05D5}\u{05DC}\u{05E9}\u{202C}";
    let bytes = docx(
        &[vec![docx_textbox(1, 72.0, 72.0, 200.0, 20.0, stored)]],
        595.3,
        841.9,
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("docx converts");
    let painted: String = text_elements(&pdf)
        .into_iter()
        .map(|(_, t, _, _)| t)
        .collect::<Vec<_>>()
        .concat();
    let strip = |s: &str| {
        s.chars()
            .filter(|c| {
                !c.is_whitespace() && !matches!(*c as u32, 0x202A..=0x202E | 0x2066..=0x2069)
            })
            .collect::<String>()
    };
    assert!(
        strip(&painted).contains("\u{05DD}\u{05D5}\u{05DC}\u{05E9}"),
        "the stored visual order must survive to the page, painted {painted:?}"
    );
}

/// The text of one page of `pdf`, runs joined by a space.
fn page_text(pdf: &[u8], page: usize) -> String {
    text_elements(pdf)
        .into_iter()
        .filter(|(p, _, _, _)| *p == page)
        .map(|(_, t, _, _)| t)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `0 → A`, `25 → Z`, `26 → AA` — the XLSX column letter of a 0-based index.
fn col_letter(mut i: usize) -> String {
    let mut s = String::new();
    i += 1;
    while i > 0 {
        let r = (i - 1) % 26;
        s.insert(0, (b'A' + r as u8) as char);
        i = (i - 1) / 26;
    }
    s
}

/// A sheet wider than the page prints as **column blocks**: as many columns as
/// fit the content width, then the next block on a fresh page (top to bottom,
/// then right — the order a spreadsheet application prints). Without it the
/// layout squeezed every column into the page, which is what took bulletin.xlsx
/// from 41 % to 22 % of matched words.
#[test]
fn xlsx_wide_sheet_prints_in_column_blocks() {
    let mut cells = String::new();
    for c in 0..30 {
        cells.push_str(&format!(
            "<c r=\"{}1\" t=\"inlineStr\"><is><t>R{c:02}</t></is></c>",
            col_letter(c)
        ));
    }
    let sheet = format!("<sheetData><row r=\"1\">{cells}</row></sheetData>");
    let pdf = office_to_pdf_opts(&xlsx_sheet(&sheet), &[], false).expect("xlsx converts");
    let doc = Document::open(&pdf).expect("open");
    // 30 columns of 48.189 pt on a 487 pt content box ⇒ 10 columns per block.
    assert_eq!(doc.page_count(), 3, "three column blocks, one page each");
    let first = page_text(&pdf, 1);
    assert!(
        first.contains("R00") && first.contains("R09") && !first.contains("R10"),
        "the first block holds the first ten columns: {first}"
    );
    let second = page_text(&pdf, 2);
    assert!(
        second.contains("R10") && second.contains("R19") && !second.contains("R20"),
        "the second block holds the next ten: {second}"
    );
}

/// Spreadsheet cells do not wrap unless their style explicitly enables it.
/// LibreOffice prints this two-column merge on one baseline and clips the text
/// at the page's right edge; wrapping it made every later row drift downwards.
#[test]
fn xlsx_merged_cell_does_not_wrap_by_default() {
    let words = "WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW";
    let sheet = format!(
        r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>{words}</t></is></c><c r="C1" t="inlineStr"><is><t>T</t></is></c></row></sheetData><mergeCells count="1"><mergeCell ref="A1:B1"/></mergeCells>"#
    );
    let pdf = office_to_pdf_opts(&xlsx_sheet(&sheet), &[], false).expect("xlsx converts");
    let mut lines: Vec<f64> = text_elements(&pdf)
        .into_iter()
        .filter(|(_, t, _, _)| t.contains('W'))
        .map(|(_, _, _, y)| y)
        .collect();
    lines.sort_by(|a, b| a.partial_cmp(b).unwrap());
    lines.dedup_by(|a, b| (*a - *b).abs() < 1.0);
    assert_eq!(
        lines.len(),
        1,
        "the merged cell stays on one line: {lines:?}"
    );
}

/// An ODS `table:number-columns-spanned` merge: the anchor must really SPAN the
/// covered columns and keep the spreadsheet's default no-wrap behaviour. The
/// covered cell must not add a column of its own.
#[test]
fn ods_spanned_cell_spans_its_columns() {
    // Eight words make any accidental rewrap visible as extra baselines.
    let words = "WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW WWWWWWWW";
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.3"><office:body><office:spreadsheet><table:table table:name="Sheet1"><table:table-column/><table:table-column/><table:table-column/><table:table-row><table:table-cell table:number-columns-spanned="2" office:value-type="string"><text:p>{words}</text:p></table:table-cell><table:covered-table-cell/><table:table-cell office:value-type="string"><text:p>T</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#
    );
    let pdf = office_to_pdf_opts(&ods(&content), &[], false).expect("ods converts");
    let mut lines: Vec<f64> = text_elements(&pdf)
        .into_iter()
        .filter(|(_, t, _, _)| t.contains('W'))
        .map(|(_, _, _, y)| y)
        .collect();
    lines.sort_by(|a, b| a.partial_cmp(b).unwrap());
    lines.dedup_by(|a, b| (*a - *b).abs() < 1.0);
    assert_eq!(
        lines.len(),
        1,
        "LibreOffice keeps the two-column anchor on one line, got {lines:?}"
    );
    let wide = left_of(&pdf, "W").expect("anchor rendered");
    let third = left_of(&pdf, "T").expect("third cell rendered");
    assert!(
        (third - wide - 2.0 * ODS_COL_W).abs() < 2.0,
        "the covered cell must not add a column of its own: anchor at {wide}, third cell at {third}"
    );
}

/// A page-anchored image keeps its own page's coordinates. In pitch.odt every
/// background after page 1 was painted around PDF y=-540 and clipped away.
#[test]
fn odt_page_anchored_background_survives_on_the_second_page() {
    let rgba = [255u8, 0, 0, 255].repeat(16);
    let png = gigapdf_core::raster::png::encode_png(4, 4, &rgba);
    let bytes = odt_with_images(
        &[
            vec![odt_image_frame(1, 1, 100.0, 100.0, "Pictures/bg.png")],
            vec![odt_image_frame(2, 2, 100.0, 100.0, "Pictures/bg.png")],
        ],
        100.0,
        100.0,
        &[("Pictures/bg.png", png.as_slice())],
    );
    let pdf = office_to_pdf_opts(&bytes, &[], false).expect("odt converts");
    let doc = Document::open(&pdf).expect("open");
    assert_eq!(doc.page_count(), 2);
    let (_, _, pixels) = doc
        .render_page_no_text_rgba(2, 0.25)
        .expect("rasterise page 2");
    let red = pixels
        .chunks_exact(4)
        .filter(|p| p[0] > 200 && p[1] < 50 && p[2] < 50)
        .count();
    assert!(
        red * 10 >= pixels.len() / 4 * 9,
        "page 2 must carry its red background, red pixels={red}/{}",
        pixels.len() / 4
    );
}

/// LibreOffice repeats a merge anchor on the next horizontal print page, one
/// column before that page's first cell. The overlay carries only the repeated
/// text and does not widen or renormalise the table.
#[test]
fn xlsx_merge_anchor_repeats_at_the_negative_page_offset() {
    let mut cells = String::new();
    for c in 0..30 {
        cells.push_str(&format!(
            "<c r=\"{}1\" t=\"inlineStr\"><is><t>R{c:02}</t></is></c>",
            col_letter(c)
        ));
    }
    let sheet = format!(
        r#"<sheetData><row r="1">{cells}</row></sheetData><mergeCells count="5"><mergeCell ref="J1:M1"/><mergeCell ref="N1:S1"/><mergeCell ref="T1:V1"/><mergeCell ref="W1:AA1"/><mergeCell ref="AB1:AD1"/></mergeCells>"#
    );
    let pdf = office_to_pdf_opts(&xlsx_sheet(&sheet), &[], false).expect("xlsx converts");
    let repeated = left_of_on_page(&pdf, 2, "R09").expect("J1 repeats on page 2");
    assert!(
        (repeated - (XLSX_MARGIN_X - XLSX_COL_W + CELL_PAD)).abs() < 2.0,
        "J1 repeats one column before K, at {repeated}"
    );
    let next = left_of_on_page(&pdf, 3, "R19").expect("T1 repeats on page 3");
    assert!(
        (next - (XLSX_MARGIN_X - XLSX_COL_W + CELL_PAD)).abs() < 2.0,
        "T1 repeats one column before U, at {next}"
    );
}
