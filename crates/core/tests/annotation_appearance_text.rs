//! An annotation's appearance stream is painted by every viewer, so it belongs to
//! the page's visible content. A filled AcroForm field keeps its value nowhere
//! else — the value is drawn by the widget's `/AP /N` form — and the extraction
//! used to stop at the page content stream, so a filled form exported with every
//! field blank.

use gigapdf_core::Document;

/// One-page PDF with an optional annotation appended. `annot` is the annotation
/// dictionary body (object 6); when `appearance` is `Some`, object 7 is the
/// `/AP /N` form it points at.
/// A form XObject object body: `inner` is the dictionary's entries (without
/// `/Length` and the closing `>>`), `body` the content stream.
fn form_object(inner: &str, body: &str) -> String {
    format!(
        "<< {inner} /Length {} >>\nstream\n{body}\nendstream",
        body.len()
    )
}

fn pdf_with_annot(annot: &str, appearance: Option<&str>, extra: &[&str]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\nBT /F1 12 Tf 100 700 Td (PageBody) Tj ET\nendstream",
            "BT /F1 12 Tf 100 700 Td (PageBody) Tj ET".len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        annot.to_string(),
    ];
    if let Some(object) = appearance {
        objects.push(object.to_string());
    }
    for body in extra {
        objects.push((*body).to_string());
    }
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

const FORM_INNER: &str = "/Type /XObject /Subtype /Form /BBox [0 0 200 40] \
     /Resources << /Font << /F1 5 0 R >> >>";
const FORM_BODY: &str = "BT /F1 10 Tf 0 10 Td (FieldValue) Tj ET";

#[test]
fn widget_appearance_text_is_extracted_at_its_rect() {
    let pdf = pdf_with_annot(
        "<< /Type /Annot /Subtype /Widget /Rect [100 100 300 140] /F 4 \
         /AP << /N 7 0 R >> >>",
        Some(&form_object(FORM_INNER, FORM_BODY)),
        &[],
    );
    let doc = Document::open(&pdf).expect("opens");
    let elements = doc.page_text_elements(0);
    let value = elements
        .iter()
        .find(|e| e.text.contains("FieldValue"))
        .unwrap_or_else(|| {
            panic!(
                "annotation appearance text missing, got {:?}",
                elements.iter().map(|e| e.text.as_str()).collect::<Vec<_>>()
            )
        });
    assert!(
        value.from_annotation,
        "a run drawn by an annotation appearance must be flagged, so a host that \
         overlays form fields can skip it instead of painting the value twice"
    );
    let body = elements
        .iter()
        .find(|e| e.text.contains("PageBody"))
        .expect("page content run");
    assert!(
        !body.from_annotation,
        "page content is not an annotation run"
    );
    // The form's BBox is fitted into the annotation's /Rect: the run drawn at
    // form-space (0, 10) lands at page-space x 100, with its baseline at y 110
    // (the reported `y` is the run box bottom, a couple of points lower).
    assert!(
        (value.x - 100.0).abs() < 1.0 && value.y > 100.0 && value.y < 140.0,
        "placed at ({}, {}), expected x 100 and y inside the /Rect [100, 140]",
        value.x,
        value.y
    );
}

#[test]
fn hidden_annotation_appearance_is_not_extracted() {
    // `/F 2` is the Hidden flag: no viewer paints it, so it must not become
    // page content either.
    let pdf = pdf_with_annot(
        "<< /Type /Annot /Subtype /Widget /Rect [100 100 300 140] /F 2 \
         /AP << /N 7 0 R >> >>",
        Some(&form_object(FORM_INNER, FORM_BODY)),
        &[],
    );
    let doc = Document::open(&pdf).expect("opens");
    let elements = doc.page_text_elements(0);
    let texts: Vec<&str> = elements.iter().map(|e| e.text.as_str()).collect();
    assert!(
        !texts.iter().any(|t| t.contains("FieldValue")),
        "hidden annotation leaked into the page content: {texts:?}"
    );
}

#[test]
fn appearance_state_selects_the_drawn_variant() {
    // A checkbox-style `/AP /N` dictionary: only the `/AS` state is painted.
    let pdf = pdf_with_annot(
        "<< /Type /Annot /Subtype /Widget /Rect [100 100 300 140] /F 4 /AS /On \
         /AP << /N << /Off 8 0 R /On 7 0 R >> >> >>",
        Some(&form_object(FORM_INNER, FORM_BODY)),
        // Object 8 — the unselected `/Off` state, which must stay unpainted.
        &[&form_object(
            FORM_INNER,
            "BT /F1 10 Tf 0 10 Td (OffState) Tj ET",
        )],
    );
    let doc = Document::open(&pdf).expect("opens");
    let texts: Vec<String> = doc
        .page_text_elements(0)
        .into_iter()
        .map(|e| e.text)
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("FieldValue")),
        "the /AS state was not the one extracted: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("OffState")),
        "an unselected appearance state leaked into the page content: {texts:?}"
    );
}
