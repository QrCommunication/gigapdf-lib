//! Render an HTML file with the engine's HTML → PDF layout — the probe for
//! layout hypotheses (page breaks, absolute boxes, geometry).
//!
//!   cargo run -p gigapdf-core --example html2pdf -- <in.html> <out.pdf> [w] [h] [margin]

use gigapdf_core::html::{render_with, RenderOptions};
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args
        .next()
        .expect("usage: html2pdf <in.html> <out.pdf> [w] [h] [margin]");
    let output = args.next().expect("output path");
    let w: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(595.2756);
    let h: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(841.8898);
    let margin: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(36.0);

    let html = std::fs::read_to_string(&input).expect("read input");
    let mut opts = RenderOptions::new(w, h);
    opts.margins = gigapdf_core::html::Margins::uniform(margin);
    let started = Instant::now();
    let pdf = render_with(&html, &[], &opts);
    std::fs::write(&output, &pdf).expect("write output");
    println!(
        "{} -> {} ({} bytes, {:?})",
        input,
        output,
        pdf.len(),
        started.elapsed()
    );
}
