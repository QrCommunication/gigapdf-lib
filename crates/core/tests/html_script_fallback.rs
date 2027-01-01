//! Script coverage in the HTML→PDF renderer.
//!
//! A document whose declared family does not carry the script it contains must:
//!
//! 1. be **reported** by `needed_fonts` — even when it declares nothing but a
//!    generic family — so the host can supply a face that covers the script;
//! 2. be **drawn** with the face that carries the script, so no word is lost;
//! 3. never lose a glyph **silently**: a character no available face carries
//!    must be signalled in the produced PDF instead of quietly becoming `?`.
//!
//! The faces below are tiny OFL subsets of Noto Sans JP / SC / TC / KR,
//! Noto Sans Arabic and Noto Sans Hebrew (`src/font/fixtures/`), standing in
//! for what the host downloads through the two-phase contract.

use gigapdf_core::html::{needed_fonts, render, ProvidedFont};
use gigapdf_core::Document;

const JP_SUBSET: &[u8] = include_bytes!("../src/font/fixtures/notosansjp-subset.ttf");
const AR_SUBSET: &[u8] = include_bytes!("../src/font/fixtures/notosansarabic-subset.ttf");
const HEBREW_SUBSET: &[u8] = include_bytes!("../src/font/fixtures/notosanshebrew-subset.ttf");
const SC_SUBSET: &[u8] = include_bytes!("../src/font/fixtures/notosanssc-subset.ttf");
const TC_SUBSET: &[u8] = include_bytes!("../src/font/fixtures/notosanstc-subset.ttf");
const KR_SUBSET: &[u8] = include_bytes!("../src/font/fixtures/notosanskr-subset.ttf");

fn face(family: &str, ttf: &[u8]) -> ProvidedFont {
    ProvidedFont {
        family: family.to_string(),
        weight: 400,
        italic: false,
        ttf: ttf.to_vec(),
    }
}

fn text_of(pdf: &[u8]) -> String {
    Document::open(pdf).expect("rendered PDF opens").to_text()
}

