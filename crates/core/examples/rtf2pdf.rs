//! RTF → PDF with the engine — the iteration tool for the RTF importer.
//!
//!   cargo run -p gigapdf-core --example rtf2pdf -- <in.rtf> <out.pdf> [html-out.html]
//!
//! The optional third argument dumps the intermediate HTML the RTF parser
//! produces, so a lost word can be attributed to the parser (missing from the
//! HTML) or to the HTML layout engine (present in the HTML, absent from the
//! PDF).

use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args
        .next()
        .expect("usage: rtf2pdf <in.rtf> <out.pdf> [html-out]");
    let output = args.next().expect("output path");
    let html_out = args.next();

    // The host decodes an RTF file as UTF-8 before handing it over (the SDK's
    // `rtfToPdf` takes a `string`), so a `\binN` binary payload reaches the
    // engine with its bytes replaced — model that here.
    let raw = std::fs::read(&input).expect("read rtf");
    let rtf = String::from_utf8_lossy(&raw).into_owned();
    let started = Instant::now();
    let pdf = gigapdf_core::convert::reverse::rtf_to_pdf(&rtf);
    let elapsed = started.elapsed();
    std::fs::write(&output, &pdf).expect("write pdf");

    if let Some(path) = html_out {
        let html = gigapdf_core::convert::rtf::rtf_to_html(&rtf);
        std::fs::write(path, html).expect("write html");
    }

    println!(
        "{} → {} ({} bytes, {:?})",
        input,
        output,
        pdf.len(),
        elapsed
    );
}
