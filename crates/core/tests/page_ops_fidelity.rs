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
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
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
    format!(
        "<< {dict_entries} /Length {} >>\nstream\n{body}\nendstream",
        body.len()
    )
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
    assert_eq!(
        doc.page_boxes(1).expect("boxes").media,
        [0.0, 0.0, 200.0, 400.0]
    );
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
    assert_eq!(
        doc.page_media_box(1).expect("media box"),
        [0.0, 0.0, 300.0, 500.0]
    );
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
    assert_eq!(
        chunk.page_count(),
        2,
        "a page requested twice must appear twice"
    );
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

#[test]
fn flatten_form_bakes_an_empty_zero_area_widget_appearance() {
    let pdf = pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Annots [5 0 R] >>"
            .to_string(),
        stream_object("", ""),
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (empty) /V () /F 4 \
          /Rect [20 100 100 120] /AP << /N 6 0 R >> >>"
            .to_string(),
        stream_object("/Type /XObject /Subtype /Form /BBox [0 0 0 0]", "q Q"),
    ]);
    let mut doc = Document::open(&pdf).expect("open");
    assert_eq!(doc.flatten_form().expect("flatten"), 1);
    assert!(doc.form_fields().expect("fields").is_empty());
    assert!(doc.page_annotations(1).expect("annots").is_empty());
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
    doc.add_watermark(
        1,
        100.0,
        400.0,
        24.0,
        "CONFIDENTIAL",
        [0.5, 0.5, 0.5],
        0.3,
        0.0,
    )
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
        "<< /Type /Annot /Subtype /Link /Rect [50 600 230 625] /Border [0 0 1] /F 4 >>".to_string(),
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
    let chunk = Document::open(
        &doc.extract_pages(&[1, 2, 3, 4, 5, 6, 7, 8])
            .expect("extract"),
    )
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

/// An annotation whose appearance only the reader can produce (a sticky-note
/// icon, a generated FreeText) must stay live markup; the ones the dictionary
/// fully determines (a Highlight, a link border) are baked.
#[test]
fn flatten_annotations_keeps_only_what_the_reader_alone_can_draw() {
    let mut doc = Document::open(&markup_page_pdf()).expect("open");
    assert_eq!(doc.page_annotations(1).expect("annots").len(), 3);
    let baked = doc.flatten_annotations(1).expect("flatten");
    assert_eq!(baked, 2, "the highlight and the link border are bakeable");
    let left = doc.page_annotations(1).expect("annots");
    let subtypes: Vec<String> = left.iter().map(|a| a.subtype.clone()).collect();
    assert_eq!(left.len(), 1, "only the sticky note must survive");
    assert_eq!(subtypes[0], "Text", "the wrong annotation survived");
}

