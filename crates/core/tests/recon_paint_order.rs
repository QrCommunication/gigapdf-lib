//! Paint-order preservation seam: reconstruction stamps every block with its
//! content-stream paint index (`Block::paint_order`) WITHOUT disturbing the
//! reading order of `page.blocks` (the Office/editing contract), so the
//! positioned HTML export can re-emit a page in true paint order — fixing the
//! pitch-deck failure where a full-bleed image painted between two text layers
//! was forced behind everything, resurrecting the occluded "old" text as a
//! visible duplicate.

use gigapdf_core::model::{Block, BlockKind, Inline};
use gigapdf_core::Document;

/// A 1×1 RGB PNG (red) — the smallest raster the engine embeds as an XObject.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0xc9, 0xfe, 0x92, 0xef, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];

fn fixture(name: &str) -> Vec<u8> {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("../../fixtures");
    path.push(name);
    std::fs::read(&path).unwrap_or_else(|_| panic!("missing fixture {}", path.display()))
}

/// Collect a block's visible run text (paragraphs/headings; tables/lists are
/// not needed by this fixture).
fn block_text(block: &Block) -> String {
    let mut out = String::new();
    let runs: &[Inline] = match &block.kind {
        BlockKind::Paragraph(p) => &p.runs,
        BlockKind::Heading(h) => &h.para.runs,
        _ => return out,
    };
    for inline in runs {
        if let Inline::Run(r) = inline {
            out.push_str(&r.text);
        }
    }
    out
}

/// Paint order on the synthetic page: ALPHA (top), then a mid-page IMAGE,
/// then OMEGA (placed ABOVE alpha). Reading order is therefore
/// OMEGA, ALPHA, image — deliberately NOT the paint order, so the test proves
/// the keys carry information the reading order does not.
fn paint_deck() -> Document {
    let mut doc = Document::open(&fixture("simple.pdf")).expect("open fixture");
    let black = [0.0, 0.0, 0.0];
    doc.add_text_standard(1, 72.0, 700.0, 12.0, "ALPHA", "Helvetica", black, 1.0, 0.0)
        .unwrap();
    doc.add_image(1, TINY_PNG, 72.0, 400.0, 40.0, 40.0, 1.0)
        .unwrap();
    doc.add_text_standard(1, 72.0, 760.0, 12.0, "OMEGA", "Helvetica", black, 1.0, 0.0)
        .unwrap();
    doc
}

#[test]
fn reconstruction_stamps_paint_order_without_reordering_reading() {
    let doc = paint_deck();
    let blocks = doc.page_blocks(1);
    assert!(!blocks.is_empty(), "page reconstructs blocks");

    let find_text = |needle: &str| {
        blocks
            .iter()
            .find(|b| block_text(b).contains(needle))
            .unwrap_or_else(|| panic!("{needle} block present"))
    };
    let alpha = find_text("ALPHA");
    let omega = find_text("OMEGA");
    let image = blocks
        .iter()
        .find(|b| matches!(b.kind, BlockKind::Image(_)))
        .expect("image block present");

    // Every reconstructed block carries a paint key (the web exporter's
    // paint-order path only engages when ALL framed blocks are keyed).
    assert!(
        blocks.iter().all(|b| b.paint_order.is_some()),
        "all blocks keyed: {:?}",
        blocks.iter().map(|b| b.paint_order).collect::<Vec<_>>()
    );

    // The keys reconstruct the TRUE paint sequence: ALPHA < image < OMEGA.
    let (a, i, o) = (
        alpha.paint_order.expect("alpha keyed"),
        image.paint_order.expect("image keyed"),
        omega.paint_order.expect("omega keyed"),
    );
    assert!(a < i && i < o, "paint keys: alpha={a} image={i} omega={o}");

    // …while `page.blocks` stays in READING order (geometric, top→bottom):
    // OMEGA sits higher on the page than ALPHA, so it reads first — the paint
    // keys must NOT have reordered the block list.
    let pos = |b: &Block| blocks.iter().position(|x| x.id == b.id).unwrap();
    assert!(
        pos(omega) < pos(alpha),
        "reading order untouched (omega at {} before alpha at {})",
        pos(omega),
        pos(alpha)
    );

    // And `source_index` is untouched: text runs keep their editing ordinals.
    let sourced = |b: &Block| match &b.kind {
        BlockKind::Paragraph(p) => p.runs.iter().any(|r| match r {
            Inline::Run(run) => run.source_index.is_some(),
            _ => false,
        }),
        BlockKind::Heading(h) => h.para.runs.iter().any(|r| match r {
            Inline::Run(run) => run.source_index.is_some(),
            _ => false,
        }),
        _ => false,
    };
    assert!(sourced(alpha), "alpha runs keep source_index");
    assert!(sourced(omega), "omega runs keep source_index");
}

