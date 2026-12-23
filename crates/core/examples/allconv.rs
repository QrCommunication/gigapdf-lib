//! Produce the reflowable exports from **this** build of the engine, so the
//! no-loss bench (`score_text.py`) measures the working tree and not the
//! published SDK.
//!
//!   cargo run -p gigapdf-core --example allconv -- <in.pdf> <out-dir> [format…]
//!
//! With no format list, every reflowable target the universal menu offers is
//! written: `txt xlsx ods rtf html md csv docx`. The `.txt` output is the
//! bench's ground truth (the engine's own decoding), so it is always written.

use gigapdf_core::Document;
use std::time::Instant;

const ALL: &[&str] = &["txt", "xlsx", "ods", "rtf", "html", "md", "csv", "docx"];

fn main() {
    let mut args = std::env::args().skip(1);
    let input = args.next().expect("usage: allconv <in.pdf> <out-dir> [format…]");
    let out_dir = args.next().expect("output directory");
    let formats: Vec<String> = args.collect();
    let formats: Vec<&str> = if formats.is_empty() {
        ALL.to_vec()
    } else {
        formats.iter().map(String::as_str).collect()
    };
    std::fs::create_dir_all(&out_dir).expect("create output directory");

    let bytes = std::fs::read(&input).expect("read input");
    let doc = Document::open(&bytes).expect("open pdf");
    let stem = std::path::Path::new(&input)
        .file_stem()
        .and_then(|s| s.to_str())
        .expect("input file name");
    let base = format!("{out_dir}/{stem}");

    let mut timings = Vec::new();
    for format in formats {
        let started = Instant::now();
        match format {
            "txt" => std::fs::write(format!("{base}.txt"), doc.to_text()),
            "xlsx" => std::fs::write(format!("{base}.xlsx"), doc.to_xlsx()),
            "ods" => std::fs::write(format!("{base}.ods"), doc.to_ods()),
            "rtf" => std::fs::write(format!("{base}.rtf"), doc.to_rtf()),
            "html" => std::fs::write(format!("{base}.html"), doc.to_html()),
            "docx" => std::fs::write(format!("{base}.docx"), doc.to_docx()),
            "md" | "csv" => {
                let model = doc.reconstruct_model();
                let text = if format == "md" {
                    gigapdf_core::convert::export_model::markdown_from_model(&model)
                } else {
                    gigapdf_core::convert::export_model::csv_from_model(&model)
                };
                std::fs::write(format!("{base}.{format}"), text)
            }
            other => panic!("unknown format {other}"),
        }
        .expect("write output");
        timings.push(format!(
            "{format}={}ms",
            started.elapsed().as_millis()
        ));
    }
    println!(
        "{} pages -> {base}.* ({})",
        doc.page_count(),
        timings.join(" ")
    );
}
