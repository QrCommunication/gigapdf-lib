//! Dev probe: dump a PDF's text elements (and the font programs behind them) as
//! JSON lines, so the fixed-layout exporter can be tuned against real files.
//!
//!   cargo run -p gigapdf-core --example dump_elements -- file.pdf [page]

use gigapdf_core::Document;

fn esc(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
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

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: dump_elements <pdf> [page]");
    let only_page: Option<u32> = args.next().and_then(|p| p.parse().ok());
    let bytes = std::fs::read(&path).expect("read pdf");
    let doc = Document::open(&bytes).expect("open pdf");
    let pages = doc.page_count() as u32;
    println!("{{\"pages\":{pages}}}");
    for page in 1..=pages {
        if let Some(p) = only_page {
            if p != page {
                continue;
            }
        }
        let media = doc.page_media_box(page).unwrap_or([0.0, 0.0, 0.0, 0.0]);
        println!(
            "{{\"page\":{page},\"mediaBox\":[{},{},{},{}]}}",
            media[0], media[1], media[2], media[3]
        );
        for e in doc.page_text_elements(page) {
            let segs: Vec<String> = e
                .segments
                .iter()
                .map(|s| {
                    format!(
                        "{{\"text\":{},\"x\":{:.3},\"y\":{:.3},\"w\":{:.3},\"h\":{:.3},\"ws\":{:.3},\"cs\":{:.3},\"kern\":{:.3}}}",
                        esc(&s.text),
                        s.bounds.x,
                        s.bounds.y,
                        s.bounds.width,
                        s.bounds.height,
                        s.word_spacing,
                        s.char_spacing,
                        s.total_kerning
                    )
                })
                .collect();
            println!(
                "{{\"page\":{page},\"idx\":{},\"text\":{},\"x\":{:.3},\"y\":{:.3},\"w\":{:.3},\"h\":{:.3},\"size\":{:.3},\"family\":{},\"baseFont\":{},\"fontId\":{},\"bold\":{},\"italic\":{},\"rot\":{:.2},\"dir\":\"{}\",\"alpha\":{:.3},\"tr\":{},\"sx\":{:.3},\"sy\":{:.3},\"skew\":{:.3},\"fromAnnot\":{},\"color\":[{:.3},{:.3},{:.3}],\"segments\":[{}]}}",
                e.index,
                esc(&e.text),
                e.x,
                e.y,
                e.width,
                e.height,
                e.font_size,
                esc(&e.font_family),
                esc(&e.base_font),
                esc(&e.font_id),
                e.bold,
                e.italic,
                e.rotation_deg,
                gigapdf_core::text::direction_str(e.direction),
                e.fill_alpha,
                e.rendering_mode,
                e.scale_x,
                e.scale_y,
                e.skew_x,
                e.from_annotation,
                e.color[0],
                e.color[1],
                e.color[2],
                segs.join(",")
            );
        }
    }
}