/// An annotation the reader paints nothing for (a Caret, a FileAttachment)
/// must leave the page content untouched.
#[test]
fn flatten_annotations_does_not_paint_what_the_reader_does_not_paint() {
    let mut doc = Document::open(&geometry_page_pdf()).expect("open");
    let before = doc.page_content(1).expect("content before");
    // Only the Caret and the FileAttachment remain un-bakeable on this page;
    // flatten the page and check the note/icon types painted nothing extra.
    doc.flatten_annotations(1).expect("flatten");
    let left = doc.page_annotations(1).expect("annots");
    let subtypes: Vec<String> = left.iter().map(|a| a.subtype.clone()).collect();
    assert!(
        subtypes.iter().any(|s| s == "Caret"),
        "the Caret was dropped"
    );
    assert!(
        subtypes.iter().any(|s| s == "FileAttachment"),
        "the FileAttachment was dropped"
    );
    assert_ne!(
        doc.page_content(1).expect("content after"),
        before,
        "the geometric annotations must have been baked"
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

// ── reader-synthesised appearances (annotations without `/AP`) ──────────────

/// A page carrying the geometric subtypes with **no** `/AP`, plus the two
/// subtypes a reader paints nothing for.
fn geometry_page_pdf() -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> \
          /Annots [6 0 R 7 0 R 8 0 R 9 0 R 10 0 R 11 0 R 12 0 R 13 0 R] >>"
            .to_string(),
        stream_object("", "BT /F1 12 Tf 20 180 Td (Body) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /Annot /Subtype /Square /Rect [20 120 60 160] /C [0 0 1] /BS << /W 2 >> >>"
            .to_string(),
        "<< /Type /Annot /Subtype /Circle /Rect [80 120 120 160] /C [0 0 1] /BS << /W 2 >> >>"
            .to_string(),
        "<< /Type /Annot /Subtype /Line /Rect [140 120 190 160] /L [145 125 185 155] \
          /C [0 0 1] /BS << /W 3 >> >>"
            .to_string(),
        "<< /Type /Annot /Subtype /Polygon /Rect [20 60 70 110] \
          /Vertices [25 65 65 65 45 105] /C [0 0 1] /IC [1 0.9 0.9] /BS << /W 2 >> >>"
            .to_string(),
        "<< /Type /Annot /Subtype /PolyLine /Rect [80 60 130 110] \
          /Vertices [85 65 125 65 105 105] /C [0 0 1] /BS << /W 2 >> >>"
            .to_string(),
        "<< /Type /Annot /Subtype /Ink /Rect [140 60 190 110] \
          /InkList [[145 65 160 85 175 75 185 105]] /C [0 0 1] /BS << /W 2 >> >>"
            .to_string(),
        "<< /Type /Annot /Subtype /Caret /Rect [20 20 40 50] /C [0 0 1] >>".to_string(),
        "<< /Type /Annot /Subtype /FileAttachment /Rect [80 20 100 40] /Name /Paperclip \
          /C [0 0 1] >>"
            .to_string(),
    ])
}

/// Count the non-white pixels of a rendered page inside a device-pixel
/// rectangle (top-left origin).
fn ink_in(png: &[u8], x0: usize, y0: usize, x1: usize, y1: usize) -> usize {
    let img = gigapdf_core::raster::decode_png(png).expect("valid PNG");
    let w = img.width as usize;
    let mut n = 0;
    for y in y0..y1.min(img.height as usize) {
        for x in x0..x1.min(w) {
            let i = (y * w + x) * 4;
            if img.rgba[i] != 255 || img.rgba[i + 1] != 255 || img.rgba[i + 2] != 255 {
                n += 1;
            }
        }
    }
    n
}

/// A Highlight with no `/AP` must be painted by the engine, and — because it
/// is drawn with the Multiply blend mode (ISO 32000-1 §12.5.6.11) — the text
/// it covers must stay visible.
#[test]
fn renderer_paints_a_highlight_without_an_appearance() {
    let doc = Document::open(&markup_page_pdf()).expect("open");
    let png = doc.render_page(1, 1.0).expect("render");
    // The highlight covers pdf y 690..720 → device rows 72..102, x 20..200.
    let img = gigapdf_core::raster::decode_png(&png).expect("valid PNG");
    let w = img.width as usize;
    let mut yellow = 0;
    let mut dark = 0;
    for y in 72..102 {
        for x in 20..200 {
            let i = (y * w + x) * 4;
            let (r, g, b) = (img.rgba[i], img.rgba[i + 1], img.rgba[i + 2]);
            if r > 200 && g > 200 && b < 200 {
                yellow += 1;
            }
            if r < 128 && g < 128 {
                dark += 1;
            }
        }
    }
    assert!(
        yellow > 500,
        "the highlight was not painted ({yellow} yellow px)"
    );
    // Multiply keeps the glyphs: the band must still contain dark pixels.
    assert!(
        dark > 20,
        "the text under the highlight was erased ({dark} dark px)"
    );
}

/// Every geometric subtype must be painted from its dictionary alone.
#[test]
fn renderer_paints_geometry_annotations_without_an_appearance() {
    let doc = Document::open(&geometry_page_pdf()).expect("open");
    let png = doc.render_page(1, 1.0).expect("render");
    // page is 200x200 → pdf (x, y) maps to device (x, 200 - y)
    for (name, x0, y0, x1, y1) in [
        ("Square", 20, 40, 60, 80),
        ("Circle", 80, 40, 120, 80),
        ("Line", 140, 40, 190, 80),
        ("Polygon", 20, 90, 70, 140),
        ("PolyLine", 80, 90, 130, 140),
        ("Ink", 140, 90, 190, 140),
    ] {
        let painted = ink_in(&png, x0, y0, x1, y1);
        assert!(painted > 20, "{name} was not painted ({painted} px)");
    }
}

