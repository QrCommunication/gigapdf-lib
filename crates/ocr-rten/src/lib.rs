//! Server-side OCR engine: PaddleOCR PP-OCR models (text **detection** DBNet + **recognition**
//! SVTR/CRNN) run through **RTen** — a pure-Rust ONNX engine, no C++ dependency. This replaces
//! the legacy hand-trained CRNN; it carries the ML deps and runs host-side, while the lean
//! pure-std `core`/`wasm` crates call it via an endpoint.

use std::path::Path;

mod mixed;

use gigapdf_core::Document;
use image::imageops::FilterType;
use image::RgbImage;
use rten::Model;
use rten_tensor::prelude::*;
use rten_tensor::NdTensor;

const REC_H: usize = 48; // PP-OCRv4 recognition input height
const DET_MAX_SIDE: u32 = 960; // cap the detection input's long side
const DET_BIN_THRESH: f32 = 0.3; // DBNet probability-map binarization threshold

/// Read an `emission_order.txt` sitting next to a recognizer: `visual` when the recognizer emits
/// the glyphs left to right (the engine must convert to logical order), `logical` when it already
/// emits reading order. `None` when the text says neither.
pub fn parse_emission_order(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "visual" => Some(true),
        "logical" => Some(false),
        _ => None,
    }
}

/// The writing system a recognizer was trained for. Auto script selection uses it to discard a
/// recognizer that is confidently reading a script it does not know (see [`select_candidate`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Script {
    Latin,
    Cyrillic,
    Arabic,
    Hebrew,
    /// Han ideographs plus the Japanese kana.
    Cjk,
    Hangul,
    Devanagari,
    Tamil,
    Telugu,
    Kannada,
    /// No gate: a recognizer registered through [`OcrEngine::add_rec`] /
    /// [`OcrEngine::add_rec_profiled`] competes on confidence alone, as before.
    Any,
}

impl Script {
    /// Whether `c` belongs to this script.
    pub fn contains(self, c: char) -> bool {
        let cp = c as u32;
        match self {
            Script::Any => true,
            // Basic Latin letters + Latin-1/Extended-A/B + Latin Extended Additional.
            Script::Latin => {
                c.is_ascii_alphabetic() || matches!(cp, 0x00C0..=0x024F | 0x1E00..=0x1EFF)
            }
            Script::Cyrillic => {
                matches!(cp, 0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F)
            }
            Script::Arabic => matches!(
                cp,
                0x0600..=0x06FF
                    | 0x0750..=0x077F
                    | 0x08A0..=0x08FF
                    | 0xFB50..=0xFDFF
                    | 0xFE70..=0xFEFF
            ),
            Script::Hebrew => matches!(cp, 0x0590..=0x05FF | 0xFB1D..=0xFB4F),
            Script::Cjk => matches!(
                cp,
                0x3040..=0x30FF
                    | 0x3400..=0x4DBF
                    | 0x4E00..=0x9FFF
                    | 0xF900..=0xFAFF
                    | 0x20000..=0x2FA1F
            ),
            Script::Hangul => matches!(
                cp,
                0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF
            ),
            Script::Devanagari => matches!(cp, 0x0900..=0x097F | 0xA8E0..=0xA8FF),
            Script::Tamil => matches!(cp, 0x0B80..=0x0BFF),
            Script::Telugu => matches!(cp, 0x0C00..=0x0C7F),
            Script::Kannada => matches!(cp, 0x0C80..=0x0CFF),
        }
    }
}

/// Minimum share of a line's alphabetic characters that must belong to a recognizer's OWN script
/// for that recognizer to compete in auto script selection. Digits and punctuation never count,
/// so a line of pure figures stays readable by every model.
pub const NATIVE_SCRIPT_MIN_RATIO: f32 = 0.5;

/// Share of `text`'s alphabetic characters that belong to `script` (`0.0` when `text` carries no
/// letter at all).
pub fn native_script_ratio(text: &str, script: Script) -> f32 {
    let (mut letters, mut native) = (0u32, 0u32);
    for c in text.chars() {
        if !c.is_alphabetic() {
            continue;
        }
        letters += 1;
        if script.contains(c) {
            native += 1;
        }
    }
    if letters == 0 {
        0.0
    } else {
        native as f32 / letters as f32
    }
}

/// What one recognizer read for a line, as auto script selection sees it.
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    /// Recognizer name (`RecModel::name`).
    pub model: &'a str,
    /// The decoded line.
    pub text: &'a str,
    /// Confidence reported by the decoder.
    pub confidence: f32,
    /// The recognizer's own script.
    pub script: Script,
}

/// Pick the recognizer whose reading wins auto script selection. Returns the index of the winner
/// in `cands`, or `None` when there is no candidate.
///
/// A recognizer only competes when at least [`NATIVE_SCRIPT_MIN_RATIO`] of the letters it read
/// belong to its OWN script: measured on a French scan, our Hebrew CRNN — confidently reading
/// Latin gibberish at a logit-scale score — won every line and took the page's word recall from
/// 86 % down to 1.5 %. A recognizer declared [`Script::Any`] is never gated.
///
/// When nothing read its own script the line carries no letter at all — a row of figures. The
/// Latin-script recognizers are the ones trained on digits (measured on a Hebrew payslip: `en`
/// reads 86 % of the figures where the Hebrew model reads 31 %), so they take such a line; with
/// no Latin-script candidate the most confident reading stands, so a line is never dropped.
pub fn select_candidate(cands: &[Candidate<'_>]) -> Option<usize> {
    let rank = |c: &Candidate<'_>| {
        if c.confidence.is_finite() {
            c.confidence
        } else {
            f32::NEG_INFINITY
        }
    };
    let best_where = |accept: &dyn Fn(&Candidate<'_>) -> bool| {
        cands
            .iter()
            .enumerate()
            .filter(|(_, c)| accept(c))
            .max_by(|a, b| rank(a.1).total_cmp(&rank(b.1)))
            .map(|(i, _)| i)
    };
    best_where(&|c| {
        c.script == Script::Any || native_script_ratio(c.text, c.script) >= NATIVE_SCRIPT_MIN_RATIO
    })
    .or_else(|| best_where(&|c| c.script == Script::Latin && !c.text.trim().is_empty()))
    .or_else(|| best_where(&|_| true))
}

/// Direction class of one CTC token, for [`visual_to_logical`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BidiClass {
    /// A letter of a left-to-right script.
    Ltr,
    /// A letter of a right-to-left script (Hebrew, Arabic).
    Rtl,
    /// A digit.
    Number,
    /// Punctuation, whitespace, anything else.
    Neutral,
}

fn bidi_class(token: &str) -> BidiClass {
    match token.chars().next() {
        None => BidiClass::Neutral,
        Some(c) if Script::Hebrew.contains(c) || Script::Arabic.contains(c) => BidiClass::Rtl,
        Some(c) if c.is_alphabetic() => BidiClass::Ltr,
        Some(c) if c.is_alphanumeric() => BidiClass::Number,
        _ => BidiClass::Neutral,
    }
}

