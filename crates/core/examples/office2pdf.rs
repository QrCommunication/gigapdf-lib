//! Convert an Office container (DOCX/XLSX/PPTX/ODT/ODS/ODP/legacy OLE2) to PDF
//! with the engine — the iteration tool for the Office → PDF importer.
//!
//!   cargo run -p gigapdf-core --example office2pdf -- <in.office> <out.pdf> [tagged|raw]
//!
//! `tagged` (default) matches the SDK's `officeToPdf()`; `raw` is the un-tagged
//! styled baseline, so both can be scored with the same bench.

use gigapdf_core::convert::office_import::office_to_pdf_opts;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args
        .next()
        .expect("usage: office2pdf <in.office> <out.pdf> [tagged|raw]");
    let output = args.next().expect("output path");
    let tagged = args.next().map(|m| m != "raw").unwrap_or(true);

    let bytes = std::fs::read(&input).expect("read input");
    let started = Instant::now();
    let pdf = office_to_pdf_opts(&bytes, &[], tagged).expect("office container recognised");
    let elapsed = started.elapsed();
    std::fs::write(&output, &pdf).expect("write output");
    println!(
        "{} -> {} ({} bytes, {:?}, tagged={})",
        input,
        output,
        pdf.len(),
        elapsed,
        tagged
    );
}