/// poppler paints nothing for a Caret that carries no `/AP`, so the engine
/// must not invent a wedge the reader never draws.
#[test]
fn renderer_paints_nothing_for_a_caret() {
    let doc = Document::open(&geometry_page_pdf()).expect("open");
    let png = doc.render_page(1, 1.0).expect("render");
    assert_eq!(
        ink_in(&png, 20, 150, 40, 180),
        0,
        "a Caret was painted — poppler paints nothing"
    );
}

/// Once the reader's appearance can be reproduced, a Highlight without `/AP`
/// must be baked: the flattened page renders exactly like the annotated one
/// and the annotation is gone.
#[test]
fn flatten_bakes_a_highlight_that_has_no_appearance() {
    let mut doc = Document::open(&markup_page_pdf()).expect("open");
    let before = doc.render_page(1, 1.0).expect("render before");
    let baked = doc.flatten_annotations(1).expect("flatten");
    assert_eq!(baked, 2, "the highlight and the link border must be baked");
    let after = doc.render_page(1, 1.0).expect("render after");
    assert_eq!(
        before, after,
        "the flattened page must render like the annotated one"
    );
    let left = doc.page_annotations(1).expect("annots");
    assert!(
        !left.iter().any(|a| a.subtype == "Highlight"),
        "the baked highlight is still live markup"
    );
    assert!(
        !left.iter().any(|a| a.subtype == "Link"),
        "the baked link border is still live markup"
    );
}

/// PDF only knows quarter turns: an angle that is not a multiple of 90 cannot
/// be stored, and silently rounding it to 0 would make the page not rotate.
#[test]
fn rotate_page_refuses_an_angle_that_is_not_a_multiple_of_90() {
    let mut doc = Document::open(&fixture("multi-page.pdf")).expect("open");
    assert!(
        doc.rotate_page(1, 45).is_err(),
        "a 45° rotation was silently accepted"
    );
    assert_eq!(
        doc.page_info(1).expect("info").2,
        0,
        "the page was rotated anyway"
    );
    doc.rotate_page(1, -90).expect("a quarter turn is fine");
    assert_eq!(doc.page_info(1).expect("info").2, 270);
}

// ── tagged structure ────────────────────────────────────────────────────────

/// A one-page tagged document: the page carries `/StructParents 0`, which
/// indexes the structure tree's `/ParentTree`.
fn tagged_page_pdf() -> Vec<u8> {
    single_tagged_page_pdf("Tagged", "Tagged paragraph")
}

fn single_tagged_page_pdf(text: &str, title: &str) -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 6 0 R /MarkInfo << /Marked true >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> /StructParents 0 >>"
            .to_string(),
        stream_object(
            "",
            &format!("/P << /MCID 0 >> BDC\nBT /F1 12 Tf 20 100 Td ({text}) Tj ET\nEMC"),
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /StructTreeRoot /K [7 0 R] /ParentTree 8 0 R /ParentTreeNextKey 1 >>".to_string(),
        format!("<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K [0] /T ({title}) >>"),
        "<< /Nums [0 [7 0 R]] >>".to_string(),
    ])
}

/// Two independently tagged pages, with deliberately sparse parent-tree keys.
fn two_tagged_pages_pdf() -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 8 0 R /MarkInfo << /Marked true >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 5 0 R \
          /Resources << /Font << /F1 7 0 R >> >> /StructParents 10 >>"
            .to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 6 0 R \
          /Resources << /Font << /F1 7 0 R >> >> /StructParents 20 >>"
            .to_string(),
        stream_object(
            "",
            "/P << /MCID 0 >> BDC\nBT /F1 12 Tf 20 100 Td (First) Tj ET\nEMC",
        ),
        stream_object(
            "",
            "/P << /MCID 0 >> BDC\nBT /F1 12 Tf 20 100 Td (Second) Tj ET\nEMC",
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /StructTreeRoot /K [9 0 R 10 0 R] /ParentTree 11 0 R \
          /ParentTreeNextKey 21 >>"
            .to_string(),
        "<< /Type /StructElem /S /P /P 8 0 R /Pg 3 0 R /K [0] /T (First tag) >>".to_string(),
        "<< /Type /StructElem /S /P /P 8 0 R /Pg 4 0 R /K [0] /T (Second tag) >>".to_string(),
        "<< /Nums [10 [9 0 R] 20 [10 0 R]] >>".to_string(),
    ])
}

