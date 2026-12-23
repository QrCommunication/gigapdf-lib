//! The document root must take part in the cascade.
//!
//! `<body>` / `<html>` used to be dropped before layout: the layout started at
//! the body's *children* against `Style::default()`, so neither an author rule
//! nor the user-agent rule on them ever reached a descendant — and the initial
//! font size was 16pt instead of the CSS `medium` = 16px = 12pt. A document that
//! sized nothing therefore rendered a third larger than a browser's, which is
//! what turned an 18-page report into 32.
//!
//! The assertions compare the width of one painted run: it is proportional to
//! the font size the run was laid out at, so a ratio is enough to tell 12pt from
//! 16pt and 20pt from 48pt without depending on any font metric.

use gigapdf_core::html::render;
use gigapdf_core::Document;

/// Width of the first text run containing `Hello`, in points.
fn run_width(html: &str) -> f64 {
    let pdf = render(html, &[], 612.0, 792.0, 36.0);
    let doc = Document::open(&pdf).expect("rendered PDF opens");
    doc.page_text_elements(1)
        .into_iter()
        .find(|e| e.text.contains("Hello"))
        .map(|e| e.width)
        .unwrap_or_else(|| panic!("no run carrying `Hello` in {html}"))
}

#[test]
fn an_author_font_size_on_body_reaches_the_text() {
    let small = run_width(
        r#"<html><head><style>body{font-size:10pt}</style></head><body><p>Hello</p></body></html>"#,
    );
    let big = run_width(
        r#"<html><head><style>body{font-size:20pt}</style></head><body><p>Hello</p></body></html>"#,
    );
    assert!(
        (big / small - 2.0).abs() < 0.05,
        "doubling the body font-size must double the run: {small} → {big}"
    );
}

#[test]
fn an_author_font_size_on_html_reaches_the_text() {
    let small = run_width(
        r#"<html><head><style>html{font-size:10pt}</style></head><body><p>Hello</p></body></html>"#,
    );
    let big = run_width(
        r#"<html><head><style>html{font-size:20pt}</style></head><body><p>Hello</p></body></html>"#,
    );
    assert!(
        (big / small - 2.0).abs() < 0.05,
        "doubling the html font-size must double the run: {small} → {big}"
    );
}

/// The CSS initial font size is `medium` = 16px = 12pt, not 16pt.
#[test]
fn the_default_font_size_is_16px_not_16pt() {
    let default = run_width("<p>Hello</p>");
    let twelve = run_width(r#"<p style="font-size:12pt">Hello</p>"#);
    let sixteen = run_width(r#"<p style="font-size:16pt">Hello</p>"#);
    assert!(
        (default - twelve).abs() < 0.05,
        "a document that declares no size lays out at 16px = 12pt: {default} vs {twelve}"
    );
    assert!(
        (default - sixteen).abs() > 0.5,
        "…and not at 16pt: {default} vs {sixteen}"
    );
}

/// An `em` font-size resolves against the **inherited** size, never against the
/// element's own user-agent size: the UA sheet's `h1 { font-size: 24pt }` must
/// not become the base of an author's `h1 { font-size: 2em }`.
#[test]
fn an_em_font_size_resolves_against_the_inherited_size() {
    let em = run_width(
        r#"<html><head><style>body{font-size:10pt} h1{font-size:2em}</style></head><body><h1>Hello</h1></body></html>"#,
    );
    let twenty = run_width(
        r#"<html><head><style>body{font-size:10pt} h1{font-size:20pt}</style></head><body><h1>Hello</h1></body></html>"#,
    );
    assert!(
        (em - twenty).abs() < 0.05,
        "2em of the inherited 10pt is 20pt, not 2em of the UA 24pt: {em} vs {twenty}"
    );
}