/// Put a right-to-left line the recognizer emitted in **visual** order (left to right) back into
/// logical reading order.
///
/// The bidi algorithm lays a right-to-left line out right to left, but it keeps every
/// left-to-right run — digits, Latin words — in its own order inside that line. Reversing the
/// whole line therefore mirrors those runs: measured on Arabic scans, a date came back as `6202`
/// for `2026` and a number as `65.432,1` for `1,234.56`. So the runs are restored first, then the
/// line is reversed as a whole. The run rules follow UAX#9 W4 (a separator between two numbers
/// joins them), W7 (a number preceded by a letter becomes a letter) and N1/N2 (neutrals take the
/// direction of the strong text around them, else the line's own right-to-left direction).
pub fn visual_to_logical<'a>(tokens: &[&'a str]) -> Vec<&'a str> {
    let n = tokens.len();
    let mut cls: Vec<BidiClass> = tokens.iter().map(|t| bidi_class(t)).collect();

    // W4 — a single separator between two numbers belongs to the number.
    for i in 1..n.saturating_sub(1) {
        if cls[i] == BidiClass::Neutral
            && cls[i - 1] == BidiClass::Number
            && cls[i + 1] == BidiClass::Number
        {
            let single = tokens[i].chars().count() == 1;
            let blank = tokens[i].chars().next().is_some_and(char::is_whitespace);
            if single && !blank {
                cls[i] = BidiClass::Number;
            }
        }
    }
    // W7 — a number preceded by a letter (over neutrals) becomes a letter.
    for i in 0..n {
        if cls[i] != BidiClass::Number {
            continue;
        }
        let mut j = i;
        while j > 0 && cls[j - 1] == BidiClass::Neutral {
            j -= 1;
        }
        if j > 0 && cls[j - 1] == BidiClass::Ltr {
            cls[i] = BidiClass::Ltr;
        }
    }
    // Left-to-right runs: letters, numbers, and the neutrals that sit between two of them.
    let mut ltr: Vec<bool> = cls
        .iter()
        .map(|c| matches!(c, BidiClass::Ltr | BidiClass::Number))
        .collect();
    let mut i = 0;
    while i < n {
        if cls[i] != BidiClass::Neutral {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && cls[i] == BidiClass::Neutral {
            i += 1;
        }
        let strong = |c: Option<BidiClass>| match c {
            Some(BidiClass::Ltr) => Some(true),
            Some(BidiClass::Rtl) | Some(BidiClass::Number) => Some(false),
            _ => None,
        };
        let before = if start > 0 {
            Some(cls[start - 1])
        } else {
            None
        };
        let after = if i < n { Some(cls[i]) } else { None };
        let joins = strong(before) == Some(true) && strong(after) == Some(true);
        for slot in ltr.iter_mut().take(i).skip(start) {
            *slot = joins;
        }
    }

    let mut out: Vec<&str> = tokens.to_vec();
    let mut i = 0;
    while i < n {
        if ltr[i] {
            let start = i;
            while i < n && ltr[i] {
                i += 1;
            }
            out[start..i].reverse();
        } else {
            i += 1;
        }
    }
    out.reverse();
    out
}

/// Decode one CTC output tensor (`[1, T, C]`) into its text plus a **probability-scale**
/// confidence (mean per-step max probability, in `[0, 1]`). Reverses the token sequence for RTL
/// recognizers (the model emits visual L→R order).
///
/// PaddleOCR recognizers emit a probability distribution per step, but a hand-trained CRNN emits
/// raw logits — reading both as-is made a logit-scale model win every line of an auto-selected
/// page, and broke the service's `confidence ∈ [0, 1]` contract. The scale is read off the tensor
/// itself: values all inside `[0, 1]` are a distribution, anything else is softmaxed.
pub fn ctc_decode(
    logits: &NdTensor<f32, 3>,
    chars: &[String],
    blank: usize,
    rtl: bool,
) -> (String, f32) {
    let (t_len, n_cls) = (logits.shape()[1], logits.shape()[2]);
    let probability_scale = (0..t_len).all(|t| {
        (0..n_cls).all(|c| {
            let v = logits[[0, t, c]];
            (0.0..=1.0).contains(&v)
        })
    });
    let mut prev = usize::MAX;
    let (mut chars_out, mut conf_sum) = (Vec::<&str>::new(), 0f32);
    for t in 0..t_len {
        let (mut bi, mut bv) = (0usize, f32::NEG_INFINITY);
        for c in 0..n_cls {
            let v = logits[[0, t, c]];
            if v > bv {
                (bv, bi) = (v, c);
            }
        }
        let step = if probability_scale {
            bv
        } else {
            // Max softmax probability, summed stably around the argmax.
            let mut sum_exp = 0f32;
            for c in 0..n_cls {
                sum_exp += (logits[[0, t, c]] - bv).exp();
            }
            if sum_exp.is_finite() && sum_exp > 0.0 {
                1.0 / sum_exp
            } else {
                0.0
            }
        };
        conf_sum += if step.is_finite() { step } else { 0.0 };
        if bi != prev && bi != blank {
            if let Some(ch) = chars.get(bi) {
                chars_out.push(ch);
            }
        }
        prev = bi;
    }
    if rtl {
        chars_out = visual_to_logical(&chars_out);
    }
    let conf = conf_sum / t_len.max(1) as f32;
    (
        chars_out.concat(),
        if conf.is_finite() {
            conf.clamp(0.0, 1.0)
        } else {
            0.0
        },
    )
}

/// Language manifest: (display name, models-dir subdirectory, RTL?, input profile, script).
/// PaddleOCR PP-OCRv3/v4 rec models (shared DBNet detector) + our own Hebrew model (PaddleOCR has
/// none) + our own Latin/Cyrillic/Greek handwriting recognizer (grayscale H32 CRNN). One DBNet
/// detector covers every script; only the recognizer + dict (+ input profile) vary.
pub const REC_MODELS: &[(&str, &str, bool, Profile, Script)] = &[
    (
        "ar",
        "arabic_PP-OCRv3_rec",
        true,
        Profile::PaddleStd,
        Script::Arabic,
    ),
    // Hebrew — our model. NOT reversed: measured against the shipped weights
    // (`ronylicha/gigapdf-ocr-hebrew`), the recognizer already emits LOGICAL order, so the
    // visual→logical conversion turned every Hebrew line into visual order (19 of 51 lines of a
    // real Israeli tax form read better reversed). Those weights were trained on images whose
    // glyph order was already logical, so the model had to learn a whole-line reversal. A model
    // retrained with `tools/train_hebrew.py` now sees the line as a scan shows it and emits
    // VISUAL order: it ships an `emission_order.txt` saying so, which `load_models_dir` reads —
    // otherwise set `true` here.
    ("he", "hebrew", false, Profile::PaddleStd, Script::Hebrew),
    (
        "zh",
        "ch_PP-OCRv4_rec",
        false,
        Profile::PaddleStd,
        Script::Cjk,
    ),
    (
        "zh_tw",
        "chinese_cht_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Cjk,
    ),
    (
        "cyrillic",
        "cyrillic_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Cyrillic,
    ),
    (
        "devanagari",
        "devanagari_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Devanagari,
    ),
    (
        "en",
        "en_PP-OCRv4_rec",
        false,
        Profile::PaddleStd,
        Script::Latin,
    ),
    (
        "ja",
        "japan_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Cjk,
    ),
    (
        "kn",
        "ka_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Kannada,
    ),
    (
        "ko",
        "korean_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Hangul,
    ),
    (
        "latin",
        "latin_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Latin,
    ),
    (
        "ta",
        "ta_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Tamil,
    ),
    (
        "te",
        "te_PP-OCRv3_rec",
        false,
        Profile::PaddleStd,
        Script::Telugu,
    ),
    // Our Latin/Cyrillic/Greek handwriting CRNN (tools/train_handwriting.py) — grayscale H32.
    (
        "latin_hw",
        "latin_hw",
        false,
        Profile::Gray32,
        Script::Latin,
    ),
];