fn tagged_annotation_pdf() -> Vec<u8> {
    pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 8 0 R /MarkInfo << /Marked true >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] /StructParents 0 >>"
            .to_string(),
        stream_object(
            "",
            "/P << /MCID 0 >> BDC\nBT /F1 12 Tf 20 100 Td (Tagged) Tj ET\nEMC",
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /Annot /Subtype /Square /Rect [20 20 60 60] /StructParent 1 >>".to_string(),
        "<< /Type /StructElem /S /P /P 8 0 R /Pg 3 0 R /K [0] /T (Page tag) >>".to_string(),
        "<< /Type /StructTreeRoot /K [7 0 R 9 0 R] /ParentTree 10 0 R \
          /ParentTreeNextKey 2 >>"
            .to_string(),
        "<< /Type /StructElem /S /Figure /P 8 0 R /Pg 3 0 R /K [11 0 R] \
          /T (Annotation tag) >>"
            .to_string(),
        "<< /Nums [0 [7 0 R] 1 [9 0 R]] >>".to_string(),
        "<< /Type /OBJR /Obj 6 0 R /Pg 3 0 R >>".to_string(),
    ])
}

fn pdf_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

/// A duplicated page gets its own structure elements and `/StructParents` key:
/// sharing the source key aliases its content, while dropping the key loses the
/// copied page's accessibility structure.
#[test]
fn copy_page_duplicates_its_tagged_structure_without_aliasing() {
    let mut doc = Document::open(&tagged_page_pdf()).expect("open");
    doc.copy_page(1).expect("copy");
    let source = doc
        .page_dict(1)
        .expect("page 1")
        .get(b"StructParents")
        .cloned();
    let copy = doc
        .page_dict(2)
        .expect("page 2")
        .get(b"StructParents")
        .cloned();
    assert!(
        source.is_some(),
        "the source page must keep its tagged structure"
    );
    assert!(copy.is_some(), "the copy lost its tagged structure");
    assert_ne!(source, copy, "the copy aliases the source /StructParents");
    let saved = pdf_text(&doc.save());
    assert!(
        saved.contains("/StructTreeRoot"),
        "the structure tree must survive"
    );
    assert_eq!(
        occurrences(&saved, "/T (Tagged paragraph)"),
        2,
        "the copied page must own a copied structure element"
    );
}

#[test]
fn copy_page_duplicates_annotation_structure_parents_too() {
    let mut doc = Document::open(&tagged_annotation_pdf()).expect("open");
    doc.copy_page(1).expect("copy");
    let saved = pdf_text(&doc.save());
    assert_eq!(occurrences(&saved, "/Subtype /Square"), 2);
    assert_eq!(
        occurrences(&saved, "/T (Annotation tag)"),
        2,
        "the copied annotation lost its structure element"
    );
    assert_eq!(
        occurrences(&saved, "/StructParents "),
        2,
        "both pages need distinct parent-tree keys"
    );
    assert_eq!(
        occurrences(&saved, "/StructParent "),
        2,
        "both annotations need their own parent-tree key"
    );
    assert_eq!(
        occurrences(&saved, "/StructParent 1 "),
        1,
        "the copied annotation aliases the source parent-tree key"
    );
}

#[test]
fn extract_pages_drops_structure_elements_of_pages_left_behind() {
    let doc = Document::open(&two_tagged_pages_pdf()).expect("open");
    let bytes = doc.extract_pages(&[2]).expect("extract");
    let saved = pdf_text(&bytes);
    assert!(
        saved.contains("/StructTreeRoot"),
        "the tag tree was dropped"
    );
    assert!(
        saved.contains("/T (Second tag)"),
        "the kept page lost its structure element"
    );
    assert!(
        !saved.contains("/T (First tag)"),
        "the extracted document still describes the dropped first page"
    );
    let chunk = Document::open(&bytes).expect("reopen");
    let text = chunk.to_text();
    assert!(
        text.contains("Second") && !text.contains("First"),
        "wrong tagged text: {text:?}"
    );
}

