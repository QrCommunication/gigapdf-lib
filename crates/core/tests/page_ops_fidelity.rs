//! Page-operation fidelity: merge, split, extract, organise, flatten and
//! watermark must never lose or alter what the user did not ask to change.
//!
//! Every test here was written against a defect measured on the engine: the
//! fixture is either a repository PDF or a hand-built document that exercises
//! the ISO 32000-1 rule the engine got wrong.

use gigapdf_core::Document;

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("read fixture {path}: {e}"))
}

/// Assemble a PDF from raw object bodies (object 1 is the catalog).
fn pdf_from_objects(objects: &[String]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn stream_object(dict_entries: &str, body: &str) -> String {
    format!("<< {dict_entries} /Length {} >>\nstream\n{body}\nendstream", body.len())
}

/// A five-page document whose page tree is `root → intermediate → pages`, the
/// intermediate node carrying the inheritable `/MediaBox` + `/Resources`
/// (ISO 32000-1 §7.7.3.4) that every page relies on.
fn inherited_tree_pdf() -> Vec<u8> {
    let page_content = "BT /F1 24 Tf 20 300 Td (Inherited) Tj ET";
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 2 >>".to_string(),
        "<< /Type /Pages /Parent 2 0 R /Kids [4 0 R 5 0 R] /Count 2 \
          /MediaBox [0 0 200 400] /Resources << /Font << /F1 6 0 R >> >> >>"
            .to_string(),
        "<< /Type /Page /Parent 3 0 R /Contents 7 0 R >>".to_string(),
        "<< /Type /Page /Parent 3 0 R /Contents 8 0 R >>".to_string(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        stream_object("", page_content),
        stream_object("", page_content),
    ])
}

/// A one-page document whose root `/Pages` node carries the inheritable
/// `/MediaBox` and `/Resources` the single page relies on.
fn inherited_root_pdf(media: &str) -> Vec<u8> {
    let page_content = "BT /F1 24 Tf 20 300 Td (Appended) Tj ET";
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox {media} \
             /Resources << /Font << /F1 4 0 R >> >> >>"
        ),
        "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".to_string(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        stream_object("", page_content),
    ])
}

/// A one-page document whose page declares its own `/MediaBox`.
fn plain_page_pdf() -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        stream_object("", "BT /F1 24 Tf 20 700 Td (Base) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ])
}

/// A five-page document labelled `i, ii, iii` then `1, 2` (front matter).
fn labelled_pdf() -> Vec<u8> {
    let body = "BT /F1 24 Tf 20 700 Td (Page) Tj ET";
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /PageLabels << /Nums [0 << /S /r /St 1 >> 3 << /S /D /St 1 >>] >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R 7 0 R] /Count 5 >>".to_string(),
    ];
    for i in 0..5 {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R \
             /Resources << /Font << /F1 8 0 R >> >> >>",
            9 + i
        ));
    }
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
    for _ in 0..5 {
        objects.push(stream_object("", body));
    }
    pdf_from_objects(&objects)
}

/// A page carrying two annotations: one with an appearance stream whose
/// `/BBox` origin is not the annotation `/Rect` origin, one that has no `/AP`
/// and no drawable appearance of its own (a Popup).
fn annot_page_pdf(flags: i64) -> Vec<u8> {
    let appearance = "0 0 1 rg 0 0 200 30 re f";
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R 7 0 R] >>"
            .to_string(),
        stream_object("", "BT /F1 24 Tf 20 700 Td (Body) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        format!(
            "<< /Type /Annot /Subtype /Square /Rect [100 500 300 530] /F {flags} \
             /AP << /N 8 0 R >> >>"
        ),
        "<< /Type /Annot /Subtype /Popup /Rect [100 400 300 430] /F 4 >>".to_string(),
        stream_object(
            "/Type /XObject /Subtype /Form /BBox [0 0 200 30] /Matrix [1 0 0 1 0 0]",
            appearance,
        ),
    ])
}