/// Recognizer input/output convention. PaddleOCR: RGB H48, CTC blank-first, dict = `[blank]+chars+[space]`.
/// Gray32: our handwriting CRNN — grayscale H32 ink image at its NATURAL (dynamic) width, CTC
/// blank-last over a direct alphabet. (Standard `nn.LSTM` → dynamic-width ONNX, so no padding.)
#[derive(Clone, Copy, PartialEq)]
pub enum Profile {
    PaddleStd,
    Gray32,
}

const GRAY_H: usize = 32; // grayscale handwriting-recognizer strip height (width is dynamic)

/// Name of the bundled handwriting recognizer. Pass to [`OcrEngine::recognize_page_with`] /
/// [`OcrEngine::recognize_line_with`], or use [`OcrEngine::recognize_page_handwriting`].
/// Handwriting is **opt-in** (not in auto script selection) — call it when the input is known
/// to be handwritten.
pub const HANDWRITING_MODEL: &str = "latin_hw";

/// An axis-aligned text box in original-image pixel coordinates.
#[derive(Clone, Copy, Debug)]
pub struct BBox {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

/// One recognized line: its box, decoded text, mean per-step confidence (a probability in
/// `[0, 1]`), and which rec model won.
#[derive(Clone, Debug)]
pub struct Line {
    pub bbox: BBox,
    pub text: String,
    pub confidence: f32,
    pub model: String,
}

/// A recognized word/line mapped back to **PDF user space** (bottom-left origin, Y up) — the
/// host can overlay it or stamp an invisible text layer to make a scan searchable.
#[derive(Clone, Debug)]
pub struct OcrWord {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub confidence: f32,
    pub model: String,
}

/// A loaded recognition model: CTC charlist, blank index, input profile, RTL flag.
pub struct RecModel {
    pub name: String,
    model: Model,
    /// `chars[i]` is the char for output class `i` (the blank class maps to nothing).
    chars: Vec<String>,
    /// CTC blank class index (0 for PaddleStd, `chars.len()` for Gray32).
    blank: usize,
    profile: Profile,
    /// True for RTL scripts — the CTC output is in visual L→R order, so we reverse to logical.
    pub rtl: bool,
    /// The script this recognizer was trained for — gates it in auto script selection.
    pub script: Script,
}

/// Indices of `boxes` in reading order: column by column (left to right), top to bottom inside a
/// column, left to right inside a visual row.
///
/// A page is split into columns when a vertical band that almost no box crosses separates
/// groups of comparable size — a gutter. Rows are formed by vertical overlap, never by a fixed
/// pixel bucket, so a line stays a line whatever its height. A box that crosses a gutter (a
/// full-width title, a banner, a figure) is read **where it stands**: the columns above it
/// first, then the box, then the columns below it. Measured on a real two-column paper, the
/// previous `(y0 / 10, x0)` order interleaved the columns on 79 of 101 lines.
pub fn reading_order(boxes: &[BBox]) -> Vec<usize> {
    if boxes.len() < 2 {
        return (0..boxes.len()).collect();
    }
    let mut skip = vec![false; boxes.len()];
    let mut gutters = find_gutters(boxes, &skip);
    if gutters.is_empty() {
        // Boxes much wider than a typical line (a full-width title, a banner, a footer) hide the
        // gutter they all cross: look for it without them.
        let mut widths: Vec<u32> = boxes.iter().map(|b| b.x1.saturating_sub(b.x0)).collect();
        widths.sort_unstable();
        let median = widths[widths.len() / 2].max(1);
        for (i, b) in boxes.iter().enumerate() {
            if b.x1.saturating_sub(b.x0) > median.saturating_mul(2) {
                skip[i] = true;
            }
        }
        gutters = find_gutters(boxes, &skip);
    }
    if gutters.is_empty() {
        return order_rows(boxes, (0..boxes.len()).collect());
    }

    // A box that crosses a gutter is full width; everything else belongs to the column its
    // centre falls in.
    let mut spanning: Vec<usize> = Vec::new();
    let mut bands: Vec<Vec<usize>> = vec![Vec::new(); gutters.len() + 1];
    for (i, b) in boxes.iter().enumerate() {
        if gutters.iter().any(|g| b.x0 < g.0 && b.x1 > g.1) {
            spanning.push(i);
            continue;
        }
        let cx = (f64::from(b.x0) + f64::from(b.x1)) / 2.0;
        let band = gutters
            .iter()
            .filter(|g| cx >= (f64::from(g.0) + f64::from(g.1)) / 2.0)
            .count();
        bands[band].push(i);
    }

    let min_band = (boxes.len() / 10).max(2);
    if bands.len() > 4 || bands.iter().any(|b| b.len() < min_band) {
        return order_rows(boxes, (0..boxes.len()).collect());
    }
    let rows: Vec<Vec<Vec<usize>>> = bands
        .iter()
        .map(|band| row_groups(boxes, band.clone()))
        .collect();
    // A column of running text holds one line per row; a grid of cells (a table, a form) does
    // not, and a table must keep reading row by row. Measured: 98 % single-box rows on a real
    // two-column paper, 10 % on the first band of a payslip table.
    let text_like = rows.iter().all(|band_rows| {
        !band_rows.is_empty()
            && band_rows.iter().filter(|r| r.len() == 1).count() * 5 >= band_rows.len() * 4
    });
    if !text_like {
        return order_rows(boxes, (0..boxes.len()).collect());
    }

    spanning.sort_by_key(|&i| (boxes[i].y0, boxes[i].x0));
    let row_centre = |row: &Vec<usize>| -> f64 {
        let (mut lo, mut hi) = (u32::MAX, 0u32);
        for &i in row {
            lo = lo.min(boxes[i].y0);
            hi = hi.max(boxes[i].y1);
        }
        (f64::from(lo) + f64::from(hi)) / 2.0
    };
    let mut out = Vec::with_capacity(boxes.len());
    let mut next = vec![0usize; rows.len()];
    for s in spanning {
        let top = f64::from(boxes[s].y0);
        for (b, band_rows) in rows.iter().enumerate() {
            while next[b] < band_rows.len() && row_centre(&band_rows[next[b]]) < top {
                out.extend(band_rows[next[b]].iter().copied());
                next[b] += 1;
            }
        }
        out.push(s);
    }
    for (b, band_rows) in rows.iter().enumerate() {
        while next[b] < band_rows.len() {
            out.extend(band_rows[next[b]].iter().copied());
            next[b] += 1;
        }
    }
    out
}

/// Vertical bands that almost no box crosses, at least as wide as a line is tall and strictly
/// inside the text extent — the gutters between columns. Boxes flagged in `skip` are left out,
/// so a caller can look for a gutter without the full-width blocks that cross it.
fn find_gutters(boxes: &[BBox], skip: &[bool]) -> Vec<(u32, u32)> {
    let kept: Vec<&BBox> = boxes
        .iter()
        .zip(skip)
        .filter(|(_, s)| !**s)
        .map(|(b, _)| b)
        .collect();
    if kept.len() < 2 {
        return Vec::new();
    }
    let xmin = kept.iter().map(|b| b.x0).min().unwrap_or(0);
    let xmax = kept.iter().map(|b| b.x1).max().unwrap_or(0);
    if xmax <= xmin.saturating_add(2) {
        return Vec::new();
    }
    let mut heights: Vec<u32> = kept
        .iter()
        .map(|b| b.y1.saturating_sub(b.y0).max(1))
        .collect();
    heights.sort_unstable();
    let min_width = heights[heights.len() / 2].max(8);
    // Up to 5 % of the boxes may cross a gutter.
    let tol = (kept.len() / 20).max(1) as u32;
    let width = (xmax - xmin) as usize + 1;
    let mut cover = vec![0u32; width];
    for b in &kept {
        let start = (b.x0 - xmin) as usize;
        let end = ((b.x1 - xmin) as usize).min(width - 1);
        for c in cover.iter_mut().take(end + 1).skip(start) {
            *c += 1;
        }
    }
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut start = None;
    for (i, &c) in cover.iter().enumerate() {
        if c <= tol {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            runs.push((s, i));
        }
    }
    if let Some(s) = start {
        runs.push((s, width));
    }
    runs.into_iter()
        .filter(|(s, e)| *s > 2 && *e + 2 < width && (*e - *s) as u32 >= min_width)
        .map(|(s, e)| (xmin + s as u32, xmin + e as u32))
        .collect()
}

/// Order `idx` (one column's boxes) top to bottom, grouping boxes that overlap vertically into
/// rows and reading each row left to right.
fn order_rows(boxes: &[BBox], idx: Vec<usize>) -> Vec<usize> {
    let mut out = Vec::with_capacity(idx.len());
    for mut row in row_groups(boxes, idx) {
        row.sort_by_key(|&i| (boxes[i].x0, boxes[i].y0));
        out.extend(row);
    }
    out
}

/// Group `idx` into visual rows (top to bottom), each row holding the boxes that overlap
/// vertically on more than half of the smaller height.
fn row_groups(boxes: &[BBox], mut idx: Vec<usize>) -> Vec<Vec<usize>> {
    if idx.len() < 2 {
        return if idx.is_empty() {
            Vec::new()
        } else {
            vec![idx]
        };
    }
    idx.sort_by_key(|&i| ((boxes[i].y0 + boxes[i].y1) / 2, boxes[i].x0));
    let mut rows: Vec<(u32, u32, Vec<usize>)> = Vec::new();
    for i in idx {
        let b = &boxes[i];
        let bh = b.y1.saturating_sub(b.y0).max(1);
        let mut placed = false;
        for row in rows.iter_mut() {
            let rh = row.1.saturating_sub(row.0).max(1);
            let overlap = row.1.min(b.y1).saturating_sub(row.0.max(b.y0));
            // Same row when the boxes overlap on more than half of the smaller height.
            if u64::from(overlap) * 2 > u64::from(rh.min(bh)) {
                row.0 = row.0.min(b.y0);
                row.1 = row.1.max(b.y1);
                row.2.push(i);
                placed = true;
                break;
            }
        }
        if !placed {
            rows.push((b.y0, b.y1, vec![i]));
        }
    }
    rows.sort_by_key(|r| (r.0, r.1));
    rows.into_iter().map(|r| r.2).collect()
}

/// A shared (language-agnostic) DBNet detector plus one or more recognition models. With several
/// recs loaded, lines are routed by **script-gated confidence selection** (see
/// [`select_candidate`]): the most confident recognizer among those that read their own script.
pub struct OcrEngine {
    det: Model,
    recs: Vec<RecModel>,
}

fn load_charlist(
    dict: impl AsRef<Path>,
    profile: Profile,
) -> Result<(Vec<String>, usize), Box<dyn std::error::Error>> {
    let raw = std::fs::read_to_string(dict)?;
    match profile {
        Profile::PaddleStd => {
            // CTC: index 0 = blank, 1..=N = dict chars, last = space (use_space_char).
            let mut chars = Vec::with_capacity(raw.lines().count() + 2);
            chars.push(String::new());
            chars.extend(raw.lines().map(str::to_string));
            chars.push(" ".to_string());
            Ok((chars, 0))
        }
        Profile::Gray32 => {
            // Handwriting CRNN: dict IS the alphabet (idx i → char), blank = len(alphabet) = last.
            let chars: Vec<String> = raw.lines().map(str::to_string).collect();
            let blank = chars.len();
            Ok((chars, blank))
        }
    }
}

impl OcrEngine {
    /// Build an engine with only the (shared) detection model; add rec models with `add_rec`.
    pub fn new(det: impl AsRef<Path>) -> Result<OcrEngine, Box<dyn std::error::Error>> {
        Ok(OcrEngine {
            det: Model::load_file(det.as_ref())?,
            recs: Vec::new(),
        })
    }

