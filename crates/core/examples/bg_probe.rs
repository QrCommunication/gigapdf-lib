//! Dev probe: write a page's full render and its text-free background render as
//! PNGs, so the "the background really carries no text" claim can be measured
//! (pixel diff + annotation rectangles) instead of read off the code.
//!
//!   cargo run -p gigapdf-core --example bg_probe -- file.pdf page scale out_dir

use gigapdf_core::Document;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .expect("usage: bg_probe <pdf> <page> <scale> <out_dir>");
    let page: u32 = args.next().expect("page").parse().expect("page number");
    let scale: f64 = args.next().expect("scale").parse().expect("scale");
    let out = args.next().expect("out dir");
    let bytes = std::fs::read(&path).expect("read pdf");
    let doc = Document::open(&bytes).expect("open pdf");

    let full = doc.render_page(page, scale).expect("render full");
    let bg = doc
        .render_page_no_text(page, scale)
        .expect("render no text");
    std::fs::write(format!("{out}/full.png"), &full).expect("write full");
    std::fs::write(format!("{out}/bg.png"), &bg).expect("write bg");

    let (w, h, px_bg) = doc.render_page_no_text_rgba(page, scale).expect("rgba");
    println!(
        "page {page} scale {scale} canvas {w}x{h} bg_png={}B full_png={}B",
        bg.len(),
        full.len()
    );
    println!(
        "background non-white pixels: {}",
        px_bg
            .chunks_exact(4)
            .filter(|p| p[0] < 250 || p[1] < 250 || p[2] < 250)
            .count()
    );

    match doc.page_annotations(page) {
        Ok(annots) => {
            println!("annotations: {}", annots.len());
            for a in annots {
                println!(
                    "  #{} subtype={} rect=[{:.2} {:.2} {:.2} {:.2}] contents={:?}",
                    a.index,
                    a.subtype,
                    a.rect[0],
                    a.rect[1],
                    a.rect[2],
                    a.rect[3],
                    a.contents.chars().take(40).collect::<String>()
                );
            }
        }
        Err(e) => println!("annotations: error {e:?}"),
    }
}