/// A page carrying a single annotation that has no `/AP` — a viewer draws it
/// from the dictionary, so flattening must bake that appearance.
fn freetext_page_pdf() -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] >>"
            .to_string(),
        stream_object("", "BT /F1 24 Tf 20 700 Td (Body) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /Annot /Subtype /FreeText /Rect [100 400 300 430] /F 4 \
          /Contents (Note) /DA (/Helv 12 Tf 0 g) >>"
            .to_string(),
    ])
}

// ── split / extract ─────────────────────────────────────────────────────────

/// A page number outside the document must be refused, never silently dropped:
/// the application builds merge ranges against a 100 000-page sentinel, so a
/// silent drop turns "pages 1-100" on a 5-page file into a 5-page result.
#[test]
fn extract_pages_refuses_a_page_number_outside_the_document() {
    let doc = Document::open(&fixture("multi-page.pdf")).expect("open");
    assert_eq!(doc.page_count(), 5);
    let err = doc.extract_pages(&[1, 2, 9]);
    assert!(
        err.is_err(),
        "extract_pages silently dropped the out-of-range page instead of failing"
    );
}

/// Extracting pages must carry their labels with them: the extracted page 4 of
/// a `i, ii, iii, 1, 2` document is labelled `1`, not `i`.
#[test]
fn extract_pages_keeps_the_labels_of_the_extracted_pages() {
    let doc = Document::open(&labelled_pdf()).expect("open");
    assert_eq!(doc.page_label(4), "1");
    let chunk = Document::open(&doc.extract_pages(&[4, 5]).expect("extract")).expect("reopen");
    assert_eq!(chunk.page_count(), 2);
    assert_eq!(chunk.page_label(1), "1", "label of source page 4 was lost");
    assert_eq!(chunk.page_label(2), "2", "label of source page 5 was lost");
}

// ── organise ────────────────────────────────────────────────────────────────

/// Deleting a page must keep the labels of the surviving pages attached to the
/// same pages.
#[test]
fn delete_page_keeps_the_labels_of_the_surviving_pages() {
    let mut doc = Document::open(&labelled_pdf()).expect("open");
    doc.delete_page(2).expect("delete");
    assert_eq!(doc.page_count(), 4);
    assert_eq!(doc.page_label(1), "i");
    assert_eq!(doc.page_label(2), "iii", "label slid onto the wrong page");
    assert_eq!(doc.page_label(3), "1");
    assert_eq!(doc.page_label(4), "2");
}

/// Moving a page must keep the labels attached to the pages that moved.
#[test]
fn move_page_keeps_the_labels_attached_to_their_pages() {
    let mut doc = Document::open(&labelled_pdf()).expect("open");
    doc.move_page(1, 4).expect("move");
    // Source order was i, ii, iii, 1, 2; after moving page 1 to position 4 the
    // order is ii, iii, 1, i, 2.
    assert_eq!(doc.page_label(1), "ii");
    assert_eq!(doc.page_label(2), "iii");
    assert_eq!(doc.page_label(3), "1");
    assert_eq!(doc.page_label(4), "i");
    assert_eq!(doc.page_label(5), "2");
}

/// Rebuilding the page tree flat must not drop attributes a page inherits from
/// an intermediate `/Pages` node (ISO 32000-1 §7.7.3.4).
#[test]
fn move_page_keeps_attributes_inherited_from_an_intermediate_node() {
    let mut doc = Document::open(&inherited_tree_pdf()).expect("open");
    assert_eq!(doc.page_boxes(1).expect("boxes").media, [0.0, 0.0, 200.0, 400.0]);
    doc.move_page(1, 2).expect("move");
    assert_eq!(
        doc.page_boxes(1).expect("boxes").media,
        [0.0, 0.0, 200.0, 400.0],
        "inherited /MediaBox was lost when the page tree was flattened"
    );
    assert_eq!(
        doc.page_boxes(2).expect("boxes").media,
        [0.0, 0.0, 200.0, 400.0]
    );
}