    /// Register a PaddleOCR-convention recognition model (RGB H48) under `name`.
    pub fn add_rec(
        &mut self,
        name: impl Into<String>,
        rec: impl AsRef<Path>,
        dict: impl AsRef<Path>,
        rtl: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.add_rec_profiled(name, rec, dict, rtl, Profile::PaddleStd)
    }

    /// Register a recognition model with an explicit input [`Profile`]. The model competes in auto
    /// script selection on confidence alone ([`Script::Any`]); use [`OcrEngine::add_rec_scripted`]
    /// to declare the script it was trained for.
    pub fn add_rec_profiled(
        &mut self,
        name: impl Into<String>,
        rec: impl AsRef<Path>,
        dict: impl AsRef<Path>,
        rtl: bool,
        profile: Profile,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.add_rec_scripted(name, rec, dict, rtl, profile, Script::Any)
    }

    /// Register a recognition model with an explicit input [`Profile`] and [`Script`].
    pub fn add_rec_scripted(
        &mut self,
        name: impl Into<String>,
        rec: impl AsRef<Path>,
        dict: impl AsRef<Path>,
        rtl: bool,
        profile: Profile,
        script: Script,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (chars, blank) = load_charlist(dict, profile)?;
        self.recs.push(RecModel {
            name: name.into(),
            model: Model::load_file(rec.as_ref())?,
            chars,
            blank,
            profile,
            rtl,
            script,
        });
        Ok(())
    }

    /// Load a whole models directory laid out as `det.rten` + `<subdir>/{model.rten,dict.txt}`
    /// per [`REC_MODELS`]. Missing languages are skipped, so any available subset works.
    pub fn load_models_dir(dir: impl AsRef<Path>) -> Result<OcrEngine, Box<dyn std::error::Error>> {
        let dir = dir.as_ref();
        let mut e = OcrEngine::new(dir.join("det.rten"))?;
        for (name, subdir, rtl, profile, script) in REC_MODELS {
            let rec = dir.join(subdir).join("model.rten");
            let dict = dir.join(subdir).join("dict.txt");
            if rec.exists() && dict.exists() {
                // A recognizer may declare the order it emits next to its weights; the manifest
                // default only applies when it does not.
                let declared = std::fs::read_to_string(dir.join(subdir).join("emission_order.txt"))
                    .ok()
                    .and_then(|text| parse_emission_order(&text));
                e.add_rec_scripted(
                    *name,
                    rec,
                    dict,
                    declared.unwrap_or(*rtl),
                    *profile,
                    *script,
                )?;
            }
        }
        if e.recs.is_empty() {
            return Err("no recognition models found in models dir".into());
        }
        Ok(e)
    }

    /// Number of loaded recognition models.
    pub fn rec_count(&self) -> usize {
        self.recs.len()
    }

    /// Names of the loaded recognition models (e.g. `["latin","cyrillic","ar",…]`) — for a
    /// host availability/language probe (the persistent `ocr_serve` `/health` endpoint).
    pub fn rec_names(&self) -> Vec<String> {
        self.recs.iter().map(|m| m.name.clone()).collect()
    }

    /// Convenience: detector + a single LTR recognition model (back-compat with the probes).
    pub fn load(
        det: impl AsRef<Path>,
        rec: impl AsRef<Path>,
        dict: impl AsRef<Path>,
    ) -> Result<OcrEngine, Box<dyn std::error::Error>> {
        let mut e = OcrEngine::new(det)?;
        e.add_rec("default", rec, dict, false)?;
        Ok(e)
    }

