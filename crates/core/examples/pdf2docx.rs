//! Convert a PDF to DOCX with the engine — the iteration tool for the
//! fixed-layout exporter (no WASM round-trip needed).
//!
//!   cargo run -p gigapdf-core --example pdf2docx -- <in.pdf> <out.docx> [fixed|flow] [scale] [logical]
//!
//! `fixed` (default) uses [`Document::to_docx_fixed`], `flow` the historical
//! [`Document::to_docx`], so both can be scored with the same bench.

use gigapdf_core::Document;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args.next().expect("usage: pdf2docx <in.pdf> <out.docx> [fixed|flow] [scale]");
    let output = args.next().expect("output path");
    let mode = args.next().unwrap_or_else(|| "fixed".to_string());
    // Remaining arguments: a number is the background scale, `logical` switches
    // right-to-left fragments to logical order.
    let mut scale: Option<f64> = None;
    let mut rtl_logical = false;
    for arg in args {
        if arg == "logical" {
            rtl_logical = true;
        } else if let Ok(value) = arg.parse::<f64>() {
            scale = Some(value);
        }
    }

    let bytes = std::fs::read(&input).expect("read input");
    let doc = Document::open(&bytes).expect("open pdf");
    let started = Instant::now();
    let docx = match mode.as_str() {
        "flow" => doc.to_docx(),
        _ => {
            let mut options = gigapdf_core::convert::export_fixed::FixedLayoutOptions::default();
            if let Some(scale) = scale {
                options.background_scale = scale;
            }
            if rtl_logical {
                options.rtl_text_order =
                    gigapdf_core::convert::export_fixed::RtlTextOrder::Logical;
            }
            doc.to_docx_fixed_with_options(&options)
        }
    };
    std::fs::write(&output, &docx).expect("write output");
    println!(
        "{mode}: {} pages -> {} ({} bytes) in {:.2}s",
        doc.page_count(),
        output,
        docx.len(),
        started.elapsed().as_secs_f64()
    );
}
