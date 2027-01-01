//! Markup sources → PDF through the same engine calls the application makes,
//! plus the host side of the two-phase font contract.
//!
//! ```text
//! markup2pdf <html|md|csv|txt> <input> <output> [model-html-out]
//! markup2pdf needed-fonts <html-input>
//! markup2pdf coverage <html-input>
//! ```
//!
//! * `html` → [`gigapdf_core::html::render_with`] with the application's
//!   defaults (A4, 20 mm margins) — what `htmlToPDF()` runs.
//! * `md`   → `md_to_model` → `pdf_from_model_rich` — `convertMarkdownToPdf()`.
//! * `csv`  → `csv_to_model` → `pdf_from_model_rich` — `convertCsvToPdf()`.
//! * `txt`  → `txt_to_pdf` — `textToPdf()`.
//! * `needed-fonts` → phase 1: the [`FontRequest`]s the engine asks the host for.
//! * `coverage` → which characters no available face can draw.
//!
//! The optional 4th argument receives the semantic HTML the model lowers to, so
//! a browser can render the very document the engine lays out (the reference for
//! the Markdown/CSV paths). A single JSON line describing the page setup the
//! renderer used goes to stdout, so the reference can be given the same paper.
//!
//! Host fonts (phase 2) come from `MARKUP_FONTS`, a `;`-separated list of
//! `Family:weight:italic:path` — the bench hands the engine the very font files
//! the browser reference uses, so a metric difference is a layout difference and
//! not a font-substitution difference.
use std::{env, fs, process};

use gigapdf_core::convert::{
    csv_import::csv_to_model, md_import::md_to_model, project::pdf_from_model_rich,
    reverse::txt_to_pdf, web::html_from_model,
};
use gigapdf_core::html::{needed_fonts, render_with, Margins, ProvidedFont, RenderOptions};