/// A page that inherits its `/MediaBox` and `/Rotate` must report them through
/// `page_info` — the application derives both the rotate delta and the
/// watermark placement from it.
#[test]
fn page_info_resolves_inherited_mediabox_and_rotate() {
    let pdf = pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 300 500] /Rotate 90 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_string(),
        stream_object("", "BT ET"),
    ]);
    let doc = Document::open(&pdf).expect("open");
    let (w, h, rot) = doc.page_info(1).expect("page info");
    assert_eq!((w, h), (300.0, 500.0), "inherited /MediaBox was ignored");
    assert_eq!(rot, 90, "inherited /Rotate was ignored");
    assert_eq!(doc.page_media_box(1).expect("media box"), [0.0, 0.0, 300.0, 500.0]);
}

// ── merge ───────────────────────────────────────────────────────────────────

/// An appended page must keep the attributes it inherited in its own document,
/// not silently adopt the destination's root attributes.
#[test]
fn append_pages_keeps_attributes_inherited_by_the_appended_page() {
    let mut base = Document::open(&plain_page_pdf()).expect("open base");
    base.append_pages_from(&inherited_root_pdf("[0 0 300 300]"))
        .expect("append");
    assert_eq!(base.page_count(), 2);
    assert_eq!(
        base.page_boxes(2).expect("boxes").media,
        [0.0, 0.0, 300.0, 300.0],
        "the appended page adopted the destination /MediaBox"
    );
}

/// Appending a document with a form must keep its fields fillable — the
/// widgets are copied with the pages but the AcroForm `/Fields` array is not.
#[test]
fn append_pages_keeps_the_appended_form_fields() {
    let mut base = Document::open(&plain_page_pdf()).expect("open base");
    base.append_pages_from(&fixture("with-forms.pdf"))
        .expect("append");
    let fields = base.form_fields().expect("fields");
    assert!(
        !fields.is_empty(),
        "the appended document's form fields were dropped (widgets are orphaned)"
    );
}

/// A duplicated page must own its annotations: an edit to one page's markup
/// (here a content scale, which rewrites the annotation `/Rect`) must not move
/// the copy's.
#[test]
fn copy_page_gives_the_duplicate_its_own_annotations() {
    let mut doc = Document::open(&annot_page_pdf(4)).expect("open");
    doc.copy_page(1).expect("copy");
    assert_eq!(doc.page_count(), 2);
    let before = doc.page_annotations(2).expect("annots")[0].rect;
    doc.scale_page_content(1, 0.5).expect("scale page 1");
    assert_eq!(
        doc.page_annotations(2).expect("annots")[0].rect,
        before,
        "the duplicate shares its annotation objects with the source page"
    );
}

/// A page asked for twice must appear twice, as two independent pages — not as
/// one object listed twice in `/Kids`.
#[test]
fn extract_pages_gives_a_repeated_page_its_own_object() {
    let doc = Document::open(&annot_page_pdf(4)).expect("open");
    let mut chunk = Document::open(&doc.extract_pages(&[1, 1]).expect("extract")).expect("reopen");
    assert_eq!(chunk.page_count(), 2, "a page requested twice must appear twice");
    let before = chunk.page_annotations(2).expect("annots")[0].rect;
    chunk.scale_page_content(1, 0.5).expect("scale page 1");
    assert_eq!(
        chunk.page_annotations(2).expect("annots")[0].rect,
        before,
        "the two copies are the same page object"
    );
}

// ── flatten ─────────────────────────────────────────────────────────────────

/// Flattening must paint each appearance **inside its `/Rect`** — the
/// ISO 32000-1 §12.5.5 BBox→Rect mapping — so the flattened page renders
/// exactly like the annotated one.
#[test]
fn flatten_annotations_paints_each_appearance_inside_its_rect() {
    let mut doc = Document::open(&annot_page_pdf(4)).expect("open");
    let before = doc.render_page(1, 1.0).expect("render before");
    doc.flatten_annotations(1).expect("flatten");
    let after = doc.render_page(1, 1.0).expect("render after");
    assert_eq!(
        before, after,
        "the flattened page does not render like the annotated page"
    );
}

/// A hidden (`/F` bit 2) or NoView (bit 6) annotation is not painted by a
/// viewer, so flattening must not paint it either.
#[test]
fn flatten_annotations_leaves_hidden_annotations_unpainted() {
    let mut doc = Document::open(&annot_page_pdf(2)).expect("open");
    let before = doc.render_page(1, 1.0).expect("render before");
    doc.flatten_annotations(1).expect("flatten");
    let after = doc.render_page(1, 1.0).expect("render after");
    assert_eq!(
        before, after,
        "a hidden annotation was painted into the flattened content"
    );
}

