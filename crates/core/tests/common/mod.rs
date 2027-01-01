//! Helpers shared by the fixed-layout contract tests that render a package with
//! LibreOffice and read the result back.
//!
//! Everything here needs `soffice`, `qpdf` and `pdftotext` on the `PATH`; the
//! tests skip themselves when one is missing.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// LibreOffice's user profile serialises conversions, so the rendering tests
/// take a lock.
pub static SOFFICE: Mutex<()> = Mutex::new(());

fn installed(tool: &str) -> bool {
    Command::new(tool)
        .arg(if matches!(tool, "pdftotext" | "pdftoppm") {
            "-v"
        } else {
            "--version"
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// LibreOffice plus the text extractor, without the QPDF-only inspection tools.
pub fn can_convert() -> bool {
    installed("soffice") && installed("pdftotext") && installed("pdftoppm")
}

/// `true` when the three tools the rendering tests need are all installed.
pub fn can_render() -> bool {
    can_convert() && installed("qpdf")
}

/// Render a package with LibreOffice and return the PDF it produced.
pub fn render(package: &[u8], ext: &str) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("gigapdf-rot-{}-{ext}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok()?;
    let input = dir.join(format!("probe.{ext}"));
    std::fs::write(&input, package).ok()?;
    let out = dir.join("out");
    std::fs::create_dir_all(&out).ok()?;
    let status = Command::new("soffice")
        .args(["--headless", "--convert-to", "pdf", "--outdir"])
        .arg(&out)
        .arg(&input)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    status
        .success()
        .then(|| out.join("probe.pdf"))
        .filter(|p| p.exists())
}

/// `(text, xMin, yMin, xMax, yMax)` of every word `pdftotext -bbox` finds on
/// page 1.
pub fn words(pdf: &Path) -> Vec<(String, f64, f64, f64, f64)> {
    let out = Command::new("pdftotext")
        .args([
            "-bbox",
            "-f",
            "1",
            "-l",
            "1",
            pdf.to_str().expect("utf-8 path"),
            "-",
        ])
        .output()
        .expect("pdftotext");
    let xml = String::from_utf8_lossy(&out.stdout).to_string();
    let mut words = Vec::new();
    let mut rest = xml.as_str();
    while let Some(start) = rest.find("<word ") {
        let after = &rest[start..];
        let Some(end) = after.find("</word>") else {
            break;
        };
        let block = &after[..end];
        rest = &after[end..];
        let num = |name: &str| {
            let key = format!(" {name}=\"");
            block
                .find(&key)
                .and_then(|i| {
                    block[i + key.len()..]
                        .find('"')
                        .map(|e| &block[i + key.len()..i + key.len() + e])
                })
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0)
        };
        let text = block
            .rsplit('>')
            .next()
            .unwrap_or_default()
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">");
        words.push((text, num("xMin"), num("yMin"), num("xMax"), num("yMax")));
    }
    words
}

/// The matrix of the **first** text-showing operation of a PDF's first page:
/// the text matrix composed with the current transformation matrix,
/// `[a, b, c, d, e, f]`. Font-independent — it is where the pen was put, not
/// where the ink landed.
pub fn first_show(pdf: &Path) -> Option<[f64; 6]> {
    let out = std::env::temp_dir().join(format!("gigapdf-rot-qdf-{}.qdf", std::process::id()));
    let status = Command::new("qpdf")
        .args(["--qdf", "--object-streams=disable"])
        .arg(pdf)
        .arg(&out)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    let raw = std::fs::read(&out).ok()?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("stream") {
        let after = &rest[start + "stream".len()..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after[body_start..];
        let Some(end) = body.find("endstream") else {
            break;
        };
        let stream = &body[..end];
        rest = &body[end..];
        if stream.contains("BT") {
            if let Some(m) = parse_first_show(stream) {
                return Some(m);
            }
        }
    }
    None
}

/// `p × m × n` in PDF's row-vector convention.
fn mul(m: [f64; 6], n: [f64; 6]) -> [f64; 6] {
    [
        m[0] * n[0] + m[1] * n[2],
        m[0] * n[1] + m[1] * n[3],
        m[2] * n[0] + m[3] * n[2],
        m[2] * n[1] + m[3] * n[3],
        m[4] * n[0] + m[5] * n[2] + n[4],
        m[4] * n[1] + m[5] * n[3] + n[5],
    ]
}

/// Walk a content stream and return the matrix of its first `Tj`/`TJ`.
fn parse_first_show(stream: &str) -> Option<[f64; 6]> {
    let bytes = stream.as_bytes();
    let mut i = 0usize;
    let mut ctm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut stack: Vec<[f64; 6]> = Vec::new();
    let mut tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut numbers: Vec<f64> = Vec::new();

    while i < bytes.len() {
        let ch = bytes[i];
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' => {
                // a literal string: skip to its matching parenthesis
                let mut depth = 1;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'<') {
                    i += 2;
                    while i + 1 < bytes.len() && !(bytes[i] == b'>' && bytes[i + 1] == b'>') {
                        i += 1;
                    }
                    i += 2;
                } else {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'>' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'[' | b']' => {
                // an array operand: its content is irrelevant here
                i += 1;
            }
            b'/' => {
                // a name operand
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(
                        bytes[i],
                        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'/' | b'%'
                    )
                {
                    i += 1;
                }
                if i == start {
                    // An isolated delimiter in binary/QDF data is not a token;
                    // always advance or the first-show probe spins forever.
                    i += 1;
                    numbers.clear();
                    continue;
                }
                let token = &stream[start..i];
                if let Ok(value) = token.parse::<f64>() {
                    numbers.push(value);
                    continue;
                }
                match token {
                    "q" => stack.push(ctm),
                    "Q" => {
                        if let Some(previous) = stack.pop() {
                            ctm = previous;
                        }
                    }
                    "cm" if numbers.len() >= 6 => {
                        let n: [f64; 6] = numbers[numbers.len() - 6..]
                            .try_into()
                            .expect("six numbers");
                        ctm = mul(ctm, n);
                    }
                    "BT" => tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    "Tm" if numbers.len() >= 6 => {
                        tm = numbers[numbers.len() - 6..]
                            .try_into()
                            .expect("six numbers");
                    }
                    "Td" | "TD" if numbers.len() >= 2 => {
                        let n = numbers.len();
                        tm = mul(tm, [1.0, 0.0, 0.0, 1.0, numbers[n - 2], numbers[n - 1]]);
                    }
                    "Tj" | "TJ" => return Some(mul(tm, ctm)),
                    _ => {}
                }
                numbers.clear();
            }
        }
    }
    None
}

/// The angle (degrees, counter-clockwise in the PDF's y-up space) of a text
/// matrix's baseline, and where the pen was put.
pub fn show_pose(matrix: [f64; 6]) -> (f64, (f64, f64)) {
    let angle = matrix[1].atan2(matrix[0]).to_degrees();
    (angle, (matrix[4], matrix[5]))
}