/// The application's default page margin: 20 mm in points.
const DEFAULT_MARGIN_PT: f64 = 56.69;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 || args.len() > 5 {
        eprintln!(
            "usage: markup2pdf <html|md|csv|txt|needed-fonts|coverage> <input> [output] [model-html-out]"
        );
        process::exit(2);
    }
    let kind = args[1].as_str();
    let input = fs::read(&args[2]).unwrap_or_else(|e| {
        eprintln!("read {}: {e}", args[2]);
        process::exit(1);
    });

    if kind == "needed-fonts" {
        let html = String::from_utf8_lossy(&input);
        let reqs = needed_fonts(&html);
        let rows: Vec<String> = reqs
            .iter()
            .map(|r| {
                format!(
                    "{{\"family\":\"{}\",\"weight\":{},\"italic\":{},\"url\":\"{}\"}}",
                    r.family.replace('"', "\\\""),
                    r.weight,
                    r.italic,
                    r.url.replace('"', "\\\"")
                )
            })
            .collect();
        println!("[{}]", rows.join(","));
        return;
    }

    if kind == "coverage" {
        // Phase 2 check: what no available face can still draw, with the host
        // fonts this process was given.
        let html = String::from_utf8_lossy(&input);
        let fonts = host_fonts();
        let chars = gigapdf_core::html::uncovered_glyphs(&html, &fonts);
        let rows: Vec<String> = chars
            .iter()
            .map(|c| format!("\"U+{:04X}\"", *c as u32))
            .collect();
        println!(
            "{{\"uncovered\":[{}],\"count\":{}}}",
            rows.join(","),
            chars.len()
        );
        return;
    }

    if args.len() < 4 {
        eprintln!("{kind} needs an output path");
        process::exit(2);
    }
    let html_out = args.get(4);
    let fonts = host_fonts();
    // `MARKUP_FIT=1` turns on the renderer's fit-to-page option (browser print
    // behaviour: content wider than the content area is scaled onto the sheet).
    let fit = std::env::var("MARKUP_FIT").is_ok();

    // Margins the renderer applies, as [top, right, bottom, left] in points.
    let mut margins = [DEFAULT_MARGIN_PT; 4];
    // Whether the document carries its own `@page` rule (the renderer honours
    // it, so the reference must keep it rather than get an injected one).
    let mut has_page_rule = false;

    let pdf = match kind {
        "html" => {
            let text = String::from_utf8_lossy(&input);
            has_page_rule = text.to_ascii_lowercase().contains("@page");
            let mut opts = RenderOptions::for_size("A4");
            opts.margins = Margins::uniform(DEFAULT_MARGIN_PT);
            opts.fit_to_page = fit;
            if let Ok(min) = std::env::var("MARKUP_FIT_MIN") {
                if let Ok(v) = min.parse::<f64>() {
                    opts.fit_min_scale = v;
                }
            }
            render_with(&text, &fonts, &opts)
        }
        "md" => {
            let model = md_to_model(&String::from_utf8_lossy(&input));
            let m = model
                .sections
                .first()
                .map(|s| s.geometry.margins)
                .unwrap_or_default();
            margins = [m.top, m.right, m.bottom, m.left];
            if let Some(path) = html_out {
                let _ = fs::write(path, html_from_model(&model));
            }
            pdf_from_model_rich(&model)
        }
        "csv" => match csv_to_model(&input) {
            Some(model) => {
                let m = model
                    .sections
                    .first()
                    .map(|s| s.geometry.margins)
                    .unwrap_or_default();
                margins = [m.top, m.right, m.bottom, m.left];
                if let Some(path) = html_out {
                    let _ = fs::write(path, html_from_model(&model));
                }
                pdf_from_model_rich(&model)
            }
            None => {
                eprintln!("csv: no parseable fields");
                process::exit(1);
            }
        },
        "txt" => {
            // `txt_to_pdf` flows onto US-Letter with 56pt margins.
            margins = [56.0; 4];
            txt_to_pdf(&String::from_utf8_lossy(&input))
        }
        other => {
            eprintln!("unknown kind {other}");
            process::exit(2);
        }
    };

    if let Err(e) = fs::write(&args[3], &pdf) {
        eprintln!("write {}: {e}", args[3]);
        process::exit(1);
    }

    // Authoritative page size: read back from the produced PDF.
    let (page_w, page_h) = gigapdf_core::Document::open(&pdf)
        .ok()
        .and_then(|doc| doc.page_media_box(1).ok())
        .map(|b| (b[2] - b[0], b[3] - b[1]))
        .unwrap_or((595.28, 841.89));

    println!(
        "{{\"kind\":\"{kind}\",\"bytes\":{},\"page_w\":{page_w:.2},\"page_h\":{page_h:.2},\
         \"margins\":[{:.2},{:.2},{:.2},{:.2}],\"has_page_rule\":{has_page_rule},\"fonts\":{}}}",
        pdf.len(),
        margins[0],
        margins[1],
        margins[2],
        margins[3],
        fonts.len(),
    );
}

/// The host-supplied faces: `MARKUP_FONTS=Family:weight:italic:path;…`.
fn host_fonts() -> Vec<ProvidedFont> {
    let spec = match env::var("MARKUP_FONTS") {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in spec.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let parts: Vec<&str> = entry.splitn(4, ':').collect();
        if parts.len() != 4 {
            eprintln!("MARKUP_FONTS: bad entry {entry:?} (want Family:weight:italic:path)");
            process::exit(2);
        }
        let weight: u16 = parts[1].parse().unwrap_or(400);
        let italic = parts[2] == "1" || parts[2].eq_ignore_ascii_case("true");
        let ttf = match fs::read(parts[3]) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("MARKUP_FONTS: read {}: {e}", parts[3]);
                process::exit(1);
            }
        };
        out.push(ProvidedFont {
            family: parts[0].to_string(),
            weight,
            italic,
            ttf,
        });
    }
    out
}