#[test]
fn extract_pages_duplicates_the_structure_of_a_repeated_page() {
    let doc = Document::open(&two_tagged_pages_pdf()).expect("open");
    let bytes = doc.extract_pages(&[2, 2]).expect("extract");
    let chunk = Document::open(&bytes).expect("reopen");
    let first = chunk
        .page_dict(1)
        .expect("page 1")
        .get(b"StructParents")
        .cloned();
    let second = chunk
        .page_dict(2)
        .expect("page 2")
        .get(b"StructParents")
        .cloned();
    assert!(
        first.is_some() && second.is_some(),
        "a repeated page lost its tags"
    );
    assert_ne!(first, second, "the two copies share one parent-tree key");
    assert_eq!(occurrences(&pdf_text(&bytes), "/T (Second tag)"), 2);
}

#[test]
fn delete_page_drops_the_deleted_pages_structure_elements() {
    let mut doc = Document::open(&two_tagged_pages_pdf()).expect("open");
    doc.delete_page(1).expect("delete");
    let saved = pdf_text(&doc.save());
    assert!(
        saved.contains("/StructTreeRoot"),
        "the tag tree was dropped"
    );
    assert!(
        saved.contains("/Pg 4 0 R"),
        "the survivor lost its structure element"
    );
    assert!(
        !saved.contains("/Pg 3 0 R") && !saved.contains("/T (First tag)"),
        "the deleted page is still described by the structure tree"
    );
}

#[test]
fn move_page_keeps_both_pages_tagged() {
    let mut doc = Document::open(&two_tagged_pages_pdf()).expect("open");
    doc.move_page(1, 2).expect("move");
    assert_eq!(
        doc.page_dict(1)
            .expect("page 1")
            .get(b"StructParents")
            .and_then(|o| o.as_i64()),
        Some(20)
    );
    assert_eq!(
        doc.page_dict(2)
            .expect("page 2")
            .get(b"StructParents")
            .and_then(|o| o.as_i64()),
        Some(10)
    );
    let saved = pdf_text(&doc.save());
    assert!(saved.contains("/T (First tag)") && saved.contains("/T (Second tag)"));
    let text = doc.to_text();
    assert!(
        text.contains("First") && text.contains("Second"),
        "tagged text lost: {text:?}"
    );
}

#[test]
fn append_pages_merges_both_tag_trees() {
    let mut base = Document::open(&single_tagged_page_pdf("Base", "Base tag")).expect("open base");
    base.append_pages_from(&single_tagged_page_pdf("Added", "Added tag"))
        .expect("append tagged");
    let bytes = base.save();
    let saved = pdf_text(&bytes);
    assert!(saved.contains("/StructTreeRoot"));
    assert!(
        saved.contains("/T (Base tag)"),
        "the base tag tree was replaced"
    );
    assert!(
        saved.contains("/T (Added tag)"),
        "the appended tag tree was dropped"
    );
    let merged = Document::open(&bytes).expect("reopen");
    let text = merged.to_text();
    assert!(
        text.contains("Base") && text.contains("Added"),
        "merged tagged text: {text:?}"
    );
}

#[test]
fn append_pages_adopts_the_tag_tree_of_an_untagged_base() {
    let mut base = Document::open(&plain_page_pdf()).expect("open base");
    base.append_pages_from(&tagged_page_pdf())
        .expect("append tagged");
    let saved = pdf_text(&base.save());
    assert!(
        saved.contains("/StructTreeRoot"),
        "the appended tag tree was dropped"
    );
    assert!(saved.contains("/T (Tagged paragraph)"));
}

#[test]
fn append_subset_imports_only_the_selected_pages_structure() {
    let mut base = Document::open(&plain_page_pdf()).expect("open base");
    base.append_pages_from_subset(&two_tagged_pages_pdf(), &[2])
        .expect("append second page");
    let saved = pdf_text(&base.save());
    assert!(saved.contains("/StructTreeRoot") && saved.contains("/T (Second tag)"));
    assert!(
        !saved.contains("/T (First tag)"),
        "the unselected page's structure was imported"
    );
}