/// Phase 1 must name a family that covers Japanese even when the document only
/// declares a generic family — otherwise the host has nothing to fetch and the
/// text is lost.
#[test]
fn needed_fonts_asks_for_a_japanese_face_when_only_a_generic_family_is_declared() {
    let reqs = needed_fonts(r#"<p style="font-family:sans-serif">日本語のテキストです。</p>"#);
    assert!(
        reqs.iter().any(|r| r.family == "Noto Sans JP"),
        "a Japanese face must be requested for Japanese text: {reqs:?}"
    );
}

fn assert_cjk_render(lang: &str, family: &str, subset: &[u8], text: &str, words: &[&str]) {
    let html =
        format!(r#"<p lang="{lang}" style="font-family:sans-serif;font-size:14pt">{text}</p>"#);
    let reqs = needed_fonts(&html);
    assert!(
        reqs.iter().any(|r| r.family == family),
        "phase 1 must request {family} for lang={lang}: {reqs:?}"
    );
    let pdf = render(&html, &[face(family, subset)], 612.0, 792.0, 36.0);
    let doc = Document::open(&pdf).expect("rendered PDF opens");
    let extracted = doc.to_text();
    assert!(
        !extracted.contains('?'),
        "no {family} character may fall back to `?`: {extracted:?}"
    );
    for word in words {
        assert!(
            extracted
                .split_whitespace()
                .any(|candidate| candidate == *word),
            "the complete word {word:?} must survive {family} rendering: {extracted:?}"
        );
    }
    let postscript = family.replace(' ', "");
    assert!(
        doc.page_text_elements(1)
            .iter()
            .any(|element| element.font_family == postscript),
        "the PDF runs must use the supplied {family} face"
    );
}

#[test]
fn simplified_chinese_uses_the_sc_face_and_keeps_every_word() {
    assert_cjk_render(
        "zh-CN",
        "Noto Sans SC",
        SC_SUBSET,
        "简体中文 测试 文档",
        &["简体中文", "测试", "文档"],
    );
}

#[test]
fn traditional_chinese_uses_the_tc_face_and_keeps_every_word() {
    assert_cjk_render(
        "zh-Hant",
        "Noto Sans TC",
        TC_SUBSET,
        "繁體中文 測試 文件",
        &["繁體中文", "測試", "文件"],
    );
}

#[test]
fn korean_uses_the_kr_face_and_keeps_every_word() {
    assert_cjk_render(
        "ko",
        "Noto Sans KR",
        KR_SUBSET,
        "한국어 테스트 문서",
        &["한국어", "테스트", "문서"],
    );
}

#[test]
fn needed_fonts_asks_for_an_arabic_face_for_arabic_text() {
    let reqs =
        needed_fonts(r#"<p dir="rtl" lang="ar" style="font-family:sans-serif">مرحبا بالعالم</p>"#);
    assert!(
        reqs.iter().any(|r| r.family == "Noto Sans Arabic"),
        "an Arabic face must be requested for Arabic text: {reqs:?}"
    );
}

/// The declared family covers Latin only; the host also supplied a Japanese
/// face. Both words must survive — today the whole run falls back to a base-14
/// font and every Japanese character becomes `?`.
#[test]
fn a_mixed_run_keeps_both_the_latin_and_the_cjk_words() {
    let fonts = [
        face("Latin Face", gigapdf_core::font::bundled::FALLBACK_TTF),
        face("Noto Sans JP", JP_SUBSET),
    ];
    let pdf = render(
        r#"<p style="font-family:'Latin Face';font-size:14pt">Hello 日本語のテキストです。</p>"#,
        &fonts,
        612.0,
        792.0,
        36.0,
    );
    let text = text_of(&pdf);
    assert!(
        text.contains("Hello"),
        "the Latin word must survive: {text:?}"
    );
    assert!(
        text.contains("日本語"),
        "the Japanese word must be drawn with the face that carries it: {text:?}"
    );
}

/// Nothing covers Japanese here, so the glyphs cannot be drawn — but the loss
/// must be signalled in the output, not silent.
#[test]
fn an_uncovered_glyph_is_signalled_in_the_pdf() {
    let pdf = render(
        r#"<p style="font-family:sans-serif;font-size:14pt">日本語</p>"#,
        &[],
        612.0,
        792.0,
        36.0,
    );
    let doc = Document::open(&pdf).expect("rendered PDF opens");
    let marker = doc.get_metadata("GigaPDFUncoveredGlyphs");
    assert!(
        marker
            .as_deref()
            .is_some_and(|m| m.contains("U+65E5") && m.contains("U+672C") && m.contains("U+8A9E")),
        "the uncovered characters must be reported in the PDF: {marker:?}"
    );
}

#[test]
fn hebrew_and_digit_runs_keep_their_browser_word_order() {
    let fonts = [face("Noto Sans Hebrew", HEBREW_SUBSET)];
    for (dir, source, expected) in [
        ("", "123 שלום 456", "123 456 םולש"),
        ("dir=\"rtl\"", "123 שלום 456", "456 םולש 123"),
        ("", "שלום 123 עולם", "םלוע 123 םולש"),
        ("dir=\"rtl\"", "שלום 123 עולם", "םלוע 123 םולש"),
        ("", "שלום עולם 123", "123 םלוע םולש"),
        ("dir=\"rtl\"", "שלום עולם 123", "123 םלוע םולש"),
        ("", "א36 ב45 ג67", "67ג 45ב 36א"),
        ("dir=\"rtl\"", "א36 ב45 ג67", "67ג 45ב 36א"),
        ("", "36ו 45ב 67ג", "36ג67 ב45 ו"),
        ("dir=\"rtl\"", "36ו 45ב 67ג", "ג67 ב45 ו36"),
        ("", "abc שלום def", "abc םולש def"),
        ("dir=\"rtl\"", "abc שלום def", "def םולש abc"),
        ("", "שלום abc עולם", "םולש abc םלוע"),
        ("dir=\"rtl\"", "שלום abc עולם", "םלוע abc םולש"),
    ] {
        let html = format!(
            r#"<p {dir} lang="he" style="font-family:'Latin Face';font-size:14pt;white-space:nowrap">{source}</p>"#
        );
        let pdf = render(&html, &fonts, 612.0, 792.0, 36.0);
        let doc = Document::open(&pdf).expect("rendered PDF opens");
        let visual: String = doc
            .page_text_runs(1)
            .expect("text runs")
            .iter()
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(visual, expected, "Chrome visual order for {dir} {source:?}");
    }
}

/// The Arabic face must be used for an Arabic run that the declared family does
/// not cover, and the run must be emitted in **visual** order.
///
/// The extraction follows the drawing order (left to right), so the last
/// extracted character is the **rightmost** glyph — which for a right-to-left
/// run is the *first* logical letter (a meem, `م`, here). A run emitted in
/// logical order ends on its last logical letter instead (an alef) and renders
/// mirrored: that is exactly what an RTL run carrying placed marks used to do.
#[test]
fn an_arabic_run_is_drawn_with_the_supplied_arabic_face() {
    let fonts = [
        face("Latin Face", gigapdf_core::font::bundled::FALLBACK_TTF),
        face("Noto Sans Arabic", AR_SUBSET),
    ];
    let pdf = render(
        r#"<p dir="rtl" lang="ar" style="font-family:'Latin Face';font-size:14pt">مرحبا بالعالم</p>"#,
        &fonts,
        612.0,
        792.0,
        36.0,
    );
    let text = text_of(&pdf);
    assert!(
        text.chars()
            .any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)
                || ('\u{FE70}'..='\u{FEFF}').contains(&c)),
        "the Arabic run must be drawn with the face that carries it: {text:?}"
    );
    assert!(
        !text.contains('?'),
        "no character may fall back to `?`: {text:?}"
    );
    for word in ["مرحبا", "بالعالم"] {
        assert!(
            text.split_whitespace().any(|extracted| extracted == word),
            "the complete Arabic word {word:?} must survive shaping and extraction: {text:?}"
        );
    }
    // Meem (`م`) and its four presentation forms.
    let is_meem = |c: char| c == '\u{0645}' || ('\u{FEE1}'..='\u{FEF4}').contains(&c);
    let last = text
        .trim_end()
        .chars()
        .next_back()
        .expect("the run extracted something");
    assert!(
        is_meem(last),
        "an RTL run must be emitted in visual order — its rightmost glyph is the \
         first logical letter (meem), not the last one: {text:?}"
    );
}
