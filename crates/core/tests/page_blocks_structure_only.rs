//! `page_blocks` is the **structure-only** entry point of the reconstruction
//! pipeline: the editor calls it once per page to group paragraphs, headings,
//! lists and tables, and it passes no resource table because nothing it
//! produces is retained.
//!
//! That contract used to be violated in the image branch: with no resource
//! table the code still decoded every image of the page to RGBA, re-encoded it
//! to PNG, hashed it and cloned it into the image cache — then dropped all of
//! it. On a 14-page deck that made grouping a page cost seconds (page 4:
//! 151 s in a debug build), i.e. the entire cost of the editor's per-page
//! hydration.
//!
//! These tests pin the structure-only contract: the image block survives with
//! its exact placement, its resource key is the cheap XObject-name key, and the
//! full path (`reconstruct_model`) still interns the real bytes.

use gigapdf_core::content::ElementKind;
use gigapdf_core::model::BlockKind;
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

/// The engine's content key (FNV-1a 64) — reproduced here so the test pins the
/// value the structure-only path must produce.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A page with one text run and one placed image.
fn deck_with_image() -> Document {
    let mut doc = Document::open(&fixture("simple.pdf")).expect("open fixture");
    let black = [0.0, 0.0, 0.0];
    doc.add_text_standard(1, 72.0, 700.0, 12.0, "ALPHA", "Helvetica", black, 1.0, 0.0)
        .unwrap();
    doc.add_image(1, TINY_PNG, 72.0, 400.0, 40.0, 40.0, 1.0)
        .unwrap();
    doc
}

fn image_block(doc: &Document) -> (u64, gigapdf_core::model::Rect) {
    let blocks = doc.page_blocks(1);
    let block = blocks
        .iter()
        .find(|b| matches!(b.kind, BlockKind::Image(_)))
        .expect("an image block is reconstructed");
    let resource = match &block.kind {
        BlockKind::Image(reference) => reference.resource,
        _ => unreachable!("filtered above"),
    };
    (
        resource,
        block.frame.expect("the image block keeps its frame"),
    )
}

#[test]
fn page_blocks_keeps_the_image_block_at_its_placement() {
    let doc = deck_with_image();
    let (_, frame) = image_block(&doc);

    // 40×40 pt placed at (72, 400) in PDF user space; the reconstructed frame is
    // top-down, so only the size and the horizontal position are asserted here.
    assert!((frame.w - 40.0).abs() < 0.5, "width kept: {frame:?}");
    assert!((frame.h - 40.0).abs() < 0.5, "height kept: {frame:?}");
    assert!((frame.x - 72.0).abs() < 0.5, "x kept: {frame:?}");
}

#[test]
fn page_blocks_keys_the_image_by_its_xobject_name() {
    let doc = deck_with_image();
    let elements = doc.page_elements(1).expect("page elements");
    let image = elements
        .iter()
        .find(|element| element.kind == ElementKind::Image)
        .expect("an image element");

    let (resource, _) = image_block(&doc);
    assert_eq!(
        resource,
        fnv1a(image.label.as_bytes()),
        "the structure-only path must key the image by its XObject name instead of \
         decoding it to pixels"
    );
}

#[test]
fn page_blocks_is_deterministic() {
    let doc = deck_with_image();
    let first = image_block(&doc);
    let second = image_block(&doc);

    assert_eq!(first.0, second.0, "same resource key on every call");
    assert_eq!(first.1, second.1, "same placement on every call");
}

#[test]
fn the_full_model_still_interns_the_real_image_bytes() {
    let doc = deck_with_image();
    let model = doc.reconstruct_model();

    assert!(
        !model.resources.images.is_empty(),
        "reconstruct_model keeps the real image bytes"
    );
    let total: usize = model
        .resources
        .images
        .values()
        .map(|image| image.bytes.len())
        .sum();
    assert!(total > 0, "the interned image is not empty");
}

#[test]
fn a_page_without_images_is_unaffected() {
    let doc = Document::open(&fixture("simple-text.pdf")).expect("open fixture");
    let blocks = doc.page_blocks(1);

    assert!(!blocks.is_empty(), "text still reconstructs");
    assert!(
        !blocks
            .iter()
            .any(|block| matches!(block.kind, BlockKind::Image(_))),
        "no image block appears out of nowhere"
    );
}