#[test]
fn positioned_html_export_reemits_page_in_paint_order() {
    let doc = paint_deck();
    let model = doc.reconstruct_model();
    let html = gigapdf_core::convert::web::html_from_model(&model);
    let alpha = html.find("ALPHA").expect("ALPHA emitted");
    let image = html.find("<img").expect("image emitted");
    let omega = html.find("OMEGA").expect("OMEGA emitted");
    assert!(
        alpha < image && image < omega,
        "HTML emission follows the paint keys (alpha={alpha} image={image} omega={omega})"
    );
}

#[test]
fn text_on_opposite_sides_of_an_image_gets_distinct_paint_layers() {
    let mut doc = Document::open(&fixture("simple.pdf")).expect("open fixture");
    let black = [0.0, 0.0, 0.0];
    doc.add_text_standard(1, 72.0, 700.0, 12.0, "BEFORE", "Helvetica", black, 1.0, 0.0)
        .unwrap();
    doc.add_image(1, TINY_PNG, 72.0, 400.0, 40.0, 40.0, 1.0)
        .unwrap();
    doc.add_text_standard(1, 125.0, 700.0, 12.0, "AFTER", "Helvetica", black, 1.0, 0.0)
        .unwrap();

    let blocks = doc.page_blocks(1);
    let before = blocks
        .iter()
        .find(|b| block_text(b).contains("BEFORE"))
        .unwrap();
    let image = blocks
        .iter()
        .find(|b| matches!(b.kind, BlockKind::Image(_)))
        .unwrap();
    let after = blocks
        .iter()
        .find(|b| block_text(b).contains("AFTER"))
        .unwrap();
    let before_key = before.paint_order.unwrap();
    let image_key = image.paint_order.unwrap();
    let after_key = after.paint_order.unwrap();
    assert!(
        before_key < image_key && image_key < after_key,
        "before={before_key} image={image_key} after={after_key}"
    );
}

#[test]
fn later_opaque_image_drops_only_the_text_it_completely_occludes() {
    let mut doc = Document::open(&fixture("simple.pdf")).expect("open fixture");
    let (width, height, _) = doc.page_info(1).expect("page dimensions");
    let black = [0.0, 0.0, 0.0];
    doc.add_text_standard(
        1,
        72.0,
        700.0,
        12.0,
        "OLD LAYER",
        "Helvetica",
        black,
        1.0,
        0.0,
    )
    .unwrap();
    doc.add_image(1, TINY_PNG, 0.0, 0.0, width, height, 1.0)
        .unwrap();
    doc.add_text_standard(
        1,
        72.0,
        700.0,
        12.0,
        "FINAL LAYER",
        "Helvetica",
        black,
        1.0,
        0.0,
    )
    .unwrap();

    let model = doc.reconstruct_model();
    let text = model
        .sections
        .iter()
        .flat_map(|section| section.pages.iter())
        .flat_map(|page| page.blocks.iter())
        .map(block_text)
        .collect::<String>();
    assert!(!text.contains("OLD LAYER"), "occluded text: {text}");
    assert!(
        text.contains("FINAL LAYER"),
        "final text must survive: {text}"
    );
}