    /// Full page → recognized lines (detect, recognize each via best-confidence rec, reading order).
    pub fn recognize_page(&self, img: &RgbImage) -> Result<Vec<Line>, Box<dyn std::error::Error>> {
        let detected = self.detect(img)?;
        let boxes: Vec<BBox> = reading_order(&detected)
            .into_iter()
            .map(|i| detected[i])
            .collect();
        let mut out = Vec::with_capacity(boxes.len());
        for b in boxes {
            let crop =
                image::imageops::crop_imm(img, b.x0, b.y0, b.x1 - b.x0, b.y1 - b.y0).to_image();
            let (text, confidence, model) = self.recognize_line_auto(&crop)?;
            let text = if model == "he" {
                self.reread_mixed_hebrew_line(img, b, &text)?
            } else {
                text
            };
            if !text.trim().is_empty() {
                out.push(Line {
                    bbox: b,
                    text,
                    confidence,
                    model,
                });
            }
        }
        Ok(out)
    }

    /// OCR a **PDF page** end-to-end: rasterize it at `scale` via `gigapdf-core`, recognize every
    /// line, and map the boxes back to **PDF user space** (bottom-left origin). Replaces the old
    /// `Document::ocr_page`, now powered by the RTen + PaddleOCR engine. `scale ≥ 2` for small text.
    pub fn ocr_pdf_page(
        &self,
        doc: &Document,
        page: u32,
        scale: f64,
    ) -> Result<Vec<OcrWord>, Box<dyn std::error::Error>> {
        let png = doc
            .render_page(page, scale)
            .map_err(|e| format!("render_page: {e:?}"))?;
        let img = image::load_from_memory(&png)?.to_rgb8();
        let (_pw, ph, _rot) = doc
            .page_info(page)
            .map_err(|e| format!("page_info: {e:?}"))?;
        let s = scale.max(0.01);
        Ok(self
            .recognize_page(&img)?
            .into_iter()
            .map(|l| OcrWord {
                // Raster pixels (top-left origin) → PDF user space (bottom-left, Y up).
                x: l.bbox.x0 as f64 / s,
                y: ph - l.bbox.y1 as f64 / s,
                width: (l.bbox.x1 - l.bbox.x0) as f64 / s,
                height: (l.bbox.y1 - l.bbox.y0) as f64 / s,
                text: l.text,
                confidence: l.confidence,
                model: l.model,
            })
            .collect())
    }