/// When only some annotations can be baked, the baked ones must be dropped
/// from `/Annots` — keeping them paints the appearance twice.
#[test]
fn flatten_annotations_does_not_paint_an_appearance_twice() {
    let mut doc = Document::open(&annot_page_pdf(4)).expect("open");
    doc.flatten_annotations(1).expect("flatten");
    let remaining = doc.page_annotations(1).expect("annots");
    assert_eq!(
        remaining.len(),
        1,
        "the baked annotation was kept as live markup and is painted twice"
    );
}

/// An annotation without `/AP` still draws — the reader synthesises its
/// appearance — so the flatten must keep it as live markup rather than bake a
/// guess or drop it: either way the flattened page would stop rendering like
/// the annotated one.
#[test]
fn flatten_annotations_keeps_an_annotation_without_an_appearance() {
    let mut doc = Document::open(&freetext_page_pdf()).expect("open");
    let before = doc.render_page(1, 1.0).expect("render before");
    doc.flatten_annotations(1).expect("flatten");
    let after = doc.render_page(1, 1.0).expect("render after");
    assert_eq!(
        before, after,
        "an annotation without /AP was dropped by the flatten"
    );
    assert_eq!(
        doc.page_annotations(1).expect("annots").len(),
        1,
        "the annotation must stay live markup — the file cannot draw it"
    );
}

/// Flattening a form must bake every widget, including those whose appearance
/// the producer never built — dropping `/AcroForm` without baking them erases
/// the field values.
#[test]
fn flatten_form_bakes_widgets_that_have_no_appearance() {
    let pdf = pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] /DA (/Helv 0 Tf) >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
          /Resources << /Font << /F1 6 0 R >> >> /Annots [5 0 R] >>"
            .to_string(),
        stream_object("", "BT /F1 24 Tf 20 700 Td (Body) Tj ET"),
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /V (Jane Doe) /Rect [100 500 300 530] \
          /DA (/Helv 12 Tf 0 g) /F 4 >>"
            .to_string(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ]);
    let mut doc = Document::open(&pdf).expect("open");
    doc.flatten_form().expect("flatten form");
    let text: String = doc
        .page_text_runs(1)
        .expect("runs")
        .iter()
        .map(|run| run.text.clone())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("Jane"),
        "the field value disappeared when the form was flattened (page text: {text:?})"
    );
    assert!(
        doc.form_fields().expect("fields").is_empty(),
        "the flattened document is still fillable"
    );
}

// ── watermark ───────────────────────────────────────────────────────────────

/// A page without a `/Contents` entry is a legal blank page — watermarking it
/// must stamp it, not fail.
#[test]
fn watermark_stamps_a_page_without_a_content_stream() {
    let pdf = pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
    ]);
    let mut doc = Document::open(&pdf).expect("open");
    doc.add_watermark(1, 100.0, 400.0, 24.0, "CONFIDENTIAL", [0.5, 0.5, 0.5], 0.3, 0.0)
        .expect("watermark a content-less page");
    let content = doc.page_content(1).expect("content");
    assert!(
        content.windows(12).any(|w| w == b"CONFIDENTIAL"),
        "the watermark was not written to the page"
    );
}

// ── regressions measured on the corpus ─────────────────────────────────────

/// A page carrying three annotations that have **no** `/AP`: a Highlight laid
/// over the body text, a sticky note and a link with a border.
fn markup_page_pdf() -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R 7 0 R 8 0 R] >>"
            .to_string(),
        stream_object("", "BT /F1 24 Tf 20 700 Td (Body) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        // Highlight over the body text — no `/AP`, the reader synthesises it.
        "<< /Type /Annot /Subtype /Highlight /Rect [20 690 200 720] /F 4 \
          /C [1 1 0] /QuadPoints [20 720 200 720 20 690 200 690] >>"
            .to_string(),
        // Sticky note — no `/AP`, the reader draws its own icon.
        "<< /Type /Annot /Subtype /Text /Rect [400 400 420 420] /F 4 /Name /Note \
          /Contents (note) /Open false >>"
            .to_string(),
        // Link with a border — no `/AP`, the reader strokes the border itself.
        "<< /Type /Annot /Subtype /Link /Rect [50 600 230 625] /Border [0 0 1] /F 4 >>"
            .to_string(),
    ])
}

