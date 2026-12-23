//! Diagnose what a spreadsheet export drops: for every page, list the
//! reconstructed model blocks, then report which words of `Document::to_text`
//! (the engine's own decoding — the bench's ground truth) never reach the
//! workbook cells.
//!
//!   cargo run -p gigapdf-core --example sheetdiag -- <in.pdf> [dump]

use gigapdf_core::model::{Block, BlockKind, Inline};
use gigapdf_core::Document;
use std::collections::BTreeMap;
use std::fmt::Write as _;

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args.next().expect("usage: sheetdiag <in.pdf> [dump]");
    let dump = args.next().as_deref() == Some("dump");

    if input.ends_with(".xlsx") || input.ends_with(".ods") {
        // Import side: a produced workbook must still parse into a model.
        let bytes = std::fs::read(&input).expect("read input");
        let model = gigapdf_core::convert::import::office_to_model(&bytes)
            .unwrap_or_else(|| panic!("{input} no longer imports"));
        let mut blocks = 0usize;
        let mut sheets = 0usize;
        for section in &model.sections {
            for page in &section.pages {
                for block in &page.blocks {
                    blocks += 1;
                    if matches!(block.kind, gigapdf_core::model::BlockKind::Sheet(_)) {
                        sheets += 1;
                    }
                }
            }
        }
        println!("{input}: imports as {blocks} blocks ({sheets} sheet blocks)");
        return;
    }

    let bytes = std::fs::read(&input).expect("read input");
    let doc = Document::open(&bytes).expect("open pdf");
    let reference = doc.to_text();
    let model = doc.reconstruct_model();

    let mut report = String::new();
    for (index, section) in model.sections.iter().enumerate() {
        for (page_no, page) in section.pages.iter().enumerate() {
            let _ = writeln!(report, "== section {index} page {page_no} ==");
            for block in &page.blocks {
                describe(block, 0, &mut report);
            }
        }
    }
    if dump {
        println!("{report}");
    }

    // Words the reference holds, and where each one appears in the model.
    let mut model_words: BTreeMap<String, usize> = BTreeMap::new();
    let mut model_text = String::new();
    for section in &model.sections {
        if let Some(header) = &section.header {
            for block in header {
                flat(block, &mut model_text);
            }
        }
        for page in &section.pages {
            for block in &page.blocks {
                flat(block, &mut model_text);
            }
        }
        if let Some(footer) = &section.footer {
            for block in footer {
                flat(block, &mut model_text);
            }
        }
    }
    for word in words(&model_text) {
        *model_words.entry(word).or_default() += 1;
    }

    let mut reference_words: BTreeMap<String, usize> = BTreeMap::new();
    for word in words(&reference) {
        *reference_words.entry(word).or_default() += 1;
    }

    let mut missing = Vec::new();
    for (word, count) in &reference_words {
        let have = model_words.get(word).copied().unwrap_or(0);
        if have < *count {
            missing.push((word.clone(), *count, have));
        }
    }
    println!(
        "reference: {} words ({} distinct) — model text: {} words",
        reference_words.values().sum::<usize>(),
        reference_words.len(),
        model_words.values().sum::<usize>()
    );
    if missing.is_empty() {
        println!("model text holds every reference word");
    } else {
        println!("words of to_text() missing from the model text:");
        for (word, want, have) in &missing {
            println!("  {word:?} want {want} have {have}");
        }
    }

    // Same comparison against the produced workbook cells.
    let xlsx = doc.to_xlsx();
    let cells = gigapdf_core::convert::zip::read_zip(&xlsx);
    let mut cell_text = String::new();
    for (name, data) in &cells {
        if name.starts_with("xl/worksheets/sheet") || name == "xl/sharedStrings.xml" {
            let xml = String::from_utf8_lossy(data);
            for piece in between(&xml, "<t", "</t>")
                .into_iter()
                .chain(between(&xml, "<v>", "</v>"))
            {
                cell_text.push_str(&piece);
                cell_text.push(' ');
            }
        }
    }
    let mut cell_words: BTreeMap<String, usize> = BTreeMap::new();
    for word in words(&cell_text) {
        *cell_words.entry(word).or_default() += 1;
    }
    let mut missing_cells = Vec::new();
    for (word, count) in &reference_words {
        let have = cell_words.get(word).copied().unwrap_or(0);
        if have < *count {
            missing_cells.push((word.clone(), *count, have));
        }
    }
    println!(
        "workbook cells: {} words — missing {} distinct reference words",
        cell_words.values().sum::<usize>(),
        missing_cells.len()
    );
    for (word, want, have) in missing_cells.iter().take(80) {
        println!("  {word:?} want {want} have {have}");
    }
}

/// The text pieces between an opening tag prefix and its closing tag.
fn between(xml: &str, open: &str, close: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(open) {
        let after = &rest[start + open.len()..];
        let Some(gt) = after.find('>') else { break };
        let body = &after[gt + 1..];
        let Some(end) = body.find(close) else { break };
        out.push(unescape(&body[..end]));
        rest = &body[end + close.len()..];
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(|c| c.to_lowercase())
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn describe(block: &Block, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth);
    let kind = match &block.kind {
        BlockKind::Paragraph(_) => "Paragraph",
        BlockKind::Heading(_) => "Heading",
        BlockKind::List(_) => "List",
        BlockKind::Table(_) => "Table",
        BlockKind::Image(_) => "Image",
        BlockKind::Shape(_) => "Shape",
        BlockKind::TextBox(_) => "TextBox",
        BlockKind::Blockquote(_) => "Blockquote",
        BlockKind::CodeBlock(_) => "CodeBlock",
        BlockKind::Sheet(_) => "Sheet",
        BlockKind::Slide(_) => "Slide",
        BlockKind::HorizontalRule => "HorizontalRule",
    };
    let mut text = String::new();
    flat(block, &mut text);
    let preview: String = text.chars().take(70).collect();
    let _ = writeln!(out, "{pad}{kind}: {preview:?}");
    match &block.kind {
        BlockKind::TextBox(tb) => {
            for b in &tb.blocks {
                describe(b, depth + 1, out);
            }
        }
        BlockKind::Blockquote(bq) => {
            for b in &bq.blocks {
                describe(b, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Flatten a block's text the way the spreadsheet exporters do.
fn flat(block: &Block, out: &mut String) {
    match &block.kind {
        BlockKind::Paragraph(p) => inlines(&p.runs, out),
        BlockKind::Heading(h) => inlines(&h.para.runs, out),
        BlockKind::List(list) => {
            for item in &list.items {
                for b in &item.blocks {
                    flat(b, out);
                }
            }
        }
        BlockKind::Table(t) => {
            for row in &t.rows {
                for cell in &row.cells {
                    for b in &cell.blocks {
                        flat(b, out);
                    }
                }
            }
        }
        BlockKind::TextBox(tb) => {
            for b in &tb.blocks {
                flat(b, out);
            }
        }
        BlockKind::Blockquote(bq) => {
            for b in &bq.blocks {
                flat(b, out);
            }
        }
        BlockKind::CodeBlock(code) => out.push_str(&code.code),
        _ => {}
    }
    out.push(' ');
}

fn inlines(runs: &[Inline], out: &mut String) {
    for run in runs {
        match run {
            Inline::Run(r) => out.push_str(&r.text),
            Inline::Link { children, .. } => inlines(children, out),
            Inline::LineBreak => out.push(' '),
            _ => {}
        }
    }
    out.push(' ');
}
