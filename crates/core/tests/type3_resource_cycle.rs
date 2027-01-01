use gigapdf_core::Document;

fn cyclic_type3_pdf() -> Vec<u8> {
    let page = "BT /A 10 Tf 50 50 Td (A) Tj ET";
    let glyph_a = "1000 0 d0 BT /B 10 Tf 0 0 Td (A) Tj ET";
    let glyph_b = "1000 0 d0 BT /A 10 Tf 0 0 Td (A) Tj ET";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Font << /A 4 0 R >> >> /Contents 10 0 R >>".to_string(),
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs 6 0 R /Encoding << /Type /Encoding /Differences [65 /a] >> /FirstChar 65 /LastChar 65 /Widths [1000] /Resources << /Font << /B 5 0 R >> >> >>".to_string(),
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs 7 0 R /Encoding << /Type /Encoding /Differences [65 /a] >> /FirstChar 65 /LastChar 65 /Widths [1000] /Resources << /Font << /A 4 0 R >> >> >>".to_string(),
        "<< /a 8 0 R >>".to_string(),
        "<< /a 9 0 R >>".to_string(),
        format!("<< /Length {} >> stream\n{glyph_a}\nendstream", glyph_a.len()),
        format!("<< /Length {} >> stream\n{glyph_b}\nendstream", glyph_b.len()),
        format!("<< /Length {} >> stream\n{page}\nendstream", page.len()),
    ];
    let mut pdf = "%PDF-1.7\n".to_string();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
    }
    let xref = pdf.len();
    pdf.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for offset in offsets {
        pdf.push_str(&format!("{offset:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    pdf.into_bytes()
}

#[test]
fn cyclic_type3_resources_terminate_without_stack_overflow() {
    let document = Document::open(&cyclic_type3_pdf()).expect("open cyclic Type 3 fixture");
    document
        .render_page(1, 1.0)
        .expect("cyclic resources must be bounded");
}
