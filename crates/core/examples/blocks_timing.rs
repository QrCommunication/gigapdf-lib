//! Per-page `page_blocks` timing, to size the structural-grouping cost the
//! editor pays when it hydrates one page at a time.
//!
//! Usage: cargo run --release --example blocks_timing -- <pdf>

use gigapdf_core::Document;
use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).expect("usage: blocks_timing <pdf>");
    let bytes = std::fs::read(&path).expect("read pdf");
    let doc = Document::open(&bytes).expect("open pdf");
    let pages = doc.page_count();
    let mut total: u128 = 0;
    for page in 1..=pages {
        let started = Instant::now();
        let blocks = doc.page_blocks(page as u32);
        let ms = started.elapsed().as_millis();
        total += ms;
        println!("page {page:>3}: {ms:>6} ms  {} blocks", blocks.len());
    }
    println!("total {total} ms over {pages} pages");
}
