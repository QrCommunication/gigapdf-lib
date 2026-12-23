//! Dev probe: linearize a PDF and report what happened.
//!
//!   cargo run -p gigapdf-core --example linearize_probe -- <in.pdf> [out.pdf]
//!
//! Prints the panic (message + location) when the writer traps, so a failing
//! document can be diagnosed without the WASM `unreachable` black box.

use gigapdf_core::Document;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args.next().expect("usage: linearize_probe <in.pdf> [out.pdf]");
    let out_path = args.next();

    let bytes = std::fs::read(&input).expect("read input");
    let doc = Document::open(&bytes).expect("open pdf");
    println!("pages: {}", doc.page_count());

    let started = Instant::now();
    let lin = doc.to_linearized();
    println!(
        "linearized: {} bytes in {:?}",
        lin.len(),
        started.elapsed()
    );

    if let Some(p) = out_path {
        std::fs::write(&p, &lin).expect("write output");
        println!("wrote {p}");
    }
}
