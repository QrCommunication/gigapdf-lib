//! Page-operation audit driver: runs merge / split / extract / organise /
//! flatten / watermark through the engine and writes the outputs so they can be
//! compared against the sources by rendering (`pdftoppm`) and by text
//! (`pdftotext`).
//!
//!   cargo run -p gigapdf-core --example page_ops_audit -- info <pdf>
//!   cargo run -p gigapdf-core --example page_ops_audit -- merge <out.pdf> <in1> <in2> ...
//!   cargo run -p gigapdf-core --example page_ops_audit -- merge-range <out.pdf> <in> <range> ...
//!   cargo run -p gigapdf-core --example page_ops_audit -- split <in> <outdir> <a-b> <c-d> ...
//!   cargo run -p gigapdf-core --example page_ops_audit -- extract <in> <out.pdf> <p1,p2,...>
//!   cargo run -p gigapdf-core --example page_ops_audit -- move <in> <out.pdf> <from> <to>
//!   cargo run -p gigapdf-core --example page_ops_audit -- rotate <in> <out.pdf> <page> <deg>
//!   cargo run -p gigapdf-core --example page_ops_audit -- delete <in> <out.pdf> <page>
//!   cargo run -p gigapdf-core --example page_ops_audit -- copy <in> <out.pdf> <page> <insertAfter>
//!   cargo run -p gigapdf-core --example page_ops_audit -- add <in> <out.pdf> <after> <w> <h>
//!   cargo run -p gigapdf-core --example page_ops_audit -- flatten-forms <in> <out.pdf>
//!   cargo run -p gigapdf-core --example page_ops_audit -- flatten-annots <in> <out.pdf> [page]
//!   cargo run -p gigapdf-core --example page_ops_audit -- watermark <in> <out.pdf> <pages|all> <text> <opacity>
//!
//! `merge` mirrors the application route: first part as base, `append_pages_from`
//! for the rest, outlines remapped and re-applied through `set_outline`.

use gigapdf_core::Document;

fn read(path: &str) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

fn write(path: &str, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap_or_else(|e| panic!("write {path}: {e}"));
}

fn parse_pages(spec: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            let a: u32 = a.trim().parse().expect("range start");
            let b: u32 = b.trim().parse().expect("range end");
            for p in a..=b {
                out.push(p);
            }
        } else {
            out.push(part.parse().expect("page number"));
        }
    }
    out
}

