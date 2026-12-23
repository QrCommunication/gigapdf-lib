//! Dev probe: prove a linearized file is the same document — page for page,
//! pixel for pixel, word for word.
//!
//!   cargo run -p gigapdf-core --example linearize_verify -- <in.pdf> [out.pdf]
//!
//! Renders every page of the source and of the linearized output with the same
//! rasterizer and compares the encoded pixels, the media boxes and the extracted
//! text. Exits non-zero on the first difference.

use gigapdf_core::Document;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args.next().expect("usage: linearize_verify <in.pdf> [out.pdf]");
    let out_path = args.next();

    let bytes = std::fs::read(&input).expect("read input");
    let src = Document::open(&bytes).expect("open source");
    let pages = src.page_count() as u32;

    let started = Instant::now();
    let lin = src
        .to_linearized_strict()
        .expect("linearize (strict) must succeed");
    let elapsed = started.elapsed();
    let out = Document::open(&lin).expect("reopen linearized");

    let mut failures: Vec<String> = Vec::new();
    if out.page_count() as u32 != pages {
        failures.push(format!(
            "page count {} != {}",
            out.page_count(),
            pages
        ));
    }

    let src_text = src.to_text();
    let out_text = out.to_text();
    if src_text != out_text {
        failures.push(format!(
            "text differs ({} words -> {} words)",
            src_text.split_whitespace().count(),
            out_text.split_whitespace().count()
        ));
    }

    for page in 1..=pages.min(out.page_count() as u32) {
        let sm = src.page_media_box(page).ok();
        let om = out.page_media_box(page).ok();
        if sm != om {
            failures.push(format!("page {page}: media box {sm:?} != {om:?}"));
        }
        let sp = src.render_page(page, 1.0).expect("render source page");
        let op = out.render_page(page, 1.0).expect("render output page");
        if sp != op {
            failures.push(format!(
                "page {page}: rendered pixels differ ({} vs {} bytes)",
                sp.len(),
                op.len()
            ));
        }
    }

    println!(
        "{input}: {pages} pages, {} -> {} bytes, linearized in {elapsed:?}",
        bytes.len(),
        lin.len()
    );
    println!(
        "  text: {} words (identical: {})",
        src_text.split_whitespace().count(),
        src_text == out_text
    );
    if failures.is_empty() {
        println!("  IDENTICAL: page count, media boxes, rendered pixels and text all match");
    } else {
        for f in &failures {
            println!("  FAIL {f}");
        }
        std::process::exit(1);
    }

    if let Some(p) = out_path {
        std::fs::write(&p, &lin).expect("write output");
        println!("  wrote {p}");
    }
}
