//! Iteration harness for the 1:1 PDF→PPTX export (not part of the shipped lib).
//!
//! ```text
//! cargo run --release -p gigapdf-core --example pptx_fidelity -- convert IN.pdf OUT.pptx
//! cargo run --release -p gigapdf-core --example pptx_fidelity -- convert-model IN.pdf OUT.pptx
//! cargo run --release -p gigapdf-core --example pptx_fidelity -- dump IN.pdf [PAGE]
//! cargo run --release -p gigapdf-core --example pptx_fidelity -- fonts IN.pdf
//! cargo run --release -p gigapdf-core --example pptx_fidelity -- bg IN.pdf PAGE SCALE OUT.png
//! cargo run --release -p gigapdf-core --example pptx_fidelity -- timing IN.pdf [SCALE]
//! ```

use std::io::Write;
use std::time::Instant;

use gigapdf_core::Document;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");
    match mode {
        "convert" | "convert-model" => {
            let src = &args[2];
            let out = &args[3];
            let bytes = std::fs::read(src).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            let t0 = Instant::now();
            let pptx = if mode == "convert" {
                doc.to_pptx_fixed()
            } else {
                doc.to_pptx()
            };
            let dt = t0.elapsed();
            std::fs::write(out, &pptx).expect("write");
            println!(
                "{} -> {} ({} bytes, {} pages) in {:.2} s",
                src,
                out,
                pptx.len(),
                doc.page_count(),
                dt.as_secs_f64()
            );
        }
        "pptx-roundtrip" => {
            // Import a PPTX into the model and export it back: the existing
            // import/export pair must keep working unchanged.
            let bytes = std::fs::read(&args[2]).expect("read source");
            let model = gigapdf_core::convert::office_to_model(&bytes).expect("import PPTX");
            let slides = model
                .sections
                .iter()
                .flat_map(|s| s.pages.iter())
                .flat_map(|p| p.blocks.iter())
                .filter_map(|b| match &b.kind {
                    gigapdf_core::model::BlockKind::Slide(sb) => Some(sb.slides.len()),
                    _ => None,
                })
                .sum::<usize>();
            let text: usize = model
                .sections
                .iter()
                .flat_map(|s| s.pages.iter())
                .map(|p| p.blocks.len())
                .sum();
            let out = gigapdf_core::convert::export_model::pptx_from_model(&model);
            std::fs::write(&args[3], &out).expect("write");
            println!(
                "imported {} sections, {} slide blocks, {} page blocks -> {} bytes",
                model.sections.len(),
                slides,
                text,
                out.len()
            );
        }
        "dump" => {
            let bytes = std::fs::read(&args[2]).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            let page: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
            let (pw, ph) = page_size(&doc, page);
            let els = doc.page_text_elements(page);
            let mut out = String::new();
            out.push_str(&format!(
                "{{\"page\":{},\"width\":{},\"height\":{},\"runs\":[",
                page, pw, ph
            ));
            for (i, e) in els.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"i\":{},\"text\":{},\"x\":{:.3},\"y\":{:.3},\"w\":{:.3},\"h\":{:.3},\
\"font\":{},\"resolved\":{},\"base\":{},\"fid\":{},\"bold\":{},\"italic\":{},\"size\":{:.3},\
\"color\":[{:.4},{:.4},{:.4}],\"rot\":{:.3},\"dir\":\"{:?}\",\"alpha\":{:.3},\"tr\":{},\
\"sx\":{:.4},\"sy\":{:.4},\"skew\":{:.3},\"annot\":{},\"segs\":[",
                    e.index,
                    json_str(&e.text),
                    e.x,
                    e.y,
                    e.width,
                    e.height,
                    json_str(&e.font_family),
                    e.font_resolved,
                    json_str(&e.base_font),
                    json_str(&e.font_id),
                    e.bold,
                    e.italic,
                    e.font_size,
                    e.color[0],
                    e.color[1],
                    e.color[2],
                    e.rotation_deg,
                    e.direction,
                    e.fill_alpha,
                    e.rendering_mode,
                    e.scale_x,
                    e.scale_y,
                    e.skew_x,
                    e.from_annotation,
                ));
                for (j, s) in e.segments.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!(
                        "{{\"text\":{},\"x\":{:.3},\"y\":{:.3},\"w\":{:.3},\"h\":{:.3},\
\"ws\":{:.3},\"cs\":{:.3},\"kern\":{:.1}}}",
                        json_str(&s.text),
                        s.bounds.x,
                        s.bounds.y,
                        s.bounds.width,
                        s.bounds.height,
                        s.word_spacing,
                        s.char_spacing,
                        s.total_kerning
                    ));
                }
                out.push_str("]}");
            }
            out.push_str("]}");
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            lock.write_all(out.as_bytes()).unwrap();
            lock.write_all(b"\n").unwrap();
        }
        "elements" => {
            let bytes = std::fs::read(&args[2]).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            let page: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
            for (i, e) in doc.page_elements_deep(page).unwrap().iter().enumerate() {
                let b = e.bounds.unwrap_or(gigapdf_core::content::Bounds {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                });
                println!(
                    "{i:4} {:?}{}{} x={:7.2} y={:7.2} w={:7.2} h={:7.2} alpha={:?} {}",
                    e.kind,
                    if e.nested { " nested" } else { "" },
                    if e.from_annotation { " annot" } else { "" },
                    b.x,
                    b.y,
                    b.width,
                    b.height,
                    e.fill_alpha,
                    e.label.chars().take(40).collect::<String>()
                );
            }
        }
        "layers" => {
            let bytes = std::fs::read(&args[2]).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            let page: u32 = args[3].parse().unwrap();
            let scale: f64 = args[4].parse().unwrap();
            let full = doc.render_page(page, scale).expect("full");
            let textless = doc.render_page_no_text(page, scale).expect("textless");
            std::fs::write(&args[5], &full).unwrap();
            std::fs::write(&args[6], &textless).unwrap();
            println!("wrote {} and {}", args[5], args[6]);
        }
        "advances" => {
            // advances FONT.ttf TEXT... — the font's own advance for each text
            let bytes = std::fs::read(&args[2]).expect("read font");
            let font = gigapdf_core::font::truetype::TrueTypeFont::parse_metrics(&bytes)
                .expect("parse font");
            for text in &args[3..] {
                let mut units = 0.0;
                for ch in text.chars() {
                    let gid = font.gid_for_unicode(ch as u32).expect("glyph");
                    units += font.advance_width(gid);
                }
                println!("{text:?}: {:.4} em", units / font.units_per_em());
            }
        }
        "fonts" => {
            let bytes = std::fs::read(&args[2]).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            for (id, f) in doc.font_resources() {
                println!(
                    "id={id} family={:?} weight={} italic={} bytes={} aliases={:?}",
                    f.family,
                    f.weight,
                    f.italic,
                    f.bytes.len(),
                    f.aliases
                );
            }
            println!("--- physical ---");
            for f in doc.embedded_fonts_v2() {
                println!(
                    "id={} format={} glyphs={} base={:?}",
                    f.font_id, f.format, f.num_glyphs, f.base_fonts
                );
            }
        }
        "bg" => {
            let bytes = std::fs::read(&args[2]).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            let page: u32 = args[3].parse().unwrap();
            let scale: f64 = args[4].parse().unwrap();
            let t0 = Instant::now();
            let png = doc.render_page_no_text(page, scale).expect("render");
            let dt = t0.elapsed();
            std::fs::write(&args[5], &png).expect("write");
            println!(
                "bg page {page} scale {scale}: {} bytes in {dt:?}",
                png.len()
            );
        }
        "timing" => {
            let bytes = std::fs::read(&args[2]).expect("read source");
            let doc = Document::open(&bytes).expect("open");
            let scale: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(2.0);
            let pages = doc.page_count() as u32;
            let mut t_full = 0.0;
            let mut t_bg = 0.0;
            let mut t_els = 0.0;
            let n = pages.min(10);
            for p in 1..=n {
                let t0 = Instant::now();
                let _ = doc.render_page(p, scale).expect("render full");
                t_full += t0.elapsed().as_secs_f64();
                let t0 = Instant::now();
                let png = doc.render_page_no_text(p, scale).expect("render bg");
                t_bg += t0.elapsed().as_secs_f64();
                let t0 = Instant::now();
                let els = doc.page_text_elements(p);
                t_els += t0.elapsed().as_secs_f64();
                println!(
                    "page {p}: full {t_full:.2}s cum, bg {t_bg:.2}s cum ({} bytes), {} runs, els {t_els:.2}s cum",
                    png.len(),
                    els.len()
                );
            }
            println!(
                "avg over {n} pages: full {:.3}s bg {:.3}s els {:.3}s",
                t_full / n as f64,
                t_bg / n as f64,
                t_els / n as f64
            );
        }
        _ => {
            eprintln!("usage: pptx_fidelity convert|dump|fonts|bg|timing ...");
            std::process::exit(2);
        }
    }
}

fn page_size(doc: &Document, page: u32) -> (f64, f64) {
    match doc.page_boxes(page) {
        Ok(boxes) => {
            let r = boxes.crop;
            ((r[2] - r[0]).abs(), (r[3] - r[1]).abs())
        }
        Err(_) => (595.0, 842.0),
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