    /// OCR a PDF page → plain text (one line per recognized region, reading order).
    pub fn ocr_pdf_page_text(
        &self,
        doc: &Document,
        page: u32,
        scale: f64,
    ) -> Result<String, Box<dyn std::error::Error>> {
        Ok(self
            .ocr_pdf_page(doc, page, scale)?
            .into_iter()
            .map(|w| w.text)
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// Recognize one cropped line, auto-selecting the rec model with the highest confidence.
    pub fn recognize_line_auto(
        &self,
        line: &RgbImage,
    ) -> Result<(String, f32, String), Box<dyn std::error::Error>> {
        // Only PaddleStd (printed) recognizers compete by confidence. Legacy handwriting models
        // are overconfident on out-of-domain input, so they are opt-in via `recognize_*_with`
        // (the caller selects them when the input is known to be handwriting) — matching how the
        // old engine required the host to explicitly load the HW model.
        let mut readings: Vec<(String, f32, &RecModel)> = Vec::new();
        for m in self.recs.iter().filter(|m| m.profile == Profile::PaddleStd) {
            let (text, conf) = self.decode(m, line)?;
            readings.push((text, conf, m));
        }
        if readings.is_empty() {
            return Ok((String::new(), 0.0, String::new()));
        }
        let cands: Vec<Candidate<'_>> = readings
            .iter()
            .map(|(text, conf, m)| Candidate {
                model: m.name.as_str(),
                text: text.as_str(),
                confidence: *conf,
                script: m.script,
            })
            .collect();
        let pick = select_candidate(&cands).unwrap_or(0);
        let (text, conf, m) = &readings[pick];
        Ok((text.clone(), conf.max(0.0), m.name.clone()))
    }

    /// Recognize one cropped line with a SPECIFIC recognizer by name (e.g. `"latin_hw"` for
    /// handwriting). Returns `None` if no recognizer with that name is loaded.
    pub fn recognize_line_with(
        &self,
        line: &RgbImage,
        model: &str,
    ) -> Result<Option<(String, f32)>, Box<dyn std::error::Error>> {
        match self.recs.iter().find(|m| m.name == model) {
            Some(m) => Ok(Some(self.decode(m, line)?)),
            None => Ok(None),
        }
    }

    /// Full page recognized with a SPECIFIC recognizer (e.g. handwriting `"latin_hw"`), bypassing
    /// auto script selection. Returns an error if the named recognizer isn't loaded.
    pub fn recognize_page_with(
        &self,
        img: &RgbImage,
        model: &str,
    ) -> Result<Vec<Line>, Box<dyn std::error::Error>> {
        if !self.recs.iter().any(|m| m.name == model) {
            return Err(format!("recognizer '{model}' not loaded").into());
        }
        let detected = self.detect(img)?;
        let boxes: Vec<BBox> = reading_order(&detected)
            .into_iter()
            .map(|i| detected[i])
            .collect();
        let mut out = Vec::with_capacity(boxes.len());
        for b in boxes {
            let crop =
                image::imageops::crop_imm(img, b.x0, b.y0, b.x1 - b.x0, b.y1 - b.y0).to_image();
            if let Some((text, confidence)) = self.recognize_line_with(&crop, model)? {
                if !text.trim().is_empty() {
                    out.push(Line {
                        bbox: b,
                        text,
                        confidence,
                        model: model.to_string(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Convenience: OCR a page with the **handwriting** recognizer ([`HANDWRITING_MODEL`]).
    /// Errors if the handwriting model isn't loaded in this models dir.
    pub fn recognize_page_handwriting(
        &self,
        img: &RgbImage,
    ) -> Result<Vec<Line>, Box<dyn std::error::Error>> {
        self.recognize_page_with(img, HANDWRITING_MODEL)
    }

    /// Whether the handwriting recognizer ([`HANDWRITING_MODEL`]) is loaded.
    pub fn has_handwriting(&self) -> bool {
        self.recs.iter().any(|m| m.name == HANDWRITING_MODEL)
    }

    fn reread_mixed_hebrew_line(
        &self,
        page: &RgbImage,
        bbox: BBox,
        text: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let has_hebrew = text.chars().any(|c| Script::Hebrew.contains(c));
        let has_ltr = text.chars().any(|c| {
            c.is_alphanumeric() && !Script::Hebrew.contains(c) && !Script::Arabic.contains(c)
        });
        let latin = self
            .recs
            .iter()
            .find(|m| m.name == "latin" && m.profile == Profile::PaddleStd);
        let Some(latin) = latin else {
            return Ok(text.to_string());
        };
        if !has_hebrew || !has_ltr {
            return Ok(text.to_string());
        }

        let line =
            image::imageops::crop_imm(page, bbox.x0, bbox.y0, bbox.x1 - bbox.x0, bbox.y1 - bbox.y0)
                .to_image();
        let mut zones = Vec::new();
        for group in mixed::digit_shaped_groups(&line) {
            let x0 = (bbox.x0 + group.x0).saturating_sub(16);
            let y0 = (bbox.y0 + group.y0).saturating_sub(16);
            let x1 = (bbox.x1 + 16).min(page.width());
            let y1 = (bbox.y1 + 16).min(page.height());
            let x1 = (bbox.x0 + group.x1 + 17).min(x1);
            let y1 = (bbox.y0 + group.y1 + 17).min(y1);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let crop = image::imageops::crop_imm(page, x0, y0, x1 - x0, y1 - y0).to_image();
            let readings = self.recognize_page_with(&crop, &latin.name)?;
            let confidence = readings
                .iter()
                .map(|line| line.confidence)
                .fold(0.0, f32::max);
            let text = readings
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            zones.push(mixed::NumericZone {
                components: group.components,
                text,
                confidence,
            });
        }
        Ok(mixed::merge_numeric_zones(text, &zones))
    }

    /// Run one rec model on a cropped line → (text, mean confidence). Reverses RTL output to logical.
    fn decode(
        &self,
        m: &RecModel,
        line: &RgbImage,
    ) -> Result<(String, f32), Box<dyn std::error::Error>> {
        let (w0, h0) = (line.width().max(1) as f32, line.height().max(1) as f32);
        // Preprocess per input profile.
        let input: NdTensor<f32, 4> = match m.profile {
            Profile::PaddleStd => {
                // RGB, height 48, normalize (px/255 − 0.5)/0.5, [1,3,48,W] (dynamic width).
                let new_w = ((REC_H as f32) * w0 / h0).round().max(1.0) as u32;
                let resized =
                    image::imageops::resize(line, new_w, REC_H as u32, FilterType::Triangle);
                let w = new_w as usize;
                let mut data = vec![0f32; 3 * REC_H * w];
                for y in 0..REC_H {
                    for x in 0..w {
                        let px = resized.get_pixel(x as u32, y as u32);
                        for c in 0..3 {
                            data[c * REC_H * w + y * w + x] = (px[c] as f32 / 255.0 - 0.5) / 0.5;
                        }
                    }
                }
                NdTensor::from_data([1, 3, REC_H, w], data)
            }
            Profile::Gray32 => {
                // Handwriting CRNN: ink = 1 − gray (dark text → 1), TIGHT-CROP to the ink bounding
                // box, resize to height 32 at its NATURAL width (the standard-LSTM ONNX is dynamic
                // — no padding, so the backward pass sees the real line end). bg = 0.
                let (lw, lh) = (line.width() as usize, line.height() as usize);
                let ink = |px: &image::Rgb<u8>| {
                    1.0 - (px[0] as f32 + px[1] as f32 + px[2] as f32) / 3.0 / 255.0
                };
                let (mut x0, mut y0, mut x1, mut y1) = (lw, lh, 0usize, 0usize);
                for y in 0..lh {
                    for x in 0..lw {
                        if ink(line.get_pixel(x as u32, y as u32)) > 0.16 {
                            x0 = x0.min(x);
                            y0 = y0.min(y);
                            x1 = x1.max(x);
                            y1 = y1.max(y);
                        }
                    }
                }
                // Fallback to the full crop if no ink found.
                let (cx, cy, cw, ch) = if x1 >= x0 && y1 >= y0 {
                    (
                        x0 as u32,
                        y0 as u32,
                        (x1 - x0 + 1) as u32,
                        (y1 - y0 + 1) as u32,
                    )
                } else {
                    (0, 0, lw as u32, lh as u32)
                };
                let cropped = image::imageops::crop_imm(line, cx, cy, cw, ch).to_image();
                let w =
                    (((GRAY_H as f32) * cw as f32 / ch as f32).round().max(1.0) as usize).max(8);
                let resized = image::imageops::resize(
                    &cropped,
                    w as u32,
                    GRAY_H as u32,
                    FilterType::Triangle,
                );
                let mut data = vec![0f32; GRAY_H * w];
                for y in 0..GRAY_H {
                    for x in 0..w {
                        data[y * w + x] = ink(resized.get_pixel(x as u32, y as u32));
                    }
                }
                NdTensor::from_data([1, 1, GRAY_H, w], data)
            }
        };
        let logits: NdTensor<f32, 3> = m.model.run_one((&input).into(), None)?.try_into()?;
        Ok(ctc_decode(&logits, &m.chars, m.blank, m.rtl))
    }

    /// DBNet text detection → axis-aligned line boxes (original-image coords).
    pub fn detect(&self, img: &RgbImage) -> Result<Vec<BBox>, Box<dyn std::error::Error>> {
        let (ow, oh) = (img.width(), img.height());
        // Resize: long side ≤ DET_MAX_SIDE, both dims rounded to a multiple of 32.
        let ratio = (DET_MAX_SIDE as f32 / ow.max(oh) as f32).min(1.0);
        let round32 = |v: f32| ((v / 32.0).round().max(1.0) as u32) * 32;
        let (nw, nh) = (round32(ow as f32 * ratio), round32(oh as f32 * ratio));
        let resized = image::imageops::resize(img, nw, nh, FilterType::Triangle);
        // ImageNet normalization (PaddleOCR detection).
        const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
        const STD: [f32; 3] = [0.229, 0.224, 0.225];
        let (w, h) = (nw as usize, nh as usize);
        let mut data = vec![0f32; 3 * h * w];
        for y in 0..h {
            for x in 0..w {
                let px = resized.get_pixel(x as u32, y as u32);
                for c in 0..3 {
                    data[c * h * w + y * w + x] = (px[c] as f32 / 255.0 - MEAN[c]) / STD[c];
                }
            }
        }
        let input: NdTensor<f32, 4> = NdTensor::from_data([1, 3, h, w], data);
        let prob: NdTensor<f32, 4> = self.det.run_one((&input).into(), None)?.try_into()?;
        // prob shape [1,1,h,w] — binarize then connected-component boxes.
        let (ph, pw) = (prob.shape()[2], prob.shape()[3]);
        let mut bin = vec![false; ph * pw];
        for y in 0..ph {
            for x in 0..pw {
                bin[y * pw + x] = prob[[0, 0, y, x]] > DET_BIN_THRESH;
            }
        }
        // Scale prob-map coords back to the original image.
        let (sx, sy) = (ow as f32 / pw as f32, oh as f32 / ph as f32);
        let mut boxes = Vec::new();
        for (mut x0, mut y0, mut x1, mut y1) in connected_boxes(&bin, pw, ph) {
            // Unclip: DBNet shrinks regions, so expand by ~30% of box height.
            let pad = (((y1 - y0) as f32) * 0.3).round() as i32;
            x0 = (x0 as i32 - pad).max(0) as usize;
            y0 = (y0 as i32 - pad).max(0) as usize;
            x1 = ((x1 as i32 + pad) as usize).min(pw - 1);
            y1 = ((y1 as i32 + pad) as usize).min(ph - 1);
            let b = BBox {
                x0: (x0 as f32 * sx) as u32,
                y0: (y0 as f32 * sy) as u32,
                x1: ((x1 + 1) as f32 * sx).ceil().min(ow as f32) as u32,
                y1: ((y1 + 1) as f32 * sy).ceil().min(oh as f32) as u32,
            };
            if b.x1 > b.x0 + 2 && b.y1 > b.y0 + 2 {
                boxes.push(b);
            }
        }
        Ok(boxes)
    }
}

/// Connected components (4-connectivity) of a binary mask → their bounding boxes
/// `(x0,y0,x1,y1)` inclusive. Tiny components (< 6 px) are dropped as noise.
fn connected_boxes(bin: &[bool], w: usize, h: usize) -> Vec<(usize, usize, usize, usize)> {
    let mut seen = vec![false; w * h];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for sy in 0..h {
        for sx in 0..w {
            let s = sy * w + sx;
            if !bin[s] || seen[s] {
                continue;
            }
            let (mut x0, mut y0, mut x1, mut y1, mut n) = (sx, sy, sx, sy, 0usize);
            seen[s] = true;
            stack.push((sx, sy));
            while let Some((x, y)) = stack.pop() {
                n += 1;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                let mut push = |nx: usize, ny: usize, st: &mut Vec<(usize, usize)>| {
                    let i = ny * w + nx;
                    if bin[i] && !seen[i] {
                        seen[i] = true;
                        st.push((nx, ny));
                    }
                };
                if x > 0 {
                    push(x - 1, y, &mut stack);
                }
                if x + 1 < w {
                    push(x + 1, y, &mut stack);
                }
                if y > 0 {
                    push(x, y - 1, &mut stack);
                }
                if y + 1 < h {
                    push(x, y + 1, &mut stack);
                }
            }
            if n >= 6 {
                out.push((x0, y0, x1, y1));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// The measured defect: on a French scan the Hebrew recognizer won every line — it reports raw
    /// logits (~16) where the PaddleOCR models report probabilities (~0.95), and nothing checked
    /// that a recognizer actually read its own script.
    #[test]
    fn out_of_domain_recognizer_does_not_hijack_selection() {
        let cands = vec![
            Candidate {
                model: "he",
                text: "ERETSIMlM",
                confidence: 16.6,
                script: Script::Hebrew,
            },
            Candidate {
                model: "latin",
                text: "M/MME : BELOLO",
                confidence: 0.95,
                script: Script::Latin,
            },
        ];
        let pick = select_candidate(&cands).expect("a winner");
        assert_eq!(
            cands[pick].model, "latin",
            "a recognizer that read another script must not win, whatever its confidence"
        );
    }

    /// Our own CRNNs emit raw logits; the reported confidence must stay a probability so the
    /// service contract (`confidence` in [0, 1]) holds and models stay comparable.
    #[test]
    fn ctc_decode_reports_a_probability_for_raw_logit_models() {
        let logits = NdTensor::from_data([1, 2, 3], vec![15.0, 1.0, 0.5, 0.2, 16.0, 0.1]);
        let (text, conf) = ctc_decode(&logits, &chars(&["", "B", "C"]), 0, false);
        assert_eq!(text, "B");
        assert!(
            (0.0..=1.0).contains(&conf),
            "confidence must be a probability, got {conf}"
        );
    }

    /// A PaddleOCR recognizer already emits a distribution — it must be read as-is.
    #[test]
    fn ctc_decode_keeps_a_probability_scale_output_unchanged() {
        let logits = NdTensor::from_data([1, 2, 3], vec![0.9, 0.05, 0.05, 0.02, 0.93, 0.05]);
        let (text, conf) = ctc_decode(&logits, &chars(&["", "B", "C"]), 0, false);
        assert_eq!(text, "B");
        assert!(
            (conf - 0.915).abs() < 1e-4,
            "expected the mean max probability 0.915, got {conf}"
        );
    }

    /// A non-finite score would serialise as `NaN` in the service's NDJSON — invalid JSON.
    #[test]
    fn ctc_decode_never_reports_a_non_finite_confidence() {
        let logits = NdTensor::from_data([1, 1, 2], vec![f32::NAN, f32::NAN]);
        let (_text, conf) = ctc_decode(&logits, &chars(&["", "B"]), 0, false);
        assert!(
            conf.is_finite(),
            "confidence must stay serialisable, got {conf}"
        );
    }

    #[test]
    fn ctc_decode_reverses_rtl_output() {
        let logits = NdTensor::from_data([1, 2, 3], vec![0.1, 0.8, 0.1, 0.1, 0.1, 0.8]);
        let (text, _) = ctc_decode(&logits, &chars(&["", "א", "ב"]), 0, true);
        assert_eq!(text, "בא");
    }

    #[test]
    fn native_script_ratio_ignores_digits_and_punctuation() {
        assert_eq!(native_script_ratio("2 2270702 8", Script::Latin), 0.0);
        assert!((native_script_ratio("BELOLO", Script::Latin) - 1.0).abs() < 1e-6);
        assert!((native_script_ratio("שלום", Script::Hebrew) - 1.0).abs() < 1e-6);
        assert!(native_script_ratio("ERETSIMlM", Script::Hebrew) < NATIVE_SCRIPT_MIN_RATIO);
    }

    /// A line of pure figures carries no script, so no candidate passes the gate — and the
    /// Latin-script recognizers are the ones trained on digits. Measured on a Hebrew payslip,
    /// `en` reads 86 % of the figures where the Hebrew model reads 31 %.
    #[test]
    fn letters_free_line_prefers_a_latin_script_recognizer() {
        let cands = vec![
            Candidate {
                model: "he",
                text: "12345",
                confidence: 0.97,
                script: Script::Hebrew,
            },
            Candidate {
                model: "en",
                text: "12345",
                confidence: 0.91,
                script: Script::Latin,
            },
        ];
        let pick = select_candidate(&cands).expect("a winner");
        assert_eq!(cands[pick].model, "en");
    }

    /// …and without a Latin-script candidate the most confident reading stands, so a line of
    /// figures is never dropped.
    #[test]
    fn letters_free_line_still_gets_a_reading_without_a_latin_candidate() {
        let cands = vec![
            Candidate {
                model: "he",
                text: "2270702",
                confidence: 0.99,
                script: Script::Hebrew,
            },
            Candidate {
                model: "ar",
                text: "2 2270702 8",
                confidence: 0.91,
                script: Script::Arabic,
            },
        ];
        let pick = select_candidate(&cands).expect("a winner");
        assert_eq!(cands[pick].model, "he");
    }

    fn bbox(x0: u32, y0: u32, x1: u32, y1: u32) -> BBox {
        BBox { x0, y0, x1, y1 }
    }

    /// A two-column page must be read column by column. Measured on a real two-column paper,
    /// the old order interleaved the columns on 79 of 101 lines.
    #[test]
    fn two_column_page_reads_column_major() {
        let boxes = vec![
            bbox(40, 100, 280, 120),  // 0 left, row 1
            bbox(320, 102, 560, 122), // 1 right, row 1
            bbox(40, 140, 280, 160),  // 2 left, row 2
            bbox(320, 141, 560, 161), // 3 right, row 2
            bbox(40, 180, 280, 200),  // 4 left, row 3
            bbox(320, 182, 560, 202), // 5 right, row 3
        ];
        assert_eq!(reading_order(&boxes), vec![0, 2, 4, 1, 3, 5]);
    }

    /// Two boxes on the same visual row read left to right, even when their tops fall on
    /// either side of the old fixed 10 px bucket.
    #[test]
    fn same_visual_row_reads_left_to_right() {
        let boxes = vec![bbox(600, 99, 900, 119), bbox(10, 101, 300, 121)];
        assert_eq!(reading_order(&boxes), vec![1, 0]);
    }

    /// A spanning title is read before the columns it sits above.
    #[test]
    fn spanning_title_is_read_before_the_columns() {
        let boxes = vec![
            bbox(40, 40, 560, 70),    // 0 title across both columns
            bbox(40, 100, 280, 120),  // 1 left
            bbox(320, 100, 560, 120), // 2 right
            bbox(40, 140, 280, 160),  // 3 left
            bbox(320, 140, 560, 160), // 4 right
        ];
        assert_eq!(reading_order(&boxes), vec![0, 1, 3, 2, 4]);
    }

    #[test]
    fn single_column_page_keeps_top_to_bottom() {
        let boxes = vec![
            bbox(40, 300, 400, 320),
            bbox(40, 100, 400, 120),
            bbox(40, 200, 400, 220),
        ];
        assert_eq!(reading_order(&boxes), vec![1, 2, 0]);
    }

    /// A grid of cells is a table, not two text columns: it must keep reading row by row.
    #[test]
    fn table_grid_is_not_read_as_columns() {
        let mut boxes = Vec::new();
        for r in 0..3u32 {
            for c in 0..4u32 {
                let x = if c < 2 {
                    40 + c * 120
                } else {
                    400 + (c - 2) * 120
                };
                boxes.push(bbox(x, 100 + r * 40, x + 100, 120 + r * 40));
            }
        }
        let expected: Vec<usize> = (0..12).collect();
        assert_eq!(reading_order(&boxes), expected);
    }

    /// Decode a right-to-left line the recognizer emitted in VISUAL order (left to right).
    fn decode_visual(visual: &str) -> String {
        let chars: Vec<String> = std::iter::once(String::new())
            .chain(visual.chars().map(|c| c.to_string()))
            .collect();
        let t = visual.chars().count();
        let mut data = vec![0f32; t * chars.len()];
        for (i, _) in visual.chars().enumerate() {
            data[i * chars.len() + 1 + i] = 1.0;
        }
        let logits = NdTensor::from_data([1, t, chars.len()], data);
        ctc_decode(&logits, &chars, 0, true).0
    }

    /// A number inside a right-to-left line keeps its own order: measured on Arabic scans, the
    /// plain reversal returned `6202` for `2026`.
    #[test]
    fn rtl_reversal_keeps_a_number_in_its_own_order() {
        assert_eq!(
            decode_visual("2026 \u{62c}\u{630}\u{648}\u{645}\u{646}"),
            "\u{646}\u{645}\u{648}\u{630}\u{62c} 2026"
        );
    }

    /// A Latin word and the number that follows it stay one group.
    #[test]
    fn rtl_reversal_keeps_a_latin_word_with_its_number() {
        assert_eq!(
            decode_visual("TAX 2026 \u{62c}\u{630}\u{648}\u{645}\u{646}"),
            "\u{646}\u{645}\u{648}\u{630}\u{62c} TAX 2026"
        );
    }

    /// Separate number groups keep their own order, and the groups themselves are restored.
    #[test]
    fn rtl_reversal_keeps_separate_number_groups() {
        assert_eq!(
            decode_visual("2026 04 24 \u{62e}\u{64a}\u{631}\u{627}\u{62a}\u{644}\u{627}"),
            "\u{627}\u{644}\u{62a}\u{627}\u{631}\u{64a}\u{62e} 24 04 2026"
        );
    }

    /// A separator inside a number stays inside it.
    #[test]
    fn rtl_reversal_keeps_a_separator_inside_a_number() {
        assert_eq!(
            decode_visual("1,234.56 \u{62c}\u{630}\u{648}\u{645}\u{646}"),
            "\u{646}\u{645}\u{648}\u{630}\u{62c} 1,234.56"
        );
    }

    /// A colon between the text and the number stays with the text.
    #[test]
    fn rtl_reversal_keeps_a_colon_with_the_text() {
        assert_eq!(
            decode_visual("12345 :\u{628}\u{644}\u{637}\u{644}\u{627} \u{645}\u{642}\u{631}"),
            "\u{631}\u{642}\u{645} \u{627}\u{644}\u{637}\u{644}\u{628}: 12345"
        );
    }

    #[test]
    fn emission_order_marker_selects_the_conversion() {
        assert_eq!(parse_emission_order("visual\n"), Some(true));
        assert_eq!(parse_emission_order("  LOGICAL "), Some(false));
        assert_eq!(parse_emission_order("sideways"), None);
        assert_eq!(parse_emission_order(""), None);
    }

    /// Three columns are read one after the other.
    #[test]
    fn three_column_page_reads_column_by_column() {
        let mut boxes = Vec::new();
        for r in 0..3u32 {
            for c in 0..3u32 {
                let x = 40 + c * 180;
                boxes.push(bbox(x, 100 + r * 40, x + 140, 120 + r * 40));
            }
        }
        assert_eq!(reading_order(&boxes), vec![0, 3, 6, 1, 4, 7, 2, 5, 8]);
    }

    /// Four columns too.
    #[test]
    fn four_column_page_reads_column_by_column() {
        let mut boxes = Vec::new();
        for r in 0..2u32 {
            for c in 0..4u32 {
                let x = 40 + c * 150;
                boxes.push(bbox(x, 100 + r * 40, x + 110, 120 + r * 40));
            }
        }
        assert_eq!(reading_order(&boxes), vec![0, 4, 1, 5, 2, 6, 3, 7]);
    }

    /// A full-width block between two rows of columns is read where it stands: the columns
    /// above it first, then the block, then the columns below it.
    #[test]
    fn full_width_block_between_columns_is_read_in_place() {
        let boxes = vec![
            bbox(40, 100, 280, 120),  // 0 left, row 1
            bbox(320, 100, 560, 120), // 1 right, row 1
            bbox(40, 140, 560, 200),  // 2 full width, between the rows
            bbox(40, 220, 280, 240),  // 3 left, row 2
            bbox(320, 220, 560, 240), // 4 right, row 2
        ];
        assert_eq!(reading_order(&boxes), vec![0, 1, 2, 3, 4]);
    }

    /// A header and a footer frame the columns they span.
    #[test]
    fn header_and_footer_frame_the_columns() {
        let boxes = vec![
            bbox(40, 40, 560, 70),    // 0 header
            bbox(40, 100, 280, 120),  // 1 left, row 1
            bbox(320, 100, 560, 120), // 2 right, row 1
            bbox(40, 140, 280, 160),  // 3 left, row 2
            bbox(320, 140, 560, 160), // 4 right, row 2
            bbox(40, 200, 560, 230),  // 5 footer
        ];
        assert_eq!(reading_order(&boxes), vec![0, 1, 3, 2, 4, 5]);
    }

    /// A tall block inside a column (a floating figure) stays in that column.
    #[test]
    fn floating_figure_stays_in_its_column() {
        let boxes = vec![
            bbox(40, 100, 280, 120),  // 0 left line
            bbox(60, 140, 260, 220),  // 1 figure inside the left column
            bbox(40, 240, 280, 260),  // 2 left line
            bbox(320, 100, 560, 120), // 3 right line
            bbox(320, 240, 560, 260), // 4 right line
        ];
        assert_eq!(reading_order(&boxes), vec![0, 1, 2, 3, 4]);
    }

    /// Several full-width blocks must not hide the gutter they all cross.
    #[test]
    fn full_width_blocks_do_not_hide_the_gutter() {
        let mut boxes = vec![bbox(40, 40, 560, 70)]; // 0 header
        for r in 0..6u32 {
            boxes.push(bbox(40, 100 + r * 40, 280, 120 + r * 40)); // 1..=6 left
        }
        for r in 0..6u32 {
            boxes.push(bbox(320, 100 + r * 40, 560, 120 + r * 40)); // 7..=12 right
        }
        boxes.push(bbox(40, 360, 560, 390)); // 13 footer
        let expected: Vec<usize> = (0..14).collect();
        assert_eq!(reading_order(&boxes), expected);
    }

    #[test]
    fn reading_order_handles_empty_and_single_box() {
        assert!(reading_order(&[]).is_empty());
        assert_eq!(reading_order(&[bbox(0, 0, 10, 10)]), vec![0]);
    }
}