/// The application builds its merge ranges against a 100 000-page sentinel
/// (`apps/web/src/app/api/pdf/merge/route.ts`), so a range that runs past the
/// end of a document must be clamped to the pages that exist. Refusing it
/// turns "pages 1-100000" — i.e. *every page* — into a failed merge.
#[test]
fn extract_pages_clamps_a_range_that_runs_past_the_end() {
    let doc = Document::open(&fixture("multi-page.pdf")).expect("open");
    assert_eq!(doc.page_count(), 5);
    let chunk = Document::open(&doc.extract_pages(&[1, 2, 3, 4, 5, 6, 7, 8]).expect("extract"))
        .expect("reopen");
    assert_eq!(
        chunk.page_count(),
        5,
        "a range running past the end must be clamped to the pages that exist"
    );
}

/// A page number that cannot belong to a clamped range is still refused: the
/// document would otherwise come back shorter than the caller asked for.
#[test]
fn extract_pages_refuses_a_run_that_starts_past_the_end() {
    let doc = Document::open(&fixture("multi-page.pdf")).expect("open");
    assert!(
        doc.extract_pages(&[1, 2, 7, 8]).is_err(),
        "a run that starts past the end cannot be clamped and must be refused"
    );
}

/// An annotation whose appearance comes from the reader's own icon set, border
/// rules or blend modes (a sticky note, a link border, a highlight) must stay
/// live markup: baking a synthesised guess paints something no reader ever
/// drew — measured on `fixtures/with-annotations.pdf`, where a synthesising
/// bake differed from the annotated page by 2 809 pixels.
#[test]
fn flatten_annotations_keeps_annotations_whose_appearance_it_cannot_reproduce() {
    let mut doc = Document::open(&markup_page_pdf()).expect("open");
    assert_eq!(doc.page_annotations(1).expect("annots").len(), 3);
    let baked = doc.flatten_annotations(1).expect("flatten");
    assert_eq!(baked, 0, "no annotation carries an /AP, so none can be baked");
    let left = doc.page_annotations(1).expect("annots");
    let subtypes: Vec<String> = left.iter().map(|a| a.subtype.clone()).collect();
    assert_eq!(left.len(), 3, "every annotation must survive the flatten");
    assert!(subtypes.iter().any(|s| s == "Text"), "sticky note was dropped");
    assert!(subtypes.iter().any(|s| s == "Link"), "link border was dropped");
    assert!(subtypes.iter().any(|s| s == "Highlight"), "highlight was dropped");
}

/// Nothing may be painted for an annotation that carries no `/AP`: a Highlight
/// baked without the Multiply blend mode (ISO 32000-1 §12.5.6.11) erases the
/// text it highlights, which is a content loss the flatten must never cause.
#[test]
fn flatten_annotations_does_not_paint_an_annotation_without_an_appearance() {
    let mut doc = Document::open(&markup_page_pdf()).expect("open");
    let before = doc.page_content(1).expect("content before");
    doc.flatten_annotations(1).expect("flatten");
    assert_eq!(
        doc.page_content(1).expect("content after"),
        before,
        "the page content was rewritten for an annotation the file cannot draw"
    );
}

/// The flattened page must render exactly like the annotated one — text under
/// a highlight included.
#[test]
fn flatten_annotations_keeps_the_text_under_a_highlight_visible() {
    let mut doc = Document::open(&markup_page_pdf()).expect("open");
    let before = doc.render_page(1, 1.0).expect("render before");
    doc.flatten_annotations(1).expect("flatten");
    let after = doc.render_page(1, 1.0).expect("render after");
    assert_eq!(
        before, after,
        "the flattened page does not render like the annotated page"
    );
}