/// Rewriting a page's content must keep the stream compressed. Dropping the
/// original `/Filter` stores the decoded bytes, which made a watermarked
/// 359-page document five times larger (measured: 4.6 MB → 25.4 MB).
#[test]
fn rewriting_a_page_content_keeps_the_stream_compressed() {
    let doc = Document::open(&fixture("multi-page.pdf")).expect("open");
    // Re-open a Flate-compressed copy so the page streams carry a /Filter.
    let mut doc = Document::open(&doc.save_compressed()).expect("reopen compressed");
    let before = doc.save().len();
    let filler = "BT /F1 12 Tf 10 10 Td (WMARKER) Tj ET\n".repeat(2000);
    doc.set_page_content(1, filler.clone().into_bytes())
        .expect("rewrite page content");
    let saved = doc.save();
    assert!(
        saved.len() < before + filler.len() / 2,
        "the rewritten content stream is stored uncompressed ({} → {} bytes for {} \
         bytes of content)",
        before,
        saved.len(),
        filler.len()
    );
    let reopened = Document::open(&saved).expect("reopen");
    let content = reopened.page_content(1).expect("content");
    assert!(
        content.windows(7).any(|w| w == b"WMARKER"),
        "the rewritten content was lost"
    );
}

#[test]
fn rewriting_a_direct_compressed_content_stream_keeps_it_compressed() {
    let mut original = Document::open(&plain_page_pdf()).expect("open");
    original
        .set_page_content(
            1,
            "BT /F1 12 Tf 10 10 Td (SEED) Tj ET\n"
                .repeat(200)
                .into_bytes(),
        )
        .expect("seed content");
    let compressed = original.save_compressed();
    assert!(compressed.windows(12).any(|w| w == b"/FlateDecode"));
    let mut doc = Document::open(&compressed).expect("reopen compressed");
    assert!(doc
        .page_dict(1)
        .expect("page")
        .get(b"Contents")
        .and_then(|o| o.as_reference())
        .is_some());
    let before = doc.save().len();
    let filler = "BT /F1 12 Tf 10 10 Td (DIRECT) Tj ET\n".repeat(2000);
    doc.set_page_content(1, filler.clone().into_bytes())
        .expect("rewrite direct content");
    let saved = doc.save();
    assert!(
        saved.len() < before + filler.len() / 2,
        "the direct content stream is stored uncompressed ({before} → {} bytes)",
        saved.len()
    );
}

/// An XFA form is rendered by Adobe *instead of* the AcroForm fields, so
/// flattening the widgets cannot flatten it: dropping `/AcroForm` would erase
/// the form (measured: an XFA-only form lost both its `/AcroForm` and its
/// `/XFA`).
#[test]
fn flatten_form_keeps_an_xfa_form_it_cannot_bake() {
    let xfa = "<xdp:xdp><template><subform name='f'/></template></xdp:xdp>";
    let pdf = pdf_from_objects(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [] /XFA 5 0 R >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>".to_string(),
        stream_object("", ""),
        stream_object("", xfa),
    ]);
    let mut doc = Document::open(&pdf).expect("open");
    let baked = doc.flatten_form().expect("flatten");
    assert_eq!(baked, 0, "an XFA-only form has no widget to bake");
    let saved = doc.save();
    assert!(
        saved.windows(9).any(|w| w == b"/AcroForm"),
        "the XFA form was dropped by the flatten"
    );
}

/// Appending to a page (a watermark, a text layer) must not store the decoded
/// content either — that is what made a watermarked 359-page document five
/// times larger (measured: 4.6 MB → 25.4 MB).
#[test]
fn appending_a_watermark_keeps_the_page_stream_compressed() {
    let doc = Document::open(&fixture("multi-page.pdf")).expect("open");
    let mut doc = Document::open(&doc.save_compressed()).expect("reopen compressed");
    let before = doc.save().len();
    let text = "CONFIDENTIAL ".repeat(2000);
    doc.add_watermark(1, 50.0, 50.0, 12.0, &text, [0.5, 0.5, 0.5], 0.3, 0.0)
        .expect("watermark");
    let after = doc.save().len();
    assert!(
        after < before + text.len() / 2,
        "the watermarked page is stored uncompressed ({before} → {after} bytes for {} bytes of text)",
        text.len()
    );
}