fn info(path: &str) {
    let doc = Document::open(&read(path)).expect("open");
    let n = doc.page_count();
    println!("{{\"file\":\"{path}\",\"pages\":{n}");
    let outline = doc.outline_items();
    println!(
        ",\"outline\":[{}]",
        outline
            .iter()
            .map(|o| format!(
                "{{\"title\":{},\"level\":{},\"page\":{}}}",
                json_str(&o.title),
                o.level,
                o.page.map(|p| p.to_string()).unwrap_or("null".into())
            ))
            .collect::<Vec<_>>()
            .join(",")
    );
    let fields = doc.form_fields().unwrap_or_default();
    println!(
        ",\"fields\":[{}]",
        fields
            .iter()
            .map(|f| format!(
                "{{\"name\":{},\"type\":{},\"value\":{}}}",
                json_str(&f.name),
                json_str(&f.field_type),
                json_str(&f.value)
            ))
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(",\"page_details\":[");
    for p in 1..=n as u32 {
        let (w, h, rot) = doc.page_info(p).unwrap_or((0.0, 0.0, 0));
        let mb = doc.page_media_box(p).unwrap_or([0.0; 4]);
        let dict = doc.page_dict(p).expect("page dict");
        let own_media = dict.get(b"MediaBox").is_some();
        let own_res = dict.get(b"Resources").is_some();
        let own_rot = dict.get(b"Rotate").is_some();
        let annots = doc.page_annotations(p).map(|a| a.len()).unwrap_or(0);
        let comma = if p == n as u32 { "" } else { "," };
        println!(
            "  {{\"page\":{p},\"w\":{w},\"h\":{h},\"rot\":{rot},\"mediaBox\":[{},{},{},{}],\"ownMediaBox\":{own_media},\"ownResources\":{own_res},\"ownRotate\":{own_rot},\"annots\":{annots}}}{comma}",
            mb[0], mb[1], mb[2], mb[3]
        );
    }
    println!("]}}");
}

fn json_str(s: &str) -> String {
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

/// The application merge: base = first part, append the rest, remap outlines.
fn merge(out: &str, inputs: &[String], ranges: &[Option<Vec<u32>>]) {
    let mut part_bytes: Vec<Vec<u8>> = Vec::new();
    let mut merged_outline: Vec<(String, Option<u32>, usize)> = Vec::new();
    let mut page_offset: u32 = 0;

    for (i, path) in inputs.iter().enumerate() {
        let raw = read(path);
        let src = Document::open(&raw).expect("open source");
        let range = ranges.get(i).cloned().flatten();
        // Bytes of the part, its page count, and where a source page landed in it.
        type PartPosition = Box<dyn Fn(u32) -> Option<u32>>;
        let (bytes, part_pages, position_of): (Vec<u8>, u32, PartPosition) = match range {
            Some(pages) => {
                let b = src.extract_pages(&pages).expect("extract part");
                let count = pages.len() as u32;
                let mut map = std::collections::BTreeMap::new();
                for (idx, p) in pages.iter().enumerate() {
                    map.entry(*p).or_insert(idx as u32 + 1);
                }
                (b, count, Box::new(move |p: u32| map.get(&p).copied()))
            }
            None => {
                let count = src.page_count() as u32;
                (raw.clone(), count, Box::new(|p: u32| Some(p)))
            }
        };
        for item in src.outline_items() {
            let page = item
                .page
                .and_then(|p| if p > 0 { position_of(p) } else { None })
                .map(|pos| pos + page_offset);
            merged_outline.push((item.title.clone(), page, item.level));
        }
        part_bytes.push(bytes);
        page_offset += part_pages;
    }

    let mut base = Document::open(&part_bytes[0]).expect("open base");
    for part in &part_bytes[1..] {
        base.append_pages_from(part).expect("append part");
    }
    if !merged_outline.is_empty() {
        base.set_outline(&merged_outline).expect("set outline");
    }
    write(out, &base.save_compressed());
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("info");
    match cmd {
        "info" => info(&args[1]),
        // Control: open and save with no operation at all, so a render/text
        // difference can be attributed to the writer or to the operation.
        "roundtrip" => {
            let doc = Document::open(&read(&args[1])).expect("open");
            write(&args[2], &doc.save());
        }
        "roundtrip-compressed" => {
            let doc = Document::open(&read(&args[1])).expect("open");
            write(&args[2], &doc.save_compressed());
        }
        // Engine render of one page to PNG (to compare against pdftoppm).
        "render" => {
            let doc = Document::open(&read(&args[1])).expect("open");
            let page: u32 = args.get(3).and_then(|p| p.parse().ok()).unwrap_or(1);
            let scale: f64 = args.get(4).and_then(|p| p.parse().ok()).unwrap_or(1.0);
            let png = doc.render_page(page, scale).expect("render");
            write(&args[2], &png);
        }
        // Image watermark: <in> <out> <image> <pages|all> <opacity> [width]
        "watermark-image" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            let image = read(&args[3]);
            let total = doc.page_count() as u32;
            let pages: Vec<u32> = if args[4] == "all" {
                (1..=total).collect()
            } else {
                parse_pages(&args[4])
            };
            let opacity: f64 = args[5].parse().unwrap();
            let width: Option<f64> = args.get(6).and_then(|w| w.parse().ok());
            let opts = gigapdf_core::ImageWatermarkOptions {
                pages,
                opacity,
                width,
                ..Default::default()
            };
            let stamped = doc
                .add_image_watermark(&image, &opts)
                .expect("image watermark");
            eprintln!("stamped {stamped} pages");
            write(&args[2], &doc.save());
        }
        "labels" => {
            let doc = Document::open(&read(&args[1])).expect("open");
            let labels: Vec<String> = (1..=doc.page_count() as u32)
                .map(|p| doc.page_label(p))
                .collect();
            println!("{}", labels.join(" "));
        }
        "merge" => {
            let out = &args[1];
            let inputs: Vec<String> = args[2..].to_vec();
            let ranges = vec![None; inputs.len()];
            merge(out, &inputs, &ranges);
        }
        "merge-range" => {
            // <out> then pairs of <input> <range|"">
            let out = &args[1];
            let mut inputs = Vec::new();
            let mut ranges = Vec::new();
            let mut i = 2;
            while i + 1 < args.len() {
                inputs.push(args[i].clone());
                let spec = &args[i + 1];
                ranges.push(if spec.is_empty() {
                    None
                } else {
                    Some(parse_pages(spec))
                });
                i += 2;
            }
            merge(out, &inputs, &ranges);
        }
        "split" => {
            let input = &args[1];
            let outdir = &args[2];
            std::fs::create_dir_all(outdir).expect("mkdir");
            let doc = Document::open(&read(input)).expect("open");
            for (i, spec) in args[3..].iter().enumerate() {
                let pages = parse_pages(spec);
                let bytes = doc.extract_pages(&pages).expect("extract");
                write(&format!("{outdir}/part{}.pdf", i + 1), &bytes);
            }
        }
        "append-subset" => {
            // <base.pdf> <other.pdf> <out.pdf> <pages>
            let mut base = Document::open(&read(&args[1])).expect("open base");
            let pages = parse_pages(&args[4]);
            base.append_pages_from_subset(&read(&args[2]), &pages)
                .expect("append subset");
            write(&args[3], &base.save());
        }
        "extract" => {
            let doc = Document::open(&read(&args[1])).expect("open");
            let pages = parse_pages(&args[3]);
            let bytes = doc.extract_pages(&pages).expect("extract");
            write(&args[2], &bytes);
        }
        "move" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            doc.move_page(args[3].parse().unwrap(), args[4].parse().unwrap())
                .expect("move");
            write(&args[2], &doc.save());
        }
        "rotate" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            doc.rotate_page(args[3].parse().unwrap(), args[4].parse().unwrap())
                .expect("rotate");
            write(&args[2], &doc.save());
        }
        "delete" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            doc.delete_page(args[3].parse().unwrap()).expect("delete");
            write(&args[2], &doc.save());
        }
        "copy" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            let page: u32 = args[3].parse().unwrap();
            let insert_after: u32 = args[4].parse().unwrap();
            doc.copy_page(page).expect("copy");
            let inserted = page + 1;
            let total = doc.page_count() as u32;
            let target = insert_after.clamp(1, total);
            if target != inserted {
                doc.move_page(inserted, target).expect("reposition");
            }
            write(&args[2], &doc.save());
        }
        "add" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            doc.add_page(
                args[4].parse().unwrap(),
                args[5].parse().unwrap(),
                args[3].parse().unwrap(),
            )
            .expect("add");
            write(&args[2], &doc.save());
        }
        "flatten-forms" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            let baked = doc.flatten_form().expect("flatten form");
            eprintln!("baked {baked} widgets");
            write(&args[2], &doc.save());
        }
        "flatten-annots" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            let baked = match args.get(3) {
                Some(p) => doc
                    .flatten_annotations(p.parse().unwrap())
                    .expect("flatten"),
                None => {
                    let mut total = 0;
                    for p in 1..=doc.page_count() as u32 {
                        total += doc.flatten_annotations(p).expect("flatten");
                    }
                    total
                }
            };
            eprintln!("baked {baked} annotations");
            write(&args[2], &doc.save());
        }
        "watermark" => {
            let mut doc = Document::open(&read(&args[1])).expect("open");
            let total = doc.page_count() as u32;
            let pages: Vec<u32> = if args[3] == "all" {
                (1..=total).collect()
            } else {
                parse_pages(&args[3])
                    .into_iter()
                    .filter(|p| *p >= 1 && *p <= total)
                    .collect()
            };
            let text = &args[4];
            let opacity: f64 = args[5].parse().unwrap();
            for p in pages {
                let (w, h, _) = doc.page_info(p).expect("page info");
                let size = (w * h).sqrt() / 8.0;
                let angle = 45f64.to_radians();
                let tw = Document::helvetica_width(text, size);
                let x = w / 2.0 - angle.cos() * tw / 2.0;
                let y = h / 2.0 - angle.sin() * tw / 2.0;
                doc.add_watermark(p, x, y, size, text, [0.5, 0.5, 0.5], opacity, 45.0)
                    .expect("watermark");
            }
            write(&args[2], &doc.save());
        }
        other => panic!("unknown command {other}"),
    }
}
