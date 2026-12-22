//! Content-stream editing (ISO 32000-1 §8–9). Pure std.
//!
//! A page's decoded content stream is a flat list of [`Operation`]s — operands
//! (objects) followed by an operator keyword (`Tj`, `Do`, `re`, `cm`, …). We
//! parse it, act on the text-show operators (`Tj`/`TJ`), and re-encode. Every
//! operator we don't touch — images (`Do`), paths, graphics state, and even
//! inline images (`BI…EI`, captured verbatim) — round-trips unchanged, so the
//! background is preserved by construction.

pub mod image;
mod interpret;
pub mod svg_path;
pub mod vector;

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{EngineError, Result};
use crate::font::cmap::{TextDecoder, VerticalMetrics};
use crate::lexer::{Lexer, Token};
use crate::object::{Dictionary, Object, StringKind};
use crate::serialize::encode_value;
pub use interpret::{Bounds, Matrix as PageMatrix};
use interpret::{BoundsBuilder, Matrix};

/// One content-stream operation: its operands and the operator keyword.
#[derive(Debug, Clone)]
pub struct Operation {
    /// The operator keyword, e.g. `b"Tj"`. The synthetic `b"BI"` carries a raw
    /// inline image (dict + data + `EI`) in its single string operand.
    pub operator: Vec<u8>,
    /// The operands preceding the operator.
    pub operands: Vec<Object>,
}

/// A located text-show operation on a page.
#[derive(Debug, Clone)]
pub struct TextRun {
    /// 0-based index among the page's text runs (a click target id).
    pub index: usize,
    /// `b"Tj"` or `b"TJ"`.
    pub operator: Vec<u8>,
    /// Decoded text (font-aware: WinAnsi, or `/ToUnicode` for CID/Type0 and
    /// custom-encoded simple fonts).
    pub text: String,
    /// Index of the operation within the parsed operation list.
    pub op_position: usize,
}

/// The kind of a page content element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementKind {
    /// A text-show operation (`Tj`/`TJ`).
    Text,
    /// An XObject draw (`Do`) — usually an image.
    Image,
    /// A vector path object (frame, table rule, line, rectangle…): a run of
    /// construction operators ending in a painting operator.
    Path,
}

/// One **visually contiguous piece** of a text run, split at a large `TJ`
/// position jump. A justified/positioned run (e.g. a CERFA legal footer) draws
/// its glyphs as one `Tj`/`TJ` op but inserts big kerning displacements to place
/// fragments — so the run's `label` collapses those gaps to literal spaces and a
/// single overlay box cannot reproduce them (fragments overlap / drift). Each
/// segment carries the fragment's own text and its exact page-space [`Bounds`],
/// so a host can paint one positioned box per segment — 1:1 with the raster —
/// while still editing the run as a whole (the segments share the run's index).
/// A run with no large internal jump yields **no** segments (the single
/// [`ContentElement`] already positions it), so the common case is unchanged.
#[derive(Debug, Clone)]
pub struct TextSegment {
    /// The fragment's decoded text (a contiguous slice of the run's `label`).
    pub text: String,
    /// The fragment's bounding box in page user space — its own start `x`,
    /// baseline-band `y`, `width` (the glyphs' real advance) and height.
    pub bounds: Bounds,
    /// Effective word spacing applied to this segment during layout, in page
    /// user-space units. Lets a host overlay reproduce the exact inter-word
    /// gaps of justified or positioned text.
    pub word_spacing: f64,
    /// Effective character spacing (tracking) applied to this segment during
    /// layout, in page user-space units. Completes the spacing model so the
    /// host can set CSS `letter-spacing` / Fabric `charSpacing` for 1:1
    /// round-trip fidelity.
    pub char_spacing: f64,
    /// Cumulative TJ kerning adjustments within this segment, in text-space
    /// units (1/1000 em). Sum of all `ShowAtom::Kern(n)` values encountered
    /// between the segment's first and last glyph. Lets the host compute the
    /// true rendered width (`theoretical_width + total_kerning * font_size /
    /// 1000`) and detect micro-positioning drift from justified or tracked
    /// text. Zero when no intra-segment kerning was applied.
    pub total_kerning: f64,
}

/// A high-level, addressable element of a page's content: text, image or shape.
/// `op_start..=op_end` is the inclusive operation range it occupies.
#[derive(Debug, Clone)]
pub struct ContentElement {
    /// 0-based index among the page's elements (a click/selection target id).
    pub index: usize,
    /// What this element is.
    pub kind: ElementKind,
    /// A short label: the text, the image's XObject name, or "shape".
    pub label: String,
    /// First operation of the element (inclusive).
    pub op_start: usize,
    /// Last operation of the element (inclusive).
    pub op_end: usize,
    /// Bounding box in page user space, if it could be computed.
    pub bounds: Option<Bounds>,
    /// For text: the font resource name in effect (`Tf` operand), used to look
    /// up the `/BaseFont` for family/weight/style. `None` for image/path.
    pub font: Option<String>,
    /// For **text**: the run's style resolved at extraction against the font table
    /// of *its own scope* — the page, or the form XObject it is nested in — as
    /// family, bold/italic and the raw `/BaseFont` (subset prefix kept). This is
    /// the scope-correct source for a host editor's font: resolving the [`font`]
    /// resource name against the page's `/Font` alone mis-styles text drawn inside
    /// a form XObject (whose `/Font` table differs). `None` for non-text, or when
    /// the active scope had no style entry for the run's font (callers fall back to
    /// a page-scope lookup, then a default).
    ///
    /// [`font`]: ContentElement::font
    pub font_style: Option<FontStyle>,
    /// For text: the RGB fill colour in effect (`rg`/`g`/`k`), `0..=1` per
    /// channel. `None` means default (black) or non-text.
    pub color: Option<[f64; 3]>,
    /// For text: the effective glyph size in user-space points (the `Tf` size
    /// scaled by the text·CTM vertical scale). `None` for image/path.
    pub font_size: Option<f64>,
    /// For text: the baseline rotation in degrees (from the text·CTM matrix;
    /// `0` for upright text). For images: the rotation of the placement CTM.
    /// `None` for path.
    pub rotation_deg: Option<f64>,
    /// The non-stroking (fill) alpha in effect, `0.0..=1.0`, from the active
    /// `/ExtGState`'s `/ca` (set via the `gs` operator). `None` means the
    /// default (fully opaque). Populated for images; drives editor opacity.
    pub fill_alpha: Option<f64>,
    /// Blend mode (`/BM`) active when this element was painted (`"Normal"`,
    /// `"Multiply"`, `"Screen"`, …). `None` when the graphics state does not
    /// override the default. Lets the host match compositing behaviour.
    pub blend_mode: Option<String>,
    /// Stroke colour in device RGB when the text rendering mode includes a
    /// stroke component (`Tr` = 1, 2, 5, 6). `None` for pure fill modes or
    /// non-text elements.
    pub stroke_color: Option<[f64; 3]>,
    /// Text rendering mode (`Tr` operator, ISO 32000-1 §9.3.6): 0 = fill,
    /// 1 = stroke, 2 = fill+stroke, 3 = invisible, 4 = fill+clip, etc.
    /// Default 0 (fill) when the operator is absent. Non-text elements
    /// always carry 0.
    pub rendering_mode: u8,
    /// `true` when this element comes from **inside a form XObject** (reached by
    /// recursing through a `Do`), not the top-level content stream. Such elements
    /// have their `op_start`/`op_end` collapsed onto the `Do` op and are **not**
    /// addressable by the top-level index-based mutation/edit APIs (their bounds
    /// are page-space and correct for display). Always `false` for top-level
    /// elements.
    pub nested: bool,
    /// `true` when this element is drawn by an **annotation's appearance stream**
    /// (a widget's `/AP /N`, a stamp, a free-text note…), not by the page content.
    /// A host that renders form fields as its own overlay already draws a filled
    /// widget's value, so it uses this flag to avoid painting the same value
    /// twice. Always `false` for page-content elements.
    pub from_annotation: bool,
    /// For **text**: the run's visually contiguous [`TextSegment`]s when it
    /// contains a large internal `TJ` position jump (justified/positioned text a
    /// single box cannot reproduce). Empty for a normal run (the element's own
    /// `bounds`/`label` already position it), and for image/path. See
    /// [`TextSegment`].
    pub segments: Vec<TextSegment>,
    /// Horizontal scale of the element's matrix (text·CTM, or the image CTM),
    /// decomposed as `R(rotation) · Scale(scale_x, scale_y) · SkewX(skew_x)` —
    /// the Fabric.js / CSS QR convention. `1.0` = unscaled.
    pub scale_x: f64,
    /// Vertical scale in the same decomposition; signed (negative = mirrored).
    pub scale_y: f64,
    /// Horizontal skew in degrees in the same decomposition. Non-zero for
    /// synthetically obliqued text that is not a true italic font.
    pub skew_x: f64,
    /// Always `0.0`: rotation, both scales and `skew_x` fully determine the
    /// 2×2 transform. Kept so hosts with a two-skew model read an explicit zero.
    pub skew_y: f64,
    /// Conservative bounding box of the active clip path at the time this
    /// element was painted (`W`/`W*`), in page user space. `None` when no clip
    /// was in effect. Lets the host constrain hit-testing and overlay placement
    /// to the visible region.
    pub clip_bounds: Option<[f64; 4]>,
}

/// A reading-order text line: the concatenated runs that share a baseline band,
/// with the union bounding box (PDF user space).
#[derive(Debug, Clone)]
pub struct TextLine {
    pub text: String,
    pub bounds: Bounds,
}

/// Group a page's text elements into reading-order lines (top→bottom, then
/// left→right), clustering by vertical centre. Drives structured-text and search.
pub fn group_lines(elements: &[ContentElement]) -> Vec<TextLine> {
    // `had_space` : le run porte-t-il lui-même un espace de fin ? Le moteur de
    // rendu émet désormais l'espace séparateur dans le texte du run ; le
    // préserver ici évite de dépendre d'une heuristique géométrique (un espace
    // normal vaut ~0,25 em, soit exactement le seuil « kerning » ci-dessous).
    let mut runs: Vec<(&str, Bounds, bool)> = elements
        .iter()
        .filter(|e| e.kind == ElementKind::Text)
        .filter_map(|e| {
            let b = e.bounds?;
            let raw = e.label.as_str();
            let t = raw.trim();
            (!t.is_empty()).then_some((t, b, raw.ends_with(' ')))
        })
        .collect();
    // Top→bottom (PDF y is up, so descending centre), then left→right.
    let center = |b: &Bounds| b.y + b.height / 2.0;
    runs.sort_by(|a, b| {
        center(&b.1)
            .partial_cmp(&center(&a.1))
            .unwrap_or(core::cmp::Ordering::Equal)
            .then(
                a.1.x
                    .partial_cmp(&b.1.x)
                    .unwrap_or(core::cmp::Ordering::Equal),
            )
    });

    let mut lines: Vec<TextLine> = Vec::new();
    let mut row_center = f64::INFINITY;
    let mut row_height = 0.0f64;
    // Right edge of the last appended run, to decide whether the next run on the
    // same line is a separate word (needs a space) or an adjacent glyph
    // continuing the same word (no space — e.g. a decorative leading capital
    // drawn as its own run: "N" + "om et adresse" must read "Nom et adresse").
    let mut row_right = f64::NEG_INFINITY;
    let mut prev_had_space = false;
    for (text, b, had_space) in runs {
        let c = center(&b);
        let tol = b.height.max(row_height).max(1.0) * 0.6;
        if lines.is_empty() || (row_center - c).abs() > tol {
            lines.push(TextLine {
                text: text.to_string(),
                bounds: b,
            });
            row_center = c;
            row_height = b.height;
            row_right = b.x + b.width;
            prev_had_space = had_space;
        } else {
            let line = lines.last_mut().unwrap();
            // Same line: the two runs are joined directly (no space) **only** when
            // this run butts the previous one — a small gap in a tight band around
            // zero, i.e. normal intra-word kerning or a leading-capital run drawn
            // separately ("N" + "om et adresse" → "Nom et adresse"). Otherwise a
            // space separates them:
            //  - a clear positive gap is a real inter-word space;
            //  - a large *negative* gap means the run wrapped to the left margin
            //    (a new visual line inside the same baseline-row cluster), which
            //    is still a word boundary — never a join (else "ASSURES" + a
            //    wrapped "cerfa" would fuse into "ASSUREScerfa").
            // The trim above stripped any space the run carried, so a genuine
            // boundary needs this synthesized space.
            let gap = b.x - row_right;
            let h = b.height.max(row_height).max(1.0);
            let joins = gap <= h * 0.25 && gap >= -h * 0.5;
            // Un espace porté par le run précédent est une frontière EXPLICITE :
            // il prime sur l'heuristique géométrique.
            if prev_had_space || !joins {
                line.text.push(' ');
            }
            line.text.push_str(text);
            prev_had_space = had_space;
            let x0 = line.bounds.x.min(b.x);
            let y0 = line.bounds.y.min(b.y);
            let x1 = (line.bounds.x + line.bounds.width).max(b.x + b.width);
            let y1 = (line.bounds.y + line.bounds.height).max(b.y + b.height);
            line.bounds = Bounds {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            };
            row_height = row_height.max(b.height);
            row_right = row_right.max(b.x + b.width);
        }
    }
    lines
}

#[inline]
fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00)
}

fn is_text_show(operator: &[u8]) -> bool {
    // `'` (next-line-show) and `"` (set-spacing + next-line-show) are text-show
    // operators too. Counting them keeps the run ordinal consistent across
    // extraction, font lookup and the index-based editing APIs; the
    // interpreters apply their implicit `T*` line move where positions matter.
    matches!(operator, b"Tj" | b"TJ" | b"'" | b"\"")
}

// ─── parsing ────────────────────────────────────────────────────────────────

/// Parse a decoded content stream into operations.
pub fn parse_content(data: &[u8]) -> Result<Vec<Operation>> {
    let mut lexer = Lexer::new(data);
    let mut operands: Vec<Object> = Vec::new();
    let mut operations: Vec<Operation> = Vec::new();

    loop {
        let token = lexer.next_token()?;
        match token {
            Token::Eof => break,
            Token::ArrayOpen => operands.push(Object::Array(read_array(&mut lexer)?)),
            Token::DictOpen => operands.push(Object::Dictionary(read_dict(&mut lexer)?)),
            Token::Integer(n) => operands.push(Object::Integer(n)),
            Token::Real(r) => operands.push(Object::Real(r)),
            Token::Name(n) => operands.push(Object::Name(n)),
            Token::LiteralString(s) => operands.push(Object::String(s, StringKind::Literal)),
            Token::HexString(s) => operands.push(Object::String(s, StringKind::Hex)),
            Token::Keyword(keyword) => match keyword.as_slice() {
                b"true" => operands.push(Object::Boolean(true)),
                b"false" => operands.push(Object::Boolean(false)),
                b"null" => operands.push(Object::Null),
                b"BI" => {
                    // Inline image: capture dict + binary + EI verbatim so it
                    // round-trips byte-for-byte.
                    let raw = capture_inline_image(&mut lexer);
                    operations.push(Operation {
                        operator: b"BI".to_vec(),
                        operands: vec![Object::String(raw, StringKind::Literal)],
                    });
                    operands.clear();
                }
                _ => operations.push(Operation {
                    operator: keyword,
                    operands: std::mem::take(&mut operands),
                }),
            },
            // Stray close-delimiters: tolerate and drop pending operands.
            Token::ArrayClose | Token::DictClose => operands.clear(),
        }
    }

    Ok(operations)
}

fn read_value(lexer: &mut Lexer, token: Token) -> Result<Object> {
    Ok(match token {
        Token::Integer(n) => Object::Integer(n),
        Token::Real(r) => Object::Real(r),
        Token::Name(n) => Object::Name(n),
        Token::LiteralString(s) => Object::String(s, StringKind::Literal),
        Token::HexString(s) => Object::String(s, StringKind::Hex),
        Token::ArrayOpen => Object::Array(read_array(lexer)?),
        Token::DictOpen => Object::Dictionary(read_dict(lexer)?),
        Token::Keyword(k) => match k.as_slice() {
            b"true" => Object::Boolean(true),
            b"false" => Object::Boolean(false),
            b"null" => Object::Null,
            _ => {
                return Err(EngineError::Content(format!(
                    "unexpected operator '{}' inside a value",
                    String::from_utf8_lossy(&k)
                )))
            }
        },
        other => {
            return Err(EngineError::Content(format!(
                "unexpected token inside a value: {other:?}"
            )))
        }
    })
}

fn read_array(lexer: &mut Lexer) -> Result<Vec<Object>> {
    let mut items = Vec::new();
    loop {
        match lexer.next_token()? {
            Token::ArrayClose => break,
            Token::Eof => return Err(EngineError::Content("unterminated array".into())),
            other => items.push(read_value(lexer, other)?),
        }
    }
    Ok(items)
}

fn read_dict(lexer: &mut Lexer) -> Result<Dictionary> {
    let mut dict = Dictionary::new();
    loop {
        match lexer.next_token()? {
            Token::DictClose => break,
            Token::Eof => break,
            Token::Name(key) => {
                let value_token = lexer.next_token()?;
                let value = read_value(lexer, value_token)?;
                dict.set(key, value);
            }
            _ => {} // tolerate junk inside marked-content dicts
        }
    }
    Ok(dict)
}

/// Capture an inline image's body (everything after `BI` up to and including the
/// terminating `EI`) so it can be re-emitted verbatim **and** decoded.
///
/// The `ID`/`EI` boundary is binary (ISO 32000-1 §8.9.7): the data may contain a
/// literal `0x45 0x49` (`"EI"`). To avoid cutting there, when the image declares
/// **no `/Filter`** and a computable geometry, we skip exactly the sample bytes
/// (`ceil(W·ncomp·BPC / 8) · H`, or `ceil(W / 8) · H` for a mask) before looking
/// for `EI`. Otherwise (filtered data, or unknown geometry) we fall back to the
/// whitespace-delimited `EI` scan.
fn capture_inline_image(lexer: &mut Lexer) -> Vec<u8> {
    let data = lexer.data();
    let start = lexer.position();
    let slice = &data[start..];

    // Parse the dict and locate where the binary data begins (just after the
    // single whitespace following `ID`). With no filter and known geometry, jump
    // past the exact sample byte count so a raw "EI" inside the pixels is skipped.
    let mut search_from = 0usize; // offset within `slice` to begin the EI scan
    if let Some((dict, data_off)) = scan_inline_dict(slice) {
        if !dict.contains(b"Filter") {
            if let Some(len) = unfiltered_inline_len(&dict) {
                search_from = (data_off + len).min(slice.len());
            }
        }
    }

    let mut pos = search_from;
    while pos + 1 < slice.len() {
        let at_word = slice[pos] == b'E'
            && slice[pos + 1] == b'I'
            && (pos == 0 || is_whitespace(slice[pos - 1]))
            && (pos + 2 >= slice.len() || is_whitespace(slice[pos + 2]));
        if at_word {
            pos += 2;
            break;
        }
        pos += 1;
    }
    let end = (start + pos).min(data.len());
    lexer.set_position(end);
    data[start..end].to_vec()
}

/// Parse an inline image's dictionary from `slice` (the bytes right after `BI`),
/// returning the dictionary with **long-name** keys (abbreviations of Table 92/93
/// expanded) and the offset within `slice` where the binary data begins — just
/// past the single whitespace byte that follows `ID` (§8.9.7). `None` if no `ID`
/// keyword is found.
fn scan_inline_dict(slice: &[u8]) -> Option<(Dictionary, usize)> {
    let mut lexer = Lexer::new(slice);
    let mut dict = Dictionary::new();
    loop {
        let before = lexer.position();
        match lexer.next_token().ok()? {
            Token::Keyword(k) if k.as_slice() == b"ID" => {
                // The lexer stops right after `ID`; one whitespace byte separates
                // it from the data (§8.9.7).
                let data_off = (lexer.position() + 1).min(slice.len());
                return Some((dict, data_off));
            }
            Token::Eof => return None,
            Token::Name(key) => {
                let value_token = lexer.next_token().ok()?;
                let value = read_value(&mut lexer, value_token).ok()?;
                let long = inline_key_long_name(&key).to_vec();
                let value = match long.as_slice() {
                    b"Filter" => normalize_inline_filter(value),
                    b"ColorSpace" => normalize_inline_colorspace(value),
                    _ => value,
                };
                dict.set(long, value);
            }
            // Tolerate stray tokens before a key; bail if the lexer didn't advance.
            _ => {
                if lexer.position() == before {
                    return None;
                }
            }
        }
    }
}

/// A parsed inline image (`BI` … `ID` <data> `EI`, ISO 32000-1 §8.9.7).
///
/// The [`dict`](Self::dict) keys are normalised to their **long** names (the
/// abbreviations of Table 92 — `/W`→`/Width`, `/CS`→`/ColorSpace`,
/// `/F`→`/Filter`, …) so the very same image-XObject decode pipeline can consume
/// it. [`data`](Self::data) is the raw (still-filter-coded) sample bytes between
/// `ID` and `EI`.
#[derive(Debug, Clone)]
pub struct InlineImage {
    /// Image dictionary with long-name keys (`/Width`, `/Height`,
    /// `/BitsPerComponent`, `/ColorSpace`, `/Filter`, `/DecodeParms`,
    /// `/ImageMask`, `/Decode`, `/Intent`, `/Interpolate`).
    pub dict: Dictionary,
    /// Raw image data (between `ID` and `EI`), still carrying any `/Filter`.
    pub data: Vec<u8>,
}

impl InlineImage {
    /// Build a synthetic image-XObject [`Stream`](crate::object::Stream) from this
    /// inline image: the long-name dictionary as the stream dict and the raw bytes
    /// as the stream body. This lets the inline image be decoded by the exact same
    /// path used for `/Image` XObjects reached through `Do`.
    pub fn to_stream(&self) -> crate::object::Stream {
        crate::object::Stream::new(self.dict.clone(), self.data.clone())
    }
}

/// Map an inline-image abbreviated dictionary key (ISO 32000-1 §8.9.7, Table 92)
/// to its full XObject name, so the standard image decode path can read it.
/// Keys that are already long (or unknown) pass through unchanged.
fn inline_key_long_name(key: &[u8]) -> &[u8] {
    match key {
        b"BPC" => b"BitsPerComponent",
        b"CS" => b"ColorSpace",
        b"D" => b"Decode",
        b"DP" => b"DecodeParms",
        b"F" => b"Filter",
        b"H" => b"Height",
        b"IM" => b"ImageMask",
        b"I" => b"Interpolate",
        b"W" => b"Width",
        other => other,
    }
}

/// Map an inline-image abbreviated filter name (Table 93) to its full name, so the
/// engine's filter pipeline (which already accepts most abbreviations) and the
/// image decoder (which switches on the long `DCTDecode`/`CCITTFaxDecode` names)
/// both recognise it. Long/unknown names pass through.
fn inline_filter_long_name(name: &[u8]) -> &[u8] {
    match name {
        b"AHx" => b"ASCIIHexDecode",
        b"A85" => b"ASCII85Decode",
        b"LZW" => b"LZWDecode",
        b"Fl" => b"FlateDecode",
        b"RL" => b"RunLengthDecode",
        b"CCF" => b"CCITTFaxDecode",
        b"DCT" => b"DCTDecode",
        other => other,
    }
}

/// Rewrite a `/Filter` entry (single name or array) through
/// [`inline_filter_long_name`], leaving non-name objects untouched.
fn normalize_inline_filter(value: Object) -> Object {
    match value {
        Object::Name(n) => Object::Name(inline_filter_long_name(&n).to_vec()),
        Object::Array(items) => Object::Array(
            items
                .into_iter()
                .map(|o| match o {
                    Object::Name(n) => Object::Name(inline_filter_long_name(&n).to_vec()),
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

/// Normalise a colour-space operand. Inline images may name a device space by its
/// abbreviation (`/G`, `/RGB`, `/CMYK`) or use `/I`/`/Indexed`; the device-space
/// abbreviations are expanded to their long names here so resolvers that match on
/// `DeviceGray`/`DeviceRGB`/`DeviceCMYK` work. `/I [...]` (indexed) and named
/// colour-space resources are left for the colour-space resolver to interpret.
fn normalize_inline_colorspace(value: Object) -> Object {
    match value {
        Object::Name(n) => {
            let long: &[u8] = match n.as_slice() {
                b"G" => b"DeviceGray",
                b"RGB" => b"DeviceRGB",
                b"CMYK" => b"DeviceCMYK",
                _ => return Object::Name(n),
            };
            Object::Name(long.to_vec())
        }
        other => other,
    }
}

/// Parse the body captured by [`capture_inline_image`] (the bytes after `BI` up to
/// and including `EI`) into an [`InlineImage`]: its dictionary (abbreviations
/// expanded to long names) and the raw image bytes between `ID` and `EI`.
///
/// The `ID`/data boundary follows ISO 32000-1 §8.9.7: a single whitespace byte
/// after `ID` introduces the binary data. The data length is taken from the
/// captured slice (which already trimmed the whitespace-delimited terminating
/// `EI`); when **no `/Filter`** is present and the geometry is known, the data is
/// clamped to the exact byte count the samples occupy
/// (`ceil(W·ncomp·BPC / 8) · H`, or `ceil(W / 8) · H` for an image mask), so a raw
/// `0x45 0x49` (`"EI"`) inside the samples never truncates it.
pub fn parse_inline_image(raw: &[u8]) -> Option<InlineImage> {
    // Parse the dict (abbreviations expanded) and find where the data begins.
    let (dict, data_off) = scan_inline_dict(raw)?;
    let avail = raw.len().saturating_sub(data_off);

    // With no filter and a known geometry, the sample count is exact: take exactly
    // that many bytes from `data_off`, so a literal `EI` inside the pixel bytes —
    // even one that is itself whitespace-delimited — is part of the data, not a
    // false terminator.
    if !dict.contains(b"Filter") {
        if let Some(len) = unfiltered_inline_len(&dict) {
            if len <= avail {
                let data = raw[data_off..data_off + len].to_vec();
                return Some(InlineImage { dict, data });
            }
        }
    }

    // Otherwise (filtered data, or unknown geometry) the captured slice ends just
    // past the whitespace-delimited terminating `EI`; drop it plus the single
    // delimiter byte before it to recover the data's upper bound.
    let mut data_end = raw.len();
    if raw[..data_end].ends_with(b"EI") {
        data_end -= 2;
        if data_end > data_off && is_whitespace(raw[data_end - 1]) {
            data_end -= 1;
        }
    }
    if data_end < data_off {
        data_end = data_off;
    }
    let data = raw[data_off..data_end].to_vec();

    Some(InlineImage { dict, data })
}

/// Exact byte length of an **unfiltered** inline image's sample data:
/// `ceil(Width · ncomp · BitsPerComponent / 8) · Height`, with one component and
/// 1 bpc for an image mask. `None` when width/height are missing or non-positive.
fn unfiltered_inline_len(dict: &Dictionary) -> Option<usize> {
    let w = dict.get(b"Width").and_then(Object::as_i64).unwrap_or(0);
    let h = dict.get(b"Height").and_then(Object::as_i64).unwrap_or(0);
    if w <= 0 || h <= 0 {
        return None;
    }
    let (w, h) = (w as u64, h as u64);
    let is_mask = dict
        .get(b"ImageMask")
        .and_then(Object::as_bool)
        .unwrap_or(false);
    let (ncomp, bpc) = if is_mask {
        (1u64, 1u64)
    } else {
        let bpc = dict
            .get(b"BitsPerComponent")
            .and_then(Object::as_i64)
            .unwrap_or(8)
            .clamp(1, 16) as u64;
        // Only compute a length when the component count is *known* from the
        // colour space; a named/unresolvable space returns `None` so the caller
        // falls back to the whitespace-delimited `EI` scan rather than guess.
        (inline_color_components(dict)?, bpc)
    };
    let row_bytes = (w * ncomp * bpc).div_ceil(8);
    usize::try_from(row_bytes * h).ok()
}

/// Component count implied by an inline image's `/ColorSpace`, for sizing the
/// unfiltered sample data. `Some(1)` for DeviceGray / Indexed (one palette index
/// per pixel), `Some(3)`/`Some(4)` for RGB/CMYK device spaces. `None` for a named
/// colour-space resource or `[/I …]` form (whose base arity can't be known here)
/// and for an absent colour space — signalling "length unknown".
fn inline_color_components(dict: &Dictionary) -> Option<u64> {
    match dict.get(b"ColorSpace") {
        Some(Object::Name(n)) => match n.as_slice() {
            b"DeviceGray" | b"CalGray" => Some(1),
            b"DeviceRGB" | b"CalRGB" => Some(3),
            b"DeviceCMYK" => Some(4),
            // A name that isn't a recognised device space is a `/ColorSpace`
            // resource reference — its arity isn't known without the doc.
            _ => None,
        },
        // Absent or array (e.g. `[/Indexed …]`): not sizeable here.
        _ => None,
    }
}

// ─── encoding ───────────────────────────────────────────────────────────────

/// Re-encode operations back into content-stream bytes.
pub fn encode_content(operations: &[Operation]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in operations {
        if op.operator == b"BI" {
            out.extend_from_slice(b"BI");
            if let Some(Object::String(raw, _)) = op.operands.first() {
                out.extend_from_slice(raw);
            }
            out.push(b'\n');
            continue;
        }
        for operand in &op.operands {
            encode_value(&mut out, operand);
            out.push(b' ');
        }
        out.extend_from_slice(&op.operator);
        out.push(b'\n');
    }
    out
}

// ─── text run operations ──────────────────────────────────────────────────────

/// Per-font-resource decoders for a page, keyed by font resource name (the
/// name used by the `Tf` operator, without the leading `/`).
pub type FontDecoders = BTreeMap<Vec<u8>, TextDecoder>;

/// A text run's recovered font style within ONE resource scope (a page or a
/// single form XObject): the display family, bold/italic, and the **raw**
/// `/BaseFont` (subset prefix kept). Built by the document layer — the only place
/// a `/FontDescriptor` is reachable — and threaded into element extraction so each
/// run is styled against the font table of *its own* scope. Sibling of
/// [`TextDecoder`] (decoding) for style.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FontStyle {
    /// Display family ("Times New Roman", "Helvetica"…), from the `/BaseFont`
    /// refined by the font's `/FontDescriptor`.
    pub family: String,
    /// Bold weight (name token, `/Flags` ForceBold, `/FontWeight >= 600`, `/StemV`).
    pub bold: bool,
    /// Italic/oblique (name token, `/Flags` Italic, or a non-zero `/ItalicAngle`).
    pub italic: bool,
    /// The raw `/BaseFont` name, **subset prefix kept** (e.g.
    /// `ABCDEF+TimesNewRomanPSMT`), so a host editor can target the exact embedded
    /// subset rather than only a collapsed family name.
    pub base_font: String,
    /// The **physical** identity of the font's embedded program: the first 8 hex
    /// chars of the SHA-256 of the decoded `/FontFile*` bytes (see
    /// `Document::physical_fonts`). Stable across the many wrapper dicts that can
    /// share one program (a form generator routinely embeds dozens of Type0
    /// wrappers over a handful of physical subsets), so a host can fetch the
    /// run's exact program with `Document::extract_web_font_by_id` regardless of
    /// which wrapper the run resolved through. **Empty** when the font embeds no
    /// program (descriptor without `/FontFile*`, or no descriptor at all).
    pub font_id: String,
}

/// Per-font-resource styles for one resource scope (page or form XObject), keyed
/// by font resource name. The style sibling of [`FontDecoders`]: the document
/// layer builds one per scope so form-XObject text is styled against the form's
/// `/Font` table, not the page's.
pub type FontStyles = BTreeMap<Vec<u8>, FontStyle>;

fn decode_operand_text(operands: &[Object], decoder: &TextDecoder) -> String {
    let mut text = String::new();
    for operand in operands {
        match operand {
            Object::String(bytes, _) => text.push_str(&decoder.decode(bytes)),
            Object::Array(items) => {
                for item in items {
                    if let Object::String(bytes, _) = item {
                        text.push_str(&decoder.decode(bytes));
                    }
                }
            }
            _ => {}
        }
    }
    text
}

/// True for a scalar in a right-to-left script (Hebrew + Arabic, including the
/// Arabic supplements and the Hebrew/Arabic presentation-form blocks). Mirrors
/// the strong-RTL set used by [`crate::text::run_direction`].
#[inline]
fn is_rtl_char(c: char) -> bool {
    matches!(
        c as u32,
        0x0590..=0x05FF // Hebrew
        | 0x0600..=0x06FF // Arabic
        | 0x0750..=0x077F // Arabic Supplement
        | 0x08A0..=0x08FF // Arabic Extended-A
        | 0xFB1D..=0xFB4F // Hebrew presentation forms
        | 0xFB50..=0xFDFF // Arabic Presentation Forms-A
        | 0xFE70..=0xFEFF // Arabic Presentation Forms-B
    )
}

/// True for a Hebrew letter (base block + alphabetic presentation forms). Used to
/// segment a run into Hebrew "words" for the final-form orientation test.
#[inline]
pub(crate) fn is_hebrew_char(c: char) -> bool {
    matches!(c as u32, 0x0590..=0x05FF | 0xFB1D..=0xFB4F)
}

/// True for a Hebrew *final* (sofit) letter form: kaf ך, mem ם, nun ן, pe ף,
/// tsadi ץ. In **logical** order a final form may only sit at the END of a word;
/// in **visual** (pre-reversed) order it surfaces at the word's start/interior.
/// This positional asymmetry is the signal used to tell the two orders apart.
#[inline]
fn is_hebrew_final_form(c: char) -> bool {
    matches!(
        c,
        '\u{05DA}' | '\u{05DD}' | '\u{05DF}' | '\u{05E3}' | '\u{05E5}'
    )
}

/// Decide whether a run's characters need flipping visual→logical, and if so
/// return the reordered string; `None` leaves the run untouched.
///
/// Some PDF producers store right-to-left text in **visual** (already-laid-out,
/// reversed) order rather than logical/Unicode order. Extracting such a run
/// verbatim yields mirror-image words (e.g. Hebrew `תנידמ` for the logical
/// `מדינת`). We detect RTL runs and, when they look visual, reverse the scalar
/// sequence to recover logical order so the text is readable and editable.
///
/// Guarding against double-reversal of a run that is *already* logical uses the
/// Hebrew final-form positional rule:
/// - any final form NOT at the end of its word ⇒ **visual** ⇒ reverse;
/// - finals present and every one ends its word ⇒ **logical** ⇒ keep as-is;
/// - no Hebrew finals at all (the ambiguous case) ⇒ reverse, since these
///   producers lay out the whole document visually.
///
/// Arabic-only runs (no Hebrew, so no final-form heuristic) are reversed when
/// RTL is the dominant script. Runs without any RTL character return `None`,
/// leaving Latin/CJK text (and its order) completely unchanged.
fn reorder_visual_rtl(text: &str) -> Option<String> {
    // Fast path: nothing right-to-left → never touch the run (LTR preserved).
    if !text.chars().any(is_rtl_char) {
        return None;
    }

    let has_hebrew = text.chars().any(is_hebrew_char);
    let should_reverse = if has_hebrew {
        hebrew_run_is_visual(text)
    } else {
        // Arabic (no Hebrew): reverse when RTL strictly dominates the strong
        // characters of the run — i.e. a genuinely right-to-left run.
        matches!(
            crate::text::run_direction(text),
            crate::text::Direction::Rtl
        )
    };

    should_reverse.then(|| {
        // A plain character reversal flips a number the producer drew visually
        // (`0101` laid out right-to-left arrives as `1010`), because digits are
        // weak LTR and keep their own order inside a right-to-left line. The bidi
        // reorder reverses the right-to-left segments and leaves the numbers
        // alone — the same treatment `recon::lines::unmirror_piece` applies to a
        // piece it proves is mirrored.
        let atoms: Vec<String> = text.chars().map(|c| c.to_string()).collect();
        let refs: Vec<&str> = atoms.iter().map(|a| a.as_str()).collect();
        let order = crate::html::bidi::reorder(&refs, 1);
        let reordered: String = order.iter().map(|&i| refs[i]).collect();
        mirror_brackets(&reordered)
    })
}

/// Swap each bidi-mirrored bracket character for its mirror pair.
///
/// When a visual-order RTL run is reversed to recover logical order, paired
/// brackets (parentheses, square brackets, angle brackets, etc.) end up in the
/// wrong orientation: a visual `(` that opened on the right becomes a logical
/// `(` on the left, where it should be `)`. This function maps every Unicode
/// `Bidi_Mirrored` character to its counterpart so the reversed string reads
/// correctly in logical order. Characters without a mirror pair pass through
/// unchanged.
fn mirror_brackets(s: &str) -> String {
    s.chars().map(mirror_char).collect()
}

/// Return the bidi mirror of `c`, or `c` itself if it has no mirror pair.
///
/// The table covers all 64 pairs from the Unicode `Bidi_Mirrored` property
/// (identical to the `BRACKET_PAIRS` table in `html::bidi`).
pub(crate) fn mirror_char(c: char) -> char {
    match c {
        '\u{0028}' => '\u{0029}', // ( → )
        '\u{0029}' => '\u{0028}', // ) → (
        '\u{005B}' => '\u{005D}', // [ → ]
        '\u{005D}' => '\u{005B}', // ] → [
        '\u{007B}' => '\u{007D}', // { → }
        '\u{007D}' => '\u{007B}', // } → {
        '\u{0F3A}' => '\u{0F3B}', // TIBETAN MARK GUG RTAGS GYON → GYAS
        '\u{0F3B}' => '\u{0F3A}',
        '\u{0F3C}' => '\u{0F3D}', // TIBETAN MARK ANG KHANG GYON → GYAS
        '\u{0F3D}' => '\u{0F3C}',
        '\u{169B}' => '\u{169C}', // OGHAM FEATHER MARK → REVERSED
        '\u{169C}' => '\u{169B}',
        '\u{2045}' => '\u{2046}', // ⁅ → ⁆
        '\u{2046}' => '\u{2045}',
        '\u{207D}' => '\u{207E}', // superscript ( → )
        '\u{207E}' => '\u{207D}',
        '\u{208D}' => '\u{208E}', // subscript ( → )
        '\u{208E}' => '\u{208D}',
        '\u{2308}' => '\u{2309}', // ⌈ → ⌉
        '\u{2309}' => '\u{2308}',
        '\u{230A}' => '\u{230B}', // ⌊ → ⌋
        '\u{230B}' => '\u{230A}',
        '\u{2329}' => '\u{232A}', // 〈 → 〉
        '\u{232A}' => '\u{2329}',
        '\u{2768}' => '\u{2769}', // medium ( → )
        '\u{2769}' => '\u{2768}',
        '\u{276A}' => '\u{276B}', // medium flattened ( → )
        '\u{276B}' => '\u{276A}',
        '\u{276C}' => '\u{276D}', // medium angle < → >
        '\u{276D}' => '\u{276C}',
        '\u{276E}' => '\u{276F}', // heavy angle quotation < → >
        '\u{276F}' => '\u{276E}',
        '\u{2770}' => '\u{2771}', // heavy angle ( → )
        '\u{2771}' => '\u{2770}',
        '\u{2772}' => '\u{2773}', // light tortoise shell ( → )
        '\u{2773}' => '\u{2772}',
        '\u{2774}' => '\u{2775}', // medium curly { → }
        '\u{2775}' => '\u{2774}',
        '\u{27C5}' => '\u{27C6}', // s-shaped bag delimiter
        '\u{27C6}' => '\u{27C5}',
        '\u{27E6}' => '\u{27E7}', // ⟦ → ⟧
        '\u{27E7}' => '\u{27E6}',
        '\u{27E8}' => '\u{27E9}', // ⟨ → ⟩
        '\u{27E9}' => '\u{27E8}',
        '\u{27EA}' => '\u{27EB}', // ⟪ → ⟫
        '\u{27EB}' => '\u{27EA}',
        '\u{27EC}' => '\u{27ED}', // ⟬ → ⟭
        '\u{27ED}' => '\u{27EC}',
        '\u{27EE}' => '\u{27EF}', // ⟮ → ⟯
        '\u{27EF}' => '\u{27EE}',
        '\u{2983}' => '\u{2984}', // ⦃ → ⦄
        '\u{2984}' => '\u{2983}',
        '\u{2985}' => '\u{2986}', // ⦅ → ⦆
        '\u{2986}' => '\u{2985}',
        '\u{2987}' => '\u{2988}', // ⦇ → ⦈
        '\u{2988}' => '\u{2987}',
        '\u{2989}' => '\u{298A}', // ⦉ → ⦊
        '\u{298A}' => '\u{2989}',
        '\u{298B}' => '\u{298C}', // ⦋ → ⦌
        '\u{298C}' => '\u{298B}',
        '\u{298D}' => '\u{298E}', // ⦍ → ⦎
        '\u{298E}' => '\u{298D}',
        '\u{298F}' => '\u{2990}', // ⦏ → ⦐
        '\u{2990}' => '\u{298F}',
        '\u{2991}' => '\u{2992}', // ⦑ → ⦒
        '\u{2992}' => '\u{2991}',
        '\u{2993}' => '\u{2994}', // ⦓ → ⦔
        '\u{2994}' => '\u{2993}',
        '\u{2995}' => '\u{2996}', // ⦕ → ⦖
        '\u{2996}' => '\u{2995}',
        '\u{2997}' => '\u{2998}', // ⦗ → ⦘
        '\u{2998}' => '\u{2997}',
        '\u{29D8}' => '\u{29D9}', // ⧘ → ⧙
        '\u{29D9}' => '\u{29D8}',
        '\u{29DA}' => '\u{29DB}', // ⧚ → ⧛
        '\u{29DB}' => '\u{29DA}',
        '\u{29FC}' => '\u{29FD}', // ⧼ → ⧽
        '\u{29FD}' => '\u{29FC}',
        '\u{2E22}' => '\u{2E23}', // ⸢ → ⸣
        '\u{2E23}' => '\u{2E22}',
        '\u{2E24}' => '\u{2E25}', // ⸤ → ⸥
        '\u{2E25}' => '\u{2E24}',
        '\u{2E26}' => '\u{2E27}', // ⸦ → ⸧
        '\u{2E27}' => '\u{2E26}',
        '\u{2E28}' => '\u{2E29}', // ⸨ → ⸩
        '\u{2E29}' => '\u{2E28}',
        '\u{3008}' => '\u{3009}', // 〈 → 〉 CJK angle
        '\u{3009}' => '\u{3008}',
        '\u{300A}' => '\u{300B}', // 《 → 》
        '\u{300B}' => '\u{300A}',
        '\u{300C}' => '\u{300D}', // 「 → 」
        '\u{300D}' => '\u{300C}',
        '\u{300E}' => '\u{300F}', // 『 → 』
        '\u{300F}' => '\u{300E}',
        '\u{3010}' => '\u{3011}', // 【 → 】
        '\u{3011}' => '\u{3010}',
        '\u{3014}' => '\u{3015}', // 〔 → 〕
        '\u{3015}' => '\u{3014}',
        '\u{3016}' => '\u{3017}', // 〖 → 〗
        '\u{3017}' => '\u{3016}',
        '\u{3018}' => '\u{3019}', // 〘 → 〙
        '\u{3019}' => '\u{3018}',
        '\u{301A}' => '\u{301B}', // 〚 → 〛
        '\u{301B}' => '\u{301A}',
        '\u{FE59}' => '\u{FE5A}', // small ( → )
        '\u{FE5A}' => '\u{FE59}',
        '\u{FE5B}' => '\u{FE5C}', // small { → }
        '\u{FE5C}' => '\u{FE5B}',
        '\u{FE5D}' => '\u{FE5E}', // small tortoise shell ( → )
        '\u{FE5E}' => '\u{FE5D}',
        '\u{FF08}' => '\u{FF09}', // fullwidth ( → )
        '\u{FF09}' => '\u{FF08}',
        '\u{FF3B}' => '\u{FF3D}', // fullwidth [ → ]
        '\u{FF3D}' => '\u{FF3B}',
        '\u{FF5B}' => '\u{FF5D}', // fullwidth { → }
        '\u{FF5D}' => '\u{FF5B}',
        '\u{FF5F}' => '\u{FF60}', // fullwidth ⦅ → ⦆
        '\u{FF60}' => '\u{FF5F}',
        '\u{FF62}' => '\u{FF63}', // halfwidth 「 → 」
        '\u{FF63}' => '\u{FF62}',
        other => other,
    }
}

/// Whether a Hebrew-bearing run is stored in **visual** (reversed) order, per the
/// final-form positional rule documented on [`reorder_visual_rtl`]. Segments the
/// run into maximal Hebrew letter spans ("words") and inspects where final forms
/// fall within each.
pub(crate) fn hebrew_run_is_visual(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut misplaced_final = false; // a final form not closing its word ⇒ visual
    let mut well_placed_final = false; // a final form ending its word ⇒ logical
    let mut i = 0;
    while i < chars.len() {
        if !is_hebrew_char(chars[i]) {
            i += 1;
            continue;
        }
        // Consume one maximal Hebrew word [i, j).
        let start = i;
        let mut j = i;
        while j < chars.len() && is_hebrew_char(chars[j]) {
            j += 1;
        }
        let last = j - 1;
        for (k, &c) in chars.iter().enumerate().take(j).skip(start) {
            if is_hebrew_final_form(c) {
                if k == last {
                    well_placed_final = true;
                } else {
                    misplaced_final = true;
                }
            }
        }
        i = j;
    }
    // A final form out of place proves visual order. Otherwise, only treat the
    // run as already-logical when there is positive evidence (a well-placed
    // final); with no finals at all, default to reversing (visual producers).
    misplaced_final || !well_placed_final
}

/// A form XObject resolved for text extraction: its decoded content stream, the
/// per-font decoders built from *its own* `/Resources /Font` (falling back to the
/// page's), and its `/Matrix` (form unit space → the space in which it is drawn,
/// default identity). Returned by a [`extract_text_runs_resolved`] resolver when
/// it recognises a `Do` operand as a `/Subtype /Form` XObject.
#[derive(Clone, Debug)]
pub struct FormXObject {
    /// The form's decoded content stream.
    pub content: Vec<u8>,
    /// Per-font decoders for the form's content (its `/Resources /Font`, with the
    /// page's as a fallback per the inheritance rule).
    pub fns: FontDecoders,
    /// Per-font styles for the form's content (family/bold/italic + raw
    /// `/BaseFont`), built from the form's own `/Resources /Font` over the page's,
    /// exactly like [`fns`](FormXObject::fns). Resolving against this keeps form
    /// text styled with the form's fonts, not the page's.
    pub styles: FontStyles,
    /// The form's `/Matrix` (default identity).
    pub matrix: Matrix,
    /// The form's `/BBox` in form space, when supplied by the document resolver.
    /// It is an implicit clip, transformed through `matrix` and the active CTM.
    pub bbox: Option<[f64; 4]>,
    /// The form XObject's object id `(number, generation)`, when it is an
    /// indirect object. Threaded into a per-path visited set so a form that
    /// references itself (directly or transitively) is expanded at most once on
    /// any recursion path — the runtime cycle guard, complementing the depth cap.
    pub ref_id: Option<(u32, u16)>,
}

/// Max recursion depth for nested form XObjects (`Do` inside a form inside a
/// form …). Beyond this we stop descending and return what we have — a guard
/// against pathological nesting, complementing the resolver's cycle set.
pub const MAX_FORM_DEPTH: usize = 12;

/// A sentinel `op_position` for runs that live **inside a form XObject**, not in
/// the page's top-level operation list. The top-level op index is meaningless
/// for them, so we flag them rather than report a bogus position. (No consumer
/// edits a form-XObject run by op position; editing targets top-level runs.)
pub const NESTED_OP_POSITION: usize = usize::MAX;

/// List the text runs in a decoded content stream, **recursing into form
/// XObjects** invoked via `Do`. `initial_ctm` seeds the CTM (use
/// [`Matrix::IDENTITY`] at the top level); recursed forms start from the CTM in
/// effect at their `Do`, composed with the form's `/Matrix`, so nested text is
/// gathered correctly. `resolve_form(name)` maps an XObject resource name to a
/// [`FormXObject`] (its content, fonts and matrix) when it is a form, or `None`
/// for image/unresolvable XObjects (ignored, the historical behaviour).
///
/// Runs are returned in document order: each form's runs are appended at the
/// point its `Do` is reached. `depth` is the current nesting level; recursion
/// stops past [`MAX_FORM_DEPTH`]. The `index` field is reassigned sequentially
/// over the whole flattened result; form-XObject runs carry
/// [`NESTED_OP_POSITION`] as their `op_position`.
pub fn extract_text_runs_resolved(
    content: &[u8],
    fonts: &FontDecoders,
    initial_ctm: Matrix,
    resolve_form: &dyn Fn(&[u8]) -> Option<FormXObject>,
    depth: usize,
) -> Result<Vec<TextRun>> {
    let mut visited: BTreeSet<(u32, u16)> = BTreeSet::new();
    let mut runs = text_runs_inner(
        content,
        fonts,
        initial_ctm,
        resolve_form,
        depth,
        &mut visited,
    )?;
    // Renumber so `index` is sequential over the whole (possibly flattened) list.
    for (i, run) in runs.iter_mut().enumerate() {
        run.index = i;
    }
    Ok(runs)
}

/// Recursive worker for [`extract_text_runs_resolved`], threading the per-path
/// `visited` set of form object-refs (the runtime cycle guard).
fn text_runs_inner(
    content: &[u8],
    fonts: &FontDecoders,
    initial_ctm: Matrix,
    resolve_form: &dyn Fn(&[u8]) -> Option<FormXObject>,
    depth: usize,
    visited: &mut BTreeSet<(u32, u16)>,
) -> Result<Vec<TextRun>> {
    let operations = parse_content(content)?;
    let mut runs = Vec::new();
    let fallback = TextDecoder::winansi();
    let mut current: &TextDecoder = &fallback;

    // Track the CTM (graphics state) so a `Do` recurses with the right matrix.
    // Only `cm`/`q`/`Q` affect it; text matrices don't change the CTM.
    let mut ctm = initial_ctm;
    let mut ctm_stack: Vec<Matrix> = Vec::new();
    let nested = depth > 0;
    // Drop everything inside a baked `/GPHF` running header/footer span: its text
    // is shown only by rendering the band (lot B), never surfaced as an editable
    // body run. The span is self-balanced (`q … Q` inside), so skipping it whole
    // leaves the CTM stack untouched. The skip must match `nth_text_run` exactly
    // so extraction and the index-based editing APIs stay aligned.
    let mut gphf = MarkedContentScope::new(GPHF_MARKER);

    for (op_position, operation) in operations.iter().enumerate() {
        if gphf.observe(operation) {
            continue;
        }
        match operation.operator.as_slice() {
            b"q" => ctm_stack.push(ctm),
            b"Q" => {
                if let Some(m) = ctm_stack.pop() {
                    ctm = m;
                }
            }
            b"cm" => {
                let n = nums(operation);
                if n.len() == 6 {
                    ctm = Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]).then(&ctm);
                }
            }
            b"Tf" => {
                if let Some(Object::Name(name)) = operation.operands.first() {
                    current = fonts.get(name).unwrap_or(&fallback);
                }
            }
            b"Do" => {
                if depth >= MAX_FORM_DEPTH {
                    continue;
                }
                if let Some(name) = operation.operands.iter().find_map(|o| o.as_name()) {
                    if let Some(form) = resolve_form(name) {
                        // Runtime cycle guard: skip a form already on this path.
                        if form.ref_id.is_some_and(|id| visited.contains(&id)) {
                            continue;
                        }
                        // Child CTM: form unit space → its `/Matrix` → the CTM in
                        // effect at this `Do`. Gives page-space coordinates after
                        // the recursion's own bounds composition.
                        let child_ctm = form.matrix.then(&ctm);
                        let pushed = form.ref_id.map(|id| visited.insert(id)).unwrap_or(false);
                        if let Ok(child) = text_runs_inner(
                            &form.content,
                            &form.fns,
                            child_ctm,
                            resolve_form,
                            depth + 1,
                            visited,
                        ) {
                            runs.extend(child);
                        }
                        if pushed {
                            if let Some(id) = form.ref_id {
                                visited.remove(&id);
                            }
                        }
                    }
                }
            }
            _ if is_text_show(&operation.operator) => {
                runs.push(TextRun {
                    index: runs.len(),
                    operator: operation.operator.clone(),
                    text: decode_operand_text(&operation.operands, current),
                    op_position: if nested {
                        NESTED_OP_POSITION
                    } else {
                        op_position
                    },
                });
            }
            _ => {}
        }
    }
    Ok(runs)
}

/// List the text runs in a decoded content stream, decoding each with the
/// active font's [`TextDecoder`] (selected by the `Tf` operator). Fonts not in
/// `fonts` — and the state before any `Tf` — fall back to WinAnsi. Does **not**
/// descend into form XObjects; use [`extract_text_runs_resolved`] (with a
/// resolver) for that.
pub fn extract_text_runs_with(content: &[u8], fonts: &FontDecoders) -> Result<Vec<TextRun>> {
    extract_text_runs_resolved(content, fonts, Matrix::IDENTITY, &|_| None, 0)
}

/// List the text runs in a decoded content stream using WinAnsi decoding.
pub fn extract_text_runs(content: &[u8]) -> Result<Vec<TextRun>> {
    extract_text_runs_with(content, &FontDecoders::new())
}

fn nth_text_run(operations: &[Operation], index: usize) -> Result<usize> {
    let mut seen = 0usize;
    // Skip baked `/GPHF` header/footer runs so the ordinal matches extraction
    // (`text_runs_inner`) exactly — editing run *N* must hit the same body run the
    // host saw, never a header/footer run that no longer appears in the list.
    let mut gphf = MarkedContentScope::new(GPHF_MARKER);
    for (pos, op) in operations.iter().enumerate() {
        if gphf.observe(op) {
            continue;
        }
        if is_text_show(&op.operator) {
            if seen == index {
                return Ok(pos);
            }
            seen += 1;
        }
    }
    Err(EngineError::Missing(format!("text run #{index}")))
}

/// Encode a string for a single-byte WinAnsi font. CID/Type0 (2-byte) fonts are
/// handled by the font-aware path.
fn encode_single_byte(text: &str) -> Vec<u8> {
    crate::font::encode_winansi(text)
}

/// Remove the `index`-th text run, preserving every other operator.
pub fn remove_text_run(content: &[u8], index: usize) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let pos = nth_text_run(&operations, index)?;
    operations.remove(pos);
    Ok(encode_content(&operations))
}

/// Replace the `index`-th text run's text, keeping its position and font.
/// WinAnsi single-byte encoding — correct for base-14 and simple TrueType fonts.
/// Type0/Identity-H runs (2-byte glyph ids) must use
/// [`replace_text_run_encoded`] with pre-encoded glyph bytes.
pub fn replace_text_run(content: &[u8], index: usize, new_text: &str) -> Result<Vec<u8>> {
    replace_text_run_encoded(
        content,
        index,
        encode_single_byte(new_text),
        StringKind::Literal,
    )
}

/// Replace the `index`-th text run's operand with **pre-encoded** bytes,
/// preserving its position and font. `kind` selects the on-wire form: `Hex`
/// (`<...>`) for 2-byte CID/Identity-H glyph ids (bytes round-trip exactly,
/// embedded NULs and all), `Literal` (`(...)`) for single-byte WinAnsi. This is
/// the font-agnostic primitive behind text editing — the caller (the
/// [`Document`](crate::Document) layer) inspects the run's font and encodes
/// accordingly so modify works with *any* font.
pub fn replace_text_run_encoded(
    content: &[u8],
    index: usize,
    encoded: Vec<u8>,
    kind: StringKind,
) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let pos = nth_text_run(&operations, index)?;
    let operand = Object::String(encoded, kind);
    let operation = &mut operations[pos];
    match operation.operator.as_slice() {
        // `Tj` and `'` (next-line-show) both take a single string operand; the
        // `'` keeps its implicit line move by preserving the operator.
        b"Tj" | b"'" => operation.operands = vec![operand],
        // `"` is `aw ac string "` — preserve the spacing operands, swap the text.
        b"\"" => {
            let aw = operation
                .operands
                .first()
                .cloned()
                .unwrap_or(Object::Integer(0));
            let ac = operation
                .operands
                .get(1)
                .cloned()
                .unwrap_or(Object::Integer(0));
            operation.operands = vec![aw, ac, operand];
        }
        // TJ: collapse the positioned array to a single string.
        _ => operation.operands = vec![Object::Array(vec![operand])],
    }
    Ok(encode_content(&operations))
}

/// One show "atom": a glyph code (1 byte for simple fonts, 2 for Identity-H/CID)
/// or a `TJ` kerning adjustment (1000-em units). Splitting a run preserves these
/// exactly, so positioning (advances + kerning) survives the split.
#[derive(Debug, Clone)]
enum ShowAtom {
    /// One glyph's raw code bytes (as they appear on the wire) and the UTF-16
    /// length of its decoded text (0 for a code that decodes to nothing).
    Glyph { bytes: Vec<u8>, utf16: usize },
    /// A `TJ` position adjustment between glyphs (positive moves left).
    Kern(f64),
}

/// Split a text-show operation's operands into ordered [`ShowAtom`]s (glyph codes
/// plus `TJ` kerns), using `decoder` to size each code (1 vs 2 bytes) and measure
/// its decoded UTF-16 length. A simple show (`Tj`, the quote and double-quote
/// next-line variants) yields only glyph atoms; a `TJ` array interleaves kerns.
/// The `kind` of the first string operand is returned so re-emitted strings keep
/// the same on-wire form (`Hex` for 2-byte CID, `Literal`/`Hex` as original).
fn run_atoms(
    operands: &[Operation],
    pos: usize,
    decoder: &TextDecoder,
) -> (Vec<ShowAtom>, StringKind) {
    let op = &operands[pos];
    let mut atoms = Vec::new();
    let mut kind = StringKind::Literal;
    let mut first_string = true;
    let push_string = |atoms: &mut Vec<ShowAtom>, bytes: &[u8], decoder: &TextDecoder| {
        if decoder.two_byte {
            let mut i = 0;
            while i + 1 < bytes.len() {
                let code = [bytes[i], bytes[i + 1]];
                let utf16 = decoder.decode(&code).encode_utf16().count();
                atoms.push(ShowAtom::Glyph {
                    bytes: code.to_vec(),
                    utf16,
                });
                i += 2;
            }
        } else {
            for &b in bytes {
                let utf16 = decoder.decode(&[b]).encode_utf16().count();
                atoms.push(ShowAtom::Glyph {
                    bytes: vec![b],
                    utf16,
                });
            }
        }
    };
    let handle_object = |atoms: &mut Vec<ShowAtom>,
                         kind: &mut StringKind,
                         first: &mut bool,
                         obj: &Object| {
        match obj {
            Object::String(bytes, k) => {
                if *first {
                    *kind = *k;
                    *first = false;
                }
                push_string(atoms, bytes, decoder);
            }
            Object::Integer(_) | Object::Real(_) => {
                atoms.push(ShowAtom::Kern(obj.as_f64().unwrap_or(0.0)));
            }
            _ => {}
        }
    };
    match op.operator.as_slice() {
        b"\"" => {
            // `aw ac string "` — only the third operand is the show string.
            if let Some(s) = op.operands.get(2) {
                handle_object(&mut atoms, &mut kind, &mut first_string, s);
            }
        }
        b"Tj" | b"'" => {
            if let Some(s) = op.operands.first() {
                handle_object(&mut atoms, &mut kind, &mut first_string, s);
            }
        }
        _ => {
            // TJ: array of strings + numbers.
            if let Some(Object::Array(items)) = op.operands.first() {
                for item in items {
                    handle_object(&mut atoms, &mut kind, &mut first_string, item);
                }
            }
        }
    }
    (atoms, kind)
}

/// Emit a `TJ` (or single `Tj` when there is exactly one glyph string and no
/// kern) showing `atoms`. Consecutive glyph atoms are merged into one string
/// operand; kerns stay as numbers. The text position advances exactly as the
/// original would for this slice.
fn emit_atoms(atoms: &[ShowAtom], kind: StringKind) -> Operation {
    let mut array: Vec<Object> = Vec::new();
    let mut run_bytes: Vec<u8> = Vec::new();
    let flush = |array: &mut Vec<Object>, run_bytes: &mut Vec<u8>| {
        if !run_bytes.is_empty() {
            array.push(Object::String(std::mem::take(run_bytes), kind));
        }
    };
    for atom in atoms {
        match atom {
            ShowAtom::Glyph { bytes, .. } => run_bytes.extend_from_slice(bytes),
            ShowAtom::Kern(n) => {
                flush(&mut array, &mut run_bytes);
                array.push(Object::Real(*n));
            }
        }
    }
    flush(&mut array, &mut run_bytes);
    // A single string with no kern can be a plain `Tj`; otherwise `TJ`.
    if array.len() == 1 {
        if let Some(Object::String(_, _)) = array.first() {
            return Operation {
                operator: b"Tj".to_vec(),
                operands: array,
            };
        }
    }
    Operation {
        operator: b"TJ".to_vec(),
        operands: vec![Object::Array(array)],
    }
}

/// A per-character-range style override for [`set_text_run_style`]. Every field
/// is optional: `None` leaves that aspect at the run's inherited value, so a span
/// changes only what it names. Mirrors the run-relevant subset of
/// [`model::edit::StylePatch`](crate::model::StylePatch) (the SDK `GigaStylePatch`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextStylePatch {
    /// Fill (non-stroking) colour `[r, g, b]`, `0.0..=1.0` per channel → `rg`.
    pub color: Option<[f64; 3]>,
    /// Font size in points → a `Tf <font> <size>` for the sub-run.
    pub size_pt: Option<f64>,
    /// Embolden the sub-run. When `font_swap` is set (a bold variant resource the
    /// [`Document`](crate::Document) layer resolved) the font is swapped; otherwise
    /// faux-bold via text render mode 2 (fill+stroke) with a hairline stroke.
    pub bold: Option<bool>,
    /// Italicise the sub-run. Honoured only via `font_swap` (an italic/oblique
    /// variant); with no variant it is a documented no-op (a content-stream edit
    /// cannot shear glyphs without disturbing the run's positioning).
    pub italic: Option<bool>,
    /// Underline the sub-run (a thin filled rule drawn just below the baseline).
    pub underline: Option<bool>,
    /// Strike-through the sub-run (a thin filled rule across the x-height).
    pub strike: Option<bool>,
    /// A bold/italic **variant font resource name** (the `Tf` operand, no leading
    /// `/`) the [`Document`](crate::Document) layer registered/located for this
    /// span. When set, `bold`/`italic` swap to it instead of faux-styling.
    pub font_swap: Option<Vec<u8>>,
}

impl TextStylePatch {
    /// True when a style operator would be emitted inline for this span (so its
    /// sub-run must be wrapped in `q … Q`). A pure underline/strike patch returns
    /// `false`: it draws page-space rules but shows the slice with its original
    /// style, no inline state change.
    fn emits_inline_state(&self) -> bool {
        self.color.is_some()
            || self.size_pt.is_some()
            || self.font_swap.is_some()
            || self.bold == Some(true)
    }
}

/// The `Tf` font resource name **and** size operand in force for the `index`-th
/// text run (the last `Tf` before it), or `None` for either if unset. The size is
/// the raw text-space operand (not scaled by the CTM); [`set_text_run_style`]
/// uses it to keep a requested point size in the run's own text scale.
fn text_run_tf(operations: &[Operation], index: usize) -> (Option<Vec<u8>>, Option<f64>) {
    let mut name: Option<Vec<u8>> = None;
    let mut size: Option<f64> = None;
    let mut seen = 0usize;
    // Ignore a baked `/GPHF` header/footer span entirely: its `Tf` is inside a
    // `q … Q` that restores the prior font, so it is never in force for a body
    // run; counting and font tracking must both skip it to match `nth_text_run`.
    let mut gphf = MarkedContentScope::new(GPHF_MARKER);
    for op in operations {
        if gphf.observe(op) {
            continue;
        }
        if op.operator == b"Tf" {
            if let Some(Object::Name(n)) = op.operands.first() {
                name = Some(n.clone());
            }
            size = op.operands.get(1).and_then(Object::as_f64);
        } else if is_text_show(&op.operator) {
            if seen == index {
                break;
            }
            seen += 1;
        }
    }
    (name, size)
}

/// An operator with no operands.
fn op0(operator: &[u8]) -> Operation {
    Operation {
        operator: operator.to_vec(),
        operands: Vec::new(),
    }
}

/// The `[start, end)` advance fractions of an atom slice within the whole run,
/// using real glyph widths when the font carries them (an even split otherwise).
/// Drives where an underline/strike rule sits within the run's page-space bounds.
fn slice_fraction(atoms: &[ShowAtom], a: usize, b: usize, decoder: &TextDecoder) -> (f64, f64) {
    // Advance of one atom in arbitrary units (real width, or 1.0 per glyph).
    let adv = |atom: &ShowAtom| -> f64 {
        match atom {
            ShowAtom::Glyph { bytes, .. } => decoder.string_advance(bytes, 1000.0).unwrap_or(500.0),
            ShowAtom::Kern(n) => -n, // TJ adjustment (positive moves left)
        }
    };
    let total: f64 = atoms.iter().map(adv).sum::<f64>().max(f64::EPSILON);
    let before: f64 = atoms[..a].iter().map(adv).sum();
    let within: f64 = atoms[a..b].iter().map(adv).sum();
    (
        (before / total).clamp(0.0, 1.0),
        ((before + within) / total).clamp(0.0, 1.0),
    )
}

/// Push a thin filled rule (`re … f`) spanning `[frac_a, frac_b]` of `bounds`'
/// width at vertical position `y_frac` of its height, in the run's fill colour
/// (or black). Used for underline (`y_frac≈0.08`) and strike (`≈0.42`).
trait PushRule {
    fn push_rule(
        &mut self,
        bounds: Bounds,
        frac_a: f64,
        frac_b: f64,
        y_frac: f64,
        color: Option<[f64; 3]>,
    );
}
impl PushRule for Vec<Operation> {
    fn push_rule(
        &mut self,
        bounds: Bounds,
        frac_a: f64,
        frac_b: f64,
        y_frac: f64,
        color: Option<[f64; 3]>,
    ) {
        let x0 = bounds.x + bounds.width * frac_a;
        let w = bounds.width * (frac_b - frac_a);
        if w <= 0.0 {
            return;
        }
        let thickness = (bounds.height * 0.05).max(0.4);
        let y = bounds.y + bounds.height * y_frac;
        self.push(op0(b"q"));
        let [r, g, b] = color.unwrap_or([0.0, 0.0, 0.0]);
        self.push(rgb_op(b"rg", r, g, b));
        self.push(Operation {
            operator: b"re".to_vec(),
            operands: vec![
                Object::Real(x0),
                Object::Real(y),
                Object::Real(w),
                Object::Real(thickness),
            ],
        });
        self.push(op0(b"f"));
        self.push(op0(b"Q"));
    }
}

/// Re-style **sub-ranges** of the `index`-th text run in place, splitting it so
/// each `[start, end)` UTF-16 span of the run's *decoded* text is shown with its
/// own [`TextStylePatch`] while the rest keeps the original style. Positioning is
/// preserved exactly: the run is partitioned at glyph-code boundaries (never
/// re-encoded — the original code bytes, including `TJ` kerning, are sliced and
/// re-emitted), and each styled sub-run is wrapped in `q … Q` so its colour / size
/// / font overrides apply to that slice only and the **text matrix advance still
/// carries across `Q`** (`Tm` is text-object state, not saved by `q`/`Q`). Spans
/// are clamped to the run's UTF-16 length and may be given in any order; bytes
/// outside every span keep the inherited style.
///
/// What each field emits for a styled slice (inside its `q … Q`):
/// - `color` → `r g b rg` (text fill colour).
/// - `size_pt` → `Tf <font> <size'>`, where `size'` rescales the run's own `Tf`
///   operand by `size_pt / effective_pt` so the CTM relationship is preserved.
/// - `bold` → swaps to `font_swap` when the [`Document`](crate::Document) layer
///   supplied a bold variant; otherwise faux-bold via `2 Tr` (fill+stroke) + a
///   hairline `w` proportional to the size.
/// - `italic` → swaps to `font_swap` (an italic/oblique variant) when available;
///   **no-op otherwise** (shearing glyphs in the stream would disturb advances).
/// - `underline` / `strike` → a thin filled rule drawn in **page space** after the
///   text block, spanning the slice's proportional sub-width (best-effort for
///   rotated runs).
///
/// Returns `Err(Missing)` when `index` does not resolve to a top-level text run
/// (e.g. it addresses form-XObject text), mirroring [`text_run_font_name`]'s
/// contract for a non-matching index — the [`Document`](crate::Document) wrapper
/// turns that into `false`.
pub fn set_text_run_style(
    content: &[u8],
    index: usize,
    spans: &[(usize, usize, TextStylePatch)],
    decoders: &FontDecoders,
) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    // Locate the run; `Err` here is the "index doesn't resolve" contract.
    let pos = nth_text_run(&operations, index)?;

    // No spans ⇒ nothing to do (keep the content byte-for-byte).
    if spans.is_empty() {
        return Ok(content.to_vec());
    }

    // The decoder for the run's font (for code sizing + UTF-16 measurement).
    let (tf_name, tf_size) = text_run_tf(&operations, index);
    let winansi = TextDecoder::winansi();
    let decoder = tf_name
        .as_ref()
        .and_then(|n| decoders.get(n))
        .unwrap_or(&winansi);

    let (atoms, kind) = run_atoms(&operations, pos, decoder);

    // UTF-16 offset of each glyph atom's start, and the run's total length.
    let mut starts: Vec<usize> = Vec::with_capacity(atoms.len());
    let mut total_u16 = 0usize;
    for atom in &atoms {
        starts.push(total_u16);
        if let ShowAtom::Glyph { utf16, .. } = atom {
            total_u16 += utf16;
        }
    }

    // Map a UTF-16 offset to its covering span's patch (last span wins on overlap).
    let span_at = |offset: usize| -> Option<&TextStylePatch> {
        let mut chosen: Option<&TextStylePatch> = None;
        for (s, e, patch) in spans {
            let (s, e) = (*s.min(&total_u16), *e.min(&total_u16));
            if s < e && offset >= s && offset < e {
                chosen = Some(patch); // later spans override earlier ones
            }
        }
        chosen
    };

    // The run's page-space bounds and effective point size (for underline/strike
    // rules and size rescaling), resolved from the same element view as the editor.
    let run_element = elements_from_ops(&operations, decoders, &BTreeMap::new())
        .into_iter()
        .filter(|e| e.kind == ElementKind::Text && !e.nested)
        .nth(index);
    let run_bounds = run_element.as_ref().and_then(|e| e.bounds);
    let effective_pt = run_element
        .as_ref()
        .and_then(|e| e.font_size)
        .filter(|s| *s > 0.0);

    // Walk the atoms, grouping maximal runs that share the same style. Each group
    // is re-emitted as one (optionally styled) show op.
    let mut groups: Vec<(usize, usize, Option<TextStylePatch>)> = Vec::new();
    let mut g_start = 0usize;
    let mut g_style: Option<TextStylePatch> =
        span_at(starts.first().copied().unwrap_or(0)).cloned();
    for (i, &offset) in starts.iter().enumerate().skip(1) {
        let here = span_at(offset).cloned();
        if here != g_style {
            groups.push((g_start, i, g_style.take()));
            g_start = i;
            g_style = here;
        }
    }
    if !atoms.is_empty() {
        groups.push((g_start, atoms.len(), g_style));
    }

    // Build the replacement operation list for the single show op at `pos`.
    let mut replacement: Vec<Operation> = Vec::new();
    let mut underlines: Vec<Operation> = Vec::new();
    for (a, b, style) in &groups {
        let slice = &atoms[*a..*b];
        let show = emit_atoms(slice, kind);
        match style {
            Some(patch)
                if patch.emits_inline_state()
                    || patch.underline == Some(true)
                    || patch.strike == Some(true) =>
            {
                if patch.emits_inline_state() {
                    replacement.push(op0(b"q"));
                    // Font swap (bold/italic variant) or size change → Tf.
                    let new_font = patch.font_swap.clone().or_else(|| tf_name.clone());
                    let new_size = match (patch.size_pt, effective_pt, tf_size) {
                        (Some(pt), Some(eff), Some(raw)) if eff > 0.0 => Some(raw * pt / eff),
                        (Some(pt), _, _) => Some(pt), // no CTM scale info: take pt directly
                        _ => None,
                    };
                    if patch.font_swap.is_some() || patch.size_pt.is_some() {
                        if let Some(name) = new_font {
                            replacement.push(Operation {
                                operator: b"Tf".to_vec(),
                                operands: vec![
                                    Object::Name(name),
                                    Object::Real(new_size.or(tf_size).unwrap_or(12.0)),
                                ],
                            });
                        }
                    }
                    if let Some([r, g, b]) = patch.color {
                        replacement.push(rgb_op(b"rg", r, g, b));
                    }
                    // Faux-bold (no variant): render mode 2 (fill+stroke) + a
                    // hairline stroke (~3% of the size) to thicken the glyphs.
                    if patch.bold == Some(true) && patch.font_swap.is_none() {
                        let pt = patch.size_pt.or(effective_pt).unwrap_or(12.0);
                        replacement.push(Operation {
                            operator: b"Tr".to_vec(),
                            operands: vec![Object::Integer(2)],
                        });
                        replacement.push(Operation {
                            operator: b"w".to_vec(),
                            operands: vec![Object::Real(pt * 0.03)],
                        });
                        if let Some([r, g, b]) = patch.color {
                            // Match stroke colour to the requested fill.
                            replacement.push(rgb_op(b"RG", r, g, b));
                        }
                    }
                    replacement.push(show);
                    replacement.push(op0(b"Q"));
                } else {
                    // Only underline/strike requested (no inline state change):
                    // show the original-styled slice unwrapped.
                    replacement.push(show);
                }
                // Page-space rules for this slice.
                if let Some(bounds) = run_bounds {
                    let (frac_a, frac_b) = slice_fraction(&atoms, *a, *b, decoder);
                    if patch.underline == Some(true) {
                        underlines.push_rule(bounds, frac_a, frac_b, 0.08, patch.color);
                    }
                    if patch.strike == Some(true) {
                        underlines.push_rule(bounds, frac_a, frac_b, 0.42, patch.color);
                    }
                }
            }
            _ => replacement.push(show), // unstyled (or no-op italic-only) slice
        }
    }

    // Splice: replace the single show op at `pos` with the group sequence.
    operations.splice(pos..=pos, replacement);
    // Append underline/strike rules at the very end (page space, outside BT…ET).
    operations.extend(underlines);
    Ok(encode_content(&operations))
}

/// The font **resource name** (the `Tf` operand, e.g. `b"GF7"`) in effect for
/// the `index`-th text run, or `None` if no font was selected before it. Lets
/// the [`Document`](crate::Document) layer resolve the run's font object and
/// encode a replacement for the right font program (simple vs Type0).
pub fn text_run_font_name(content: &[u8], index: usize) -> Result<Option<Vec<u8>>> {
    let operations = parse_content(content)?;
    let mut current: Option<Vec<u8>> = None;
    let mut seen = 0usize;
    // Skip a baked `/GPHF` header/footer span (its `Tf` is restored by the span's
    // `q … Q` and never applies to a body run), keeping the ordinal aligned with
    // `nth_text_run` so the right font is resolved for the run being edited.
    let mut gphf = MarkedContentScope::new(GPHF_MARKER);
    for op in &operations {
        if gphf.observe(op) {
            continue;
        }
        if op.operator == b"Tf" {
            if let Some(Object::Name(name)) = op.operands.first() {
                current = Some(name.clone());
            }
        } else if is_text_show(&op.operator) {
            if seen == index {
                return Ok(current);
            }
            seen += 1;
        }
    }
    Err(EngineError::Missing(format!("text run #{index}")))
}

// ─── shape / image / element operations ──────────────────────────────────────

fn is_path_construction(operator: &[u8]) -> bool {
    matches!(operator, b"m" | b"l" | b"c" | b"v" | b"y" | b"re" | b"h")
}

fn is_path_painting(operator: &[u8]) -> bool {
    matches!(
        operator,
        b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n"
    )
}

/// Numeric operands of an operation, as `f64`.
fn nums(op: &Operation) -> Vec<f64> {
    op.operands
        .iter()
        .filter_map(|o| match o {
            Object::Integer(i) => Some(*i as f64),
            Object::Real(r) => Some(*r),
            _ => None,
        })
        .collect()
}

/// Bounding box of a text run from its text/line matrix, the CTM, the font size
/// and the run's user-space advance `width` (real glyph advances when the font
/// carries widths, an average-advance estimate otherwise).
fn text_bounds(tm: &Matrix, ctm: &Matrix, font_size: f64, width: f64) -> Option<Bounds> {
    if font_size == 0.0 {
        return None;
    }
    let m = tm.then(ctm);
    let mut bb = BoundsBuilder::new();
    bb.add_through(&m, 0.0, -0.2 * font_size); // descender
    bb.add_through(&m, width, -0.2 * font_size);
    bb.add_through(&m, width, font_size); // ascender
    bb.add_through(&m, 0.0, font_size);
    bb.build()
}

/// Split a horizontal text-show op into visually contiguous [`TextSegment`]s at
/// large `TJ` position jumps, each with its own page-space [`Bounds`].
///
/// A justified/positioned run inserts big `TJ` kerning displacements to place
/// fragments; the run's `label` collapses those to literal spaces, so one overlay
/// box mis-tiles (fragments overlap / drift). Walking the [`ShowAtom`]s, we
/// accumulate the text-space pen `x` (glyph advances + kerns) and start a NEW
/// segment whenever a single displacement exceeds a quarter-em — a real gap/jump,
/// not intra-word kerning. Each segment's box is `text_bounds` at the run matrix
/// translated by the fragment's start `x`, so segments tile exactly as the
/// rasterizer paints them.
///
/// Returns **empty** unless the run actually split (≥ 2 segments): a normal run
/// needs none — its own [`ContentElement`] bounds already position it — keeping
/// the common case byte-identical. Caller must gate on horizontal LTR text
/// (RTL/vertical runs reorder/step differently and are left whole).
/// The run's total user-space advance AND its positioned [`TextSegment`]s, both
/// from ONE pen walk that mirrors the rasterizer's `show_text` exactly (glyph
/// width from `/Widths`·`/W`, `+ Tc [+ Tw]`, `· Tz`; `TJ` kern `-n/1000·fs·Tz`).
/// The caller feeds the advance back into the text matrix so the NEXT run starts
/// where the rasterizer's pen left it — inter-run and intra-run positions stay
/// consistent and rasterizer-exact. Segments are empty for a run with no internal
/// jump (its own box positions it); the advance is always returned.
// The 8 parameters mirror the rasterizer's full text state (Tc/Tw/Tz + matrices)
// one-to-one; bundling them into a struct would only rename the coupling.
#[allow(clippy::too_many_arguments)]
fn run_layout(
    op: &Operation,
    tm: &Matrix,
    ctm: &Matrix,
    font_size: f64,
    decoder: &TextDecoder,
    char_spacing: f64,
    word_spacing: f64,
    h_scale: f64,
) -> (f64, Vec<TextSegment>) {
    if font_size == 0.0 {
        return (0.0, Vec::new());
    }
    let (atoms, _kind) = run_atoms(std::slice::from_ref(op), 0, decoder);
    // Split at EVERY meaningful `TJ` displacement (not only big jumps): a single
    // overlay box renders its glyphs at their natural advance, so any kern left
    // *inside* a segment is silently dropped and the rest of the run drifts. A
    // per-em-fraction threshold ignores only sub-pixel micro-kerns (≈ noise);
    // every visible justification kern becomes a segment boundary, so each segment
    // is a contiguous glyph run positioned at its exact rasterizer pen x.
    let split = font_size * 0.02;
    // A *positioned* run needs per-word tiling: either a real `TJ` position jump, OR a
    // WIDE space glyph (a justification gap — `Tw` or a wide `/Widths` space). One
    // overlay box would render such gaps at the browser's natural (narrow) advance, so
    // the visible text drifts left and collides with the neighbouring runs. A plain
    // natural-flow run (no jump, only normal spaces) stays whole → it remains a single
    // inline-editable element. A space wider than half an em is the gap threshold
    // (a normal space is ≈ a quarter em).
    let positioned = atoms.iter().any(|a| match a {
        ShowAtom::Kern(n) => (-n / 1000.0 * font_size * h_scale).abs() > split,
        ShowAtom::Glyph { bytes, .. } => {
            let d = decoder.decode(bytes);
            let is_space = !d.is_empty() && d.chars().all(char::is_whitespace);
            is_space && {
                let mut adv =
                    decoder.string_advance(bytes, font_size).unwrap_or(0.0) + char_spacing;
                if bytes.as_slice() == [0x20] {
                    adv += word_spacing;
                }
                adv * h_scale > font_size * 0.5
            }
        }
    });
    // (text, start_x, end_x) in text space, relative to the run's matrix. Pen steps
    // mirror the rasterizer exactly (ISO 32000-1 §9.4.4): each glyph advances by
    // `(width + Tc [+ Tw for a single-byte space]) · Tz`, each `TJ` kern by
    // `-n/1000 · font_size · Tz`.
    // (text, start_x, end_x, total_kerning) in text space, relative to the run's
    // matrix. `total_kerning` accumulates intra-segment TJ adjustments (in text-space
    // units, 1/1000 em) so the host can compute the true rendered width.
    let mut segs: Vec<(String, f64, f64, f64)> = Vec::new();
    let mut seg_text = String::new();
    let mut seg_start = 0.0f64;
    let mut cur_x = 0.0f64;
    let mut seg_kerning = 0.0f64;
    for atom in &atoms {
        match atom {
            ShowAtom::Glyph { bytes, .. } => {
                let decoded = decoder.decode(bytes);
                let is_space =
                    !decoded.is_empty() && decoded.chars().all(char::is_whitespace);
                let width = decoder
                    .string_advance(bytes, font_size)
                    .unwrap_or(0.5 * font_size);
                let mut step = width + char_spacing;
                // `Tw` (word spacing) applies ONLY to the single-byte code 32
                // (ISO 32000-1 §9.3.3); a word BOUNDARY, though, is any glyph that
                // renders as whitespace (incl. a font-specific space code decoding to
                // U+0020), so a run whose spaces aren't byte 0x20 still tiles per word.
                if bytes.as_slice() == [0x20] {
                    step += word_spacing;
                }
                if positioned && is_space {
                    // Word boundary: close the word (glyphs only — the space is NEVER
                    // kept in a word box) and let the space advance tile as a GAP, so
                    // the next word starts at its exact rasterizer pen x. Holds for both
                    // a normal space and a wide justification space.
                    if !seg_text.is_empty() {
                        segs.push((std::mem::take(&mut seg_text), seg_start, cur_x, seg_kerning));
                        seg_kerning = 0.0;
                    }
                    cur_x += step * h_scale;
                    seg_start = cur_x;
                } else {
                    seg_text.push_str(&decoded);
                    cur_x += step * h_scale;
                }
            }
            ShowAtom::Kern(n) => {
                let disp = -n / 1000.0 * font_size * h_scale;
                if disp.abs() > split && !seg_text.is_empty() {
                    segs.push((std::mem::take(&mut seg_text), seg_start, cur_x, seg_kerning));
                    seg_kerning = 0.0;
                    cur_x += disp;
                    seg_start = cur_x;
                } else {
                    cur_x += disp;
                    // Intra-segment kern: accumulate in text-space units (n is already
                    // in 1/1000 em). The sign convention matches ISO 32000-1 §9.4.4:
                    // positive n = negative displacement (tighter), but we store the
                    // raw TJ value so the host can apply the same formula.
                    seg_kerning += *n;
                    // A kern between words (nothing accumulated) folds into the gap so
                    // the next word's box starts after it, not before.
                    if seg_text.is_empty() {
                        seg_start = cur_x;
                    }
                }
            }
        }
    }
    if !seg_text.is_empty() {
        segs.push((seg_text, seg_start, cur_x, seg_kerning));
    }
    // `cur_x` is the run's total advance in text space — what the pen (and the
    // next run) must move by.
    let advance = cur_x;
    // A PLAIN run keeps its single box (no segments): its own element bounds already
    // position it, and the common case stays byte-identical. A POSITIONED run emits
    // its fragments even when there is only ONE: the run's own bounds.x is the pen
    // BEFORE a wide leading gap (a `Tw`/wide-space justification space), but the
    // fragment carries the gap-folded start — so a single word after such a gap
    // (e.g. a footer's " financière") still tiles at its exact rasterizer pen x
    // instead of drifting left when the overlay renders the gap at browser width.
    if segs.is_empty() || (segs.len() < 2 && !positioned) {
        return (advance, Vec::new());
    }
    let segments = segs
        .into_iter()
        .filter(|(text, _, _, _)| !text.trim().is_empty())
        .filter_map(|(text, sx, ex, kern)| {
            let seg_tm = Matrix::translate(sx, 0.0).then(tm);
            text_bounds(&seg_tm, ctm, font_size, (ex - sx).max(0.0))
                .map(|bounds| TextSegment { text, bounds, word_spacing, char_spacing, total_kerning: kern })
        })
        .collect();
    (advance, segments)
}

/// The user-space advance of a text-show operand, summed from real glyph widths
/// (`Tj` string, or `TJ` array with its `1000`-em kerning adjustments applied).
/// `None` when the font has no width table — the caller then estimates.
fn text_run_advance(operands: &[Object], decoder: &TextDecoder, font_size: f64) -> Option<f64> {
    let mut total = 0.0;
    let mut measured = false;
    for operand in operands {
        match operand {
            Object::String(bytes, _) => {
                total += decoder.string_advance(bytes, font_size)?;
                measured = true;
            }
            Object::Array(items) => {
                for item in items {
                    match item {
                        Object::String(bytes, _) => {
                            total += decoder.string_advance(bytes, font_size)?;
                            measured = true;
                        }
                        // TJ number: a position adjustment in 1000-em units,
                        // subtracted from the advance (positive moves left).
                        Object::Integer(_) | Object::Real(_) => {
                            total -= item.as_f64().unwrap_or(0.0) * font_size / 1000.0;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    measured.then_some(total.max(0.0))
}

/// Bounding box of a **vertical** writing-mode run (ISO 32000-1 §9.4.4): glyphs
/// stack top-to-bottom from the pen, each centred on the vertical baseline by its
/// position vector. `tm` is the text matrix at the run start, `col_w` the glyph
/// column width (the first glyph's `w0`), `vx` the position-vector x (so the
/// column spans `[-vx, col_w - vx]` in text space), and `v_adv` the run's total
/// vertical displacement (<= 0, the pen moving down). The box covers the column
/// from the first glyph's top (`vy`) down past the last glyph.
fn vtext_bounds(
    tm: &Matrix,
    ctm: &Matrix,
    font_size: f64,
    col_w: f64,
    vx: f64,
    vy: f64,
    v_adv: f64,
) -> Option<Bounds> {
    if font_size == 0.0 {
        return None;
    }
    let m = tm.then(ctm);
    // Horizontal extent: the glyph column, centred on the baseline by `vx`.
    let (x0, x1) = (-vx, col_w - vx);
    // Vertical extent: from the first glyph's top (origin1 sits `vy` above the
    // pen) down through every glyph (`v_adv` <= 0) plus a glyph body's descent.
    let (y_top, y_bot) = (vy, v_adv - (font_size - vy).max(0.0));
    let mut bb = BoundsBuilder::new();
    bb.add_through(&m, x0, y_top);
    bb.add_through(&m, x1, y_top);
    bb.add_through(&m, x1, y_bot);
    bb.add_through(&m, x0, y_bot);
    bb.build()
}

/// The total **vertical** advance of a text-show operand in user-space points
/// (<= 0, the pen moving down): each 2-byte code's vertical displacement `w1y`,
/// with `TJ` numeric adjustments applied along the vertical axis (positive moves
/// the pen *up*, i.e. adds to the advance, mirroring the horizontal `TJ` sign).
/// Composite fonts only; `0.0` otherwise.
fn text_run_vadvance(operands: &[Object], decoder: &TextDecoder, font_size: f64) -> f64 {
    let mut total = 0.0;
    for operand in operands {
        match operand {
            Object::String(bytes, _) => {
                total += decoder.string_vertical_advance(bytes, font_size);
            }
            Object::Array(items) => {
                for item in items {
                    match item {
                        Object::String(bytes, _) => {
                            total += decoder.string_vertical_advance(bytes, font_size);
                        }
                        // TJ number in vertical mode: a 1000-em adjustment along
                        // the vertical axis. Positive moves the text up (toward the
                        // start), so it adds to the (negative) downward advance.
                        Object::Integer(_) | Object::Real(_) => {
                            total += item.as_f64().unwrap_or(0.0) * font_size / 1000.0;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    total
}

/// The first 2-byte glyph's position vector `(vx, vy)` and horizontal column
/// width `w0` (user-space points) for a vertical run, used to place and size the
/// column. Falls back to the `/DW2` default centring (`vx = w0/2`, `vy = 880‰`)
/// when the operand carries no glyph. `w0` here is the column width the position
/// vector centres in (twice `vx` for the default), so the bbox spans the glyph.
fn vertical_run_lead(
    operands: &[Object],
    decoder: &TextDecoder,
    font_size: f64,
) -> (f64, f64, f64) {
    let first_code = operands.iter().find_map(|operand| match operand {
        Object::String(bytes, _) if bytes.len() >= 2 => {
            Some(((bytes[0] as u16) << 8) | bytes[1] as u16)
        }
        Object::Array(items) => items.iter().find_map(|it| match it {
            Object::String(bytes, _) if bytes.len() >= 2 => {
                Some(((bytes[0] as u16) << 8) | bytes[1] as u16)
            }
            _ => None,
        }),
        _ => None,
    });
    match first_code {
        Some(code) => {
            let (_w1y, vx, vy) = decoder.vertical_metric(code, font_size);
            // The column width: the glyph's own horizontal advance, recovered from
            // the (font-size-scaled) width table; the default position vector sets
            // `vx = w0/2`, so `2·vx` is the symmetric fallback when no width table.
            let col_w = decoder
                .string_advance(&[(code >> 8) as u8, (code & 0xFF) as u8], font_size)
                .unwrap_or(2.0 * vx);
            (col_w, vx, vy)
        }
        None => {
            // No glyph: a symmetric default column of one em around the baseline.
            let vy = VerticalMetrics::DEFAULT_DW2_VY * font_size / 1000.0;
            (font_size, font_size / 2.0, vy)
        }
    }
}

/// Bounding box of an XObject draw (`Do`): the unit square through the CTM.
fn unit_square_bounds(ctm: &Matrix) -> Option<Bounds> {
    let mut bb = BoundsBuilder::new();
    bb.add_through(ctm, 0.0, 0.0);
    bb.add_through(ctm, 1.0, 0.0);
    bb.add_through(ctm, 1.0, 1.0);
    bb.add_through(ctm, 0.0, 1.0);
    bb.build()
}

/// Add a path construction operator's control points (through the CTM).
fn accumulate_path(operator: &[u8], n: &[f64], ctm: &Matrix, bb: &mut BoundsBuilder) {
    match operator {
        b"re" if n.len() == 4 => {
            let (x, y, w, h) = (n[0], n[1], n[2], n[3]);
            bb.add_through(ctm, x, y);
            bb.add_through(ctm, x + w, y);
            bb.add_through(ctm, x + w, y + h);
            bb.add_through(ctm, x, y + h);
        }
        b"m" | b"l" if n.len() >= 2 => bb.add_through(ctm, n[0], n[1]),
        b"c" if n.len() == 6 => {
            bb.add_through(ctm, n[0], n[1]);
            bb.add_through(ctm, n[2], n[3]);
            bb.add_through(ctm, n[4], n[5]);
        }
        b"v" | b"y" if n.len() == 4 => {
            bb.add_through(ctm, n[0], n[1]);
            bb.add_through(ctm, n[2], n[3]);
        }
        _ => {}
    }
}

/// The linear part of a matrix split as `rotation · scale · skewX` — the QR
/// convention of Fabric.js `util.qrDecompose` / `composeMatrix` and CSS — so a
/// host feeding these values back into its own transform rebuilds the exact
/// matrix: `[a b c d] = R(rotation) · [[scale_x, 0], [0, scale_y]] ·
/// [[1, tan(skew_x)], [0, 1]]` (PDF column-vector order, user space).
///
/// Four parameters describe any 2×2 map, so no y-skew remains: elements report
/// `skew_y = 0`. `scale_y` is signed — negative for a mirrored transform.
#[derive(Debug, Clone, Copy, PartialEq)]
struct AffineParts {
    rotation_deg: f64,
    scale_x: f64,
    scale_y: f64,
    skew_x_deg: f64,
}

fn decompose_affine(m: &Matrix) -> AffineParts {
    let [a, b, c, d, _, _] = m.0;
    let scale_x = a.hypot(b);
    if scale_x < 1e-12 {
        // Degenerate x-axis: nothing to orient the frame by.
        return AffineParts {
            rotation_deg: 0.0,
            scale_x: 0.0,
            scale_y: c.hypot(d),
            skew_x_deg: 0.0,
        };
    }
    let rotation_deg = b.atan2(a).to_degrees();
    AffineParts {
        rotation_deg: if rotation_deg.abs() < 1e-6 {
            0.0
        } else {
            rotation_deg
        },
        scale_x,
        scale_y: (a * d - b * c) / scale_x,
        skew_x_deg: (a * c + b * d).atan2(scale_x * scale_x).to_degrees(),
    }
}

/// Returns the intersection of the active clip-path bounding boxes on the
/// stack, or `None` when no clip is in effect. Each entry is an axis-aligned
/// `[x0, y0, x1, y1]` rectangle in page user space; the intersection is the
/// tightest rectangle contained in every active clip.
fn active_clip_bounds(clip_stack: &[Option<[f64; 4]>]) -> Option<[f64; 4]> {
    let mut result: Option<[f64; 4]> = None;
    for entry in clip_stack.iter().flatten() {
        match result {
            Some([rx0, ry0, rx1, ry1]) => {
                let x0 = rx0.max(entry[0]);
                let y0 = ry0.max(entry[1]);
                let x1 = rx1.min(entry[2]);
                let y1 = ry1.min(entry[3]);
                if x0 < x1 && y0 < y1 {
                    result = Some([x0, y0, x1, y1]);
                } else {
                    // Empty intersection — nothing is visible.
                    return Some([0.0, 0.0, 0.0, 0.0]);
                }
            }
            None => result = Some(*entry),
        }
    }
    result
}

/// Intersects an element's natural bounding box with the active clip bounds.
/// Returns the original bounds unchanged when no clip is active, or the
/// clipped rectangle when one is. If the intersection is empty the bounds
/// collapse to zero area (the element is invisible but still addressable).
fn intersect_bounds_with_clip(
    bounds: Option<Bounds>,
    clip: Option<[f64; 4]>,
) -> Option<Bounds> {
    let (b, c) = match (bounds, clip) {
        (Some(b), Some(c)) => (b, c),
        _ => return bounds,
    };
    let x0 = b.x.max(c[0]);
    let y0 = b.y.max(c[1]);
    let x1 = (b.x + b.width).min(c[2]);
    let y1 = (b.y + b.height).min(c[3]);
    if x0 < x1 && y0 < y1 {
        Some(Bounds {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        })
    } else {
        Some(Bounds {
            x: b.x,
            y: b.y,
            width: 0.0,
            height: 0.0,
        })
    }
}

/// Group a flat operation list into addressable elements, computing each one's
/// bounding box by interpreting the graphics + text state.
fn elements_from_ops(
    operations: &[Operation],
    fonts: &FontDecoders,
    gstate_alpha: &BTreeMap<String, f64>,
) -> Vec<ContentElement> {
    elements_from_ops_gstate(operations, fonts, gstate_alpha, &BTreeMap::new())
}

/// [`elements_from_ops`] that also resolves each element's blend mode through
/// `gstate_blend` (`/ExtGState` name → `/BM`).
fn elements_from_ops_gstate(
    operations: &[Operation],
    fonts: &FontDecoders,
    gstate_alpha: &BTreeMap<String, f64>,
    gstate_blend: &BTreeMap<String, String>,
) -> Vec<ContentElement> {
    let mut visited: BTreeSet<(u32, u16)> = BTreeSet::new();
    elements_from_ops_resolved(
        operations,
        fonts,
        &FontStyles::new(),
        gstate_alpha,
        gstate_blend,
        &vector::NoNamedColors,
        Matrix::IDENTITY,
        None,
        &|_| None,
        0,
        &mut visited,
    )
}

/// Like [`elements_from_ops`] but **recursing into form XObjects** (`Do`):
/// `initial_ctm` seeds the CTM (identity at top level), `initial_clip` seeds
/// the clip stack (the clip in effect at the `Do` when recursing, `None` at
/// top level), and `resolve_form` maps
/// an XObject resource name to a [`FormXObject`] when it is a form. A form's
/// elements are interpreted with the CTM in effect at its `Do` composed with the
/// form's `/Matrix`, so their bounds come out in page space exactly like
/// top-level elements. A `Do` that resolves to a form yields the form's nested
/// elements (text/shapes/images) instead of a single opaque `Image`; a `Do` that
/// is an image (or unresolvable) keeps the historical single-`Image` behaviour.
/// `visited` holds the form object-refs on the current path (runtime cycle guard).
#[allow(clippy::too_many_arguments)]
fn elements_from_ops_resolved(
    operations: &[Operation],
    fonts: &FontDecoders,
    styles: &FontStyles,
    gstate_alpha: &BTreeMap<String, f64>,
    gstate_blend: &BTreeMap<String, String>,
    color_resolver: &dyn vector::NamedColorResolver,
    initial_ctm: Matrix,
    initial_clip: Option<[f64; 4]>,
    resolve_form: &dyn Fn(&[u8]) -> Option<FormXObject>,
    depth: usize,
    visited: &mut BTreeSet<(u32, u16)>,
) -> Vec<ContentElement> {
    let mut elements = Vec::new();

    // Graphics state. The q/Q stack saves the CTM, fill alpha, fill colour
    // space, fill colour, stroke colour, text rendering mode, blend mode and
    // the whole text state (font, size, leading, spacings, scale, rise)
    // together, mirroring the PDF graphics-state save/restore semantics
    // (ISO 32000-1 §8.4.1: the text state parameters are part of the graphics
    // state; the text/line matrices Tm/Tlm are NOT and stay untouched).
    let mut ctm = initial_ctm;
    let mut fill_alpha = 1.0f64;
    // Current non-stroking colour space (set by `cs`), needed to interpret a
    // later `sc`/`scn` — the seam that lets text painted through a named space
    // (`/Separation`, `/ICCBased`, `/Indexed`, `/DeviceN`) carry its real colour
    // instead of falling back to the last device colour (usually black).
    let mut fill_space = vector::CsKind::initial();
    // `q` snapshot — restored together by `Q`. The decoder is a shared
    // reference into the caller's font table (or the local fallback), so the
    // snapshot borrows it instead of cloning font resources.
    struct SavedGraphicsState<'a> {
        ctm: Matrix,
        fill_alpha: f64,
        fill_space: vector::CsKind,
        fill_color: Option<[f64; 3]>,
        stroke_color: Option<[f64; 3]>,
        text_render_mode: u8,
        blend_mode: Option<String>,
        font_size: f64,
        leading: f64,
        char_spacing: f64,
        word_spacing: f64,
        h_scale: f64,
        text_rise: f64,
        current_font: Option<String>,
        text_decoder: &'a TextDecoder,
    }
    let mut ctm_stack: Vec<SavedGraphicsState> = Vec::new();
    // Clip-path bounding-box stack (Part C): each `W`/`W*` pushes the
    // conservative bbox of the current path; `Q` pops it. Elements intersect
    // their natural bounds with the active clip so the host knows the visible
    // region. The stack is saved/restored alongside the CTM stack on `q`/`Q`.
    // A form-XObject recursion seeds it with the clip in effect at its `Do`,
    // so nested content is clipped exactly like the rasterizer clips it.
    let mut clip_stack: Vec<Option<[f64; 4]>> =
        initial_clip.map(|c| vec![Some(c)]).unwrap_or_default();
    // Text state.
    let mut tm = Matrix::IDENTITY;
    let mut tlm = Matrix::IDENTITY;
    let mut font_size = 0.0f64;
    let mut leading = 0.0f64;
    // Text-space spacing state (ISO 32000-1 §9.3), tracked so run-segment
    // positions match the rasterizer's pen exactly: `Tc` char spacing, `Tw` word
    // spacing (single-byte code 32 only), `Tz` horizontal scale (as a ratio).
    let mut char_spacing = 0.0f64;
    // Text rise (`Ts`, ISO 32000-1 §9.3.1): baseline shift in text-space units.
    // Positive values move the baseline up (superscripts), negative down (subscripts).
    // Text state persists across BT/ET and is saved/restored by q/Q.
    let mut text_rise = 0.0f64;
    let mut word_spacing = 0.0f64;
    let mut h_scale = 1.0f64;
    let fallback = TextDecoder::winansi();
    let mut text_decoder: &TextDecoder = &fallback;
    let mut current_font: Option<String> = None;
    let mut fill_color: Option<[f64; 3]> = None;
    // Stroking colour (set by `CS`/`SC`/`SCN`/`G`/`RG`/`K`), tracked so text
    // rendering modes that include a stroke component (Tr 1/2/5/6) can report
    // the actual stroke colour rather than falling back to black.
    let mut stroke_color: Option<[f64; 3]> = None;
    // Text rendering mode (`Tr` operator, ISO 32000-1 §9.3.6): 0 = fill,
    // 1 = stroke, 2 = fill+stroke, 3 = invisible, etc. Default 0 (fill).
    let mut text_render_mode: u8 = 0;
    // Blend mode from the active `/ExtGState /BM`. Resolved alongside `/ca`
    // in `gstate_alpha_pair`; `None` when no graphics state overrides it.
    let mut blend_mode: Option<String> = None;
    // Current path.
    let mut path_start: Option<usize> = None;
    let mut path_bb = BoundsBuilder::new();
    // Elements built at depth > 0 come from inside a form XObject.
    let nested = depth > 0;
    // Drop every element (text, image, path) inside a baked `/GPHF` running
    // header/footer span: re-opening a header-baked doc must NOT surface the
    // header as editable body content, and dropping it whole keeps the unified
    // element index aligned with `page_elements`, `element_op_mask`, and the
    // remove/transform/move/reorder APIs. INVARIANT: `page_elements` never
    // includes `/GPHF` content; the band is shown only at render time, where the
    // renderer masks the same op range (see `marked_content_op_mask`). The span is
    // self-balanced (`q … Q` inside), so skipping it whole leaves the graphics
    // state untouched; element `op_start`/`op_end` keep their absolute indices.
    let mut gphf = MarkedContentScope::new(GPHF_MARKER);

    for (i, op) in operations.iter().enumerate() {
        let operator = op.operator.as_slice();
        if gphf.observe(op) {
            continue;
        }
        match operator {
            b"q" => {
                ctm_stack.push(SavedGraphicsState {
                    ctm,
                    fill_alpha,
                    fill_space: fill_space.clone(),
                    fill_color,
                    stroke_color,
                    text_render_mode,
                    blend_mode: blend_mode.clone(),
                    font_size,
                    leading,
                    char_spacing,
                    word_spacing,
                    h_scale,
                    text_rise,
                    current_font: current_font.clone(),
                    text_decoder,
                });
                // Save the clip stack depth so `Q` can restore it.
                clip_stack.push(None);
            }
            b"Q" => {
                if let Some(saved) = ctm_stack.pop() {
                    ctm = saved.ctm;
                    fill_alpha = saved.fill_alpha;
                    fill_space = saved.fill_space;
                    fill_color = saved.fill_color;
                    stroke_color = saved.stroke_color;
                    text_render_mode = saved.text_render_mode;
                    blend_mode = saved.blend_mode;
                    font_size = saved.font_size;
                    leading = saved.leading;
                    char_spacing = saved.char_spacing;
                    word_spacing = saved.word_spacing;
                    h_scale = saved.h_scale;
                    text_rise = saved.text_rise;
                    current_font = saved.current_font;
                    text_decoder = saved.text_decoder;
                }
                // Restore clip stack: pop EVERY clip pushed since the matching
                // `q`, up to and including the `None` depth marker it pushed.
                // Popping a single entry would let inner clips survive their
                // scope and intersect later elements with a stale region.
                while let Some(entry) = clip_stack.pop() {
                    if entry.is_none() {
                        break;
                    }
                }
            }
            b"cm" => {
                let n = nums(op);
                if n.len() == 6 {
                    ctm = Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]).then(&ctm);
                }
            }
            // `gs` selects a named `/ExtGState`; the caller pre-resolves each
            // graphics-state dict's `/ca` (fill alpha) and `/BM` (blend mode).
            b"gs" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    let key = String::from_utf8_lossy(name);
                    if let Some(&a) = gstate_alpha.get(key.as_ref()) {
                        fill_alpha = a;
                    }
                    if let Some(bm) = gstate_blend.get(key.as_ref()) {
                        blend_mode = Some(bm.clone());
                    }
                }
            }
            // Text rendering mode (`Tr`, ISO 32000-1 §9.3.6): 0 = fill,
            // 1 = stroke, 2 = fill+stroke, 3 = invisible, etc.
            b"Tr" => {
                if let Some(&r) = nums(op).first() {
                    text_render_mode = r.clamp(0.0, 7.0) as u8;
                }
            }
            // Stroking colour operators: `G` (gray), `RG` (RGB), `K` (CMYK→RGB).
            // Mirror the non-stroking `g`/`rg`/`k` handlers but target `stroke_color`.
            b"G" => {
                if let Some(&g) = nums(op).first() {
                    stroke_color = Some([g, g, g]);
                }
            }
            b"RG" => {
                let n = nums(op);
                if n.len() == 3 {
                    stroke_color = Some([n[0], n[1], n[2]]);
                }
            }
            b"K" => {
                let n = nums(op);
                if n.len() == 4 {
                    let c = n[0];
                    let m = n[1];
                    let y = n[2];
                    let k = n[3];
                    stroke_color = Some([
                        (1.0 - c.min(1.0)) * (1.0 - k.min(1.0)),
                        (1.0 - m.min(1.0)) * (1.0 - k.min(1.0)),
                        (1.0 - y.min(1.0)) * (1.0 - k.min(1.0)),
                    ]);
                }
            }
            b"BT" => {
                tm = Matrix::IDENTITY;
                tlm = Matrix::IDENTITY;
            }
            b"Tf" => {
                if let Some(&size) = nums(op).last() {
                    font_size = size;
                }
                if let Some(Object::Name(name)) = op.operands.first() {
                    text_decoder = fonts.get(name).unwrap_or(&fallback);
                    current_font = Some(String::from_utf8_lossy(name).into_owned());
                }
            }
            // Fill colour (non-stroking). Text inherits the fill colour. The
            // device shorthands also (re)set the non-stroking colour space, so a
            // later bare `sc`/`scn` resolves under the right device family.
            b"rg" => {
                let n = nums(op);
                if n.len() == 3 {
                    fill_color = Some([n[0], n[1], n[2]]);
                    fill_space = vector::cs_kind_for(b"DeviceRGB");
                }
            }
            b"g" => {
                let n = nums(op);
                if n.len() == 1 {
                    fill_color = Some([n[0], n[0], n[0]]);
                    fill_space = vector::cs_kind_for(b"DeviceGray");
                }
            }
            b"k" => {
                let n = nums(op);
                if n.len() == 4 {
                    // Naive CMYK → RGB: channel = (1 − ink)(1 − black).
                    let kk = n[3];
                    fill_color = Some([
                        (1.0 - n[0]) * (1.0 - kk),
                        (1.0 - n[1]) * (1.0 - kk),
                        (1.0 - n[2]) * (1.0 - kk),
                    ]);
                    fill_space = vector::cs_kind_for(b"DeviceCMYK");
                }
            }
            // Non-stroking colour-space selection (`/Name cs`): a device/CIE
            // family (resolved inline by `scn` arity) or a `/Resources
            // /ColorSpace` resource resolved through `color_resolver` at `scn`
            // time (Separation/DeviceN tint, ICCBased `/N`, Indexed palette).
            b"cs" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    fill_space = vector::cs_kind_for(name);
                }
            }
            // Set the fill colour in the current space (`scn`/`sc`). Resolving
            // through the same machinery as the rasterizer/vector layer keeps the
            // extracted text colour identical to the painted one. A pattern-only
            // `scn` (no numeric operands) leaves the previous colour in place.
            b"scn" | b"sc" => {
                let n = nums(op);
                if let Some(rgb) = vector::resolve_color(&fill_space, &n, color_resolver) {
                    fill_color = Some(rgb);
                }
            }
            b"TL" => {
                if let Some(&l) = nums(op).first() {
                    leading = l;
                }
            }
            b"Tc" => {
                if let Some(&c) = nums(op).first() {
                    char_spacing = c;
                }
            }
            b"Tw" => {
                if let Some(&w) = nums(op).first() {
                    word_spacing = w;
                }
            }
            // ISO 32000-1 §9.3.1: text rise (baseline shift). Positive values
            // move the baseline up (superscripts), negative down (subscripts).
            // Applied as a y-translation in text space before the text matrix.
            b"Ts" => {
                if let Some(&r) = nums(op).first() {
                    text_rise = r;
                }
            }
            b"Tz" => {
                if let Some(&z) = nums(op).first() {
                    h_scale = z / 100.0;
                }
            }
            b"Td" => {
                let n = nums(op);
                if n.len() == 2 {
                    tlm = Matrix::translate(n[0], n[1]).then(&tlm);
                    tm = tlm;
                }
            }
            b"TD" => {
                let n = nums(op);
                if n.len() == 2 {
                    leading = -n[1];
                    tlm = Matrix::translate(n[0], n[1]).then(&tlm);
                    tm = tlm;
                }
            }
            b"Tm" => {
                let n = nums(op);
                if n.len() == 6 {
                    tlm = Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]);
                    tm = tlm;
                }
            }
            b"T*" => {
                tlm = Matrix::translate(0.0, -leading).then(&tlm);
                tm = tlm;
            }
            _ if is_text_show(operator) => {
                // `'` (next-line-show) and `"` (set-spacing + next-line-show)
                // carry an implicit `T*` BEFORE showing: advance the text line
                // matrix by the leading. Without this the run lands on the
                // previous baseline (the bug that left whole invoice blocks
                // shifted up by their cumulative leading and dropped the run
                // shown by each `'`).
                // `aw ac string "` sets word/char spacing before showing.
                if operator == b"\"" {
                    let n = nums(op);
                    if n.len() >= 2 {
                        word_spacing = n[0];
                        char_spacing = n[1];
                    }
                }
                if matches!(operator, b"'" | b"\"") {
                    tlm = Matrix::translate(0.0, -leading).then(&tlm);
                    tm = tlm;
                }
                let decoded = decode_operand_text(&op.operands, text_decoder);
                // Some producers store right-to-left text in visual (reversed)
                // order; recover logical order so the extracted/edited run reads
                // correctly. No-op for LTR runs and for already-logical RTL runs.
                let text = reorder_visual_rtl(&decoded).unwrap_or(decoded);
                let char_count = text.chars().count();
                // Vertical writing mode (ISO 32000-1 §9.4.4): a composite font whose
                // `/Encoding` CMap is `*-V`/`Identity-V`/`/WMode 1`. The pen steps
                // top-to-bottom by each glyph's `/W2`/`/DW2` displacement `w1y`
                // (<= 0) instead of rightward by `w0`, and each glyph is offset by
                // its position vector so it centres on the vertical baseline.
                // Horizontal runs keep the unchanged path (byte-identical).
                let vertical = text_decoder.wmode() == 1;
                // The run's user-space advance: vertical displacement (<= 0) in
                // vertical mode, the horizontal width otherwise. Real glyph metrics
                // when the font carries widths; a 0.5-em estimate otherwise. Drives
                // both the run's bounds and the pen advance for the next run.
                // Horizontal LTR: ONE rasterizer-exact pen walk yields both the
                // advance (fed back into the text matrix so the NEXT run starts at
                // the rasterizer's pen) and the positioned segments. Vertical steps
                // down; RTL is stored reversed — both keep their legacy advance and
                // emit no segments.
                let is_ltr_h = !vertical
                    && !matches!(
                        crate::text::run_direction(&text),
                        crate::text::Direction::Rtl
                    );
                // ISO 32000-1 §9.3.1: text rise (`Ts`) translates the baseline
                // along the y-axis in *text space* before the text matrix is
                // applied. Compose as a pre-multiplication on `tm` so the rise
                // is transformed by both Tm and CTM into device space, exactly
                // matching how the rasterizer places glyphs. Used for BOTH the
                // element box and the positioned segments (which would otherwise
                // tile `rise` points off their glyphs); the pen advance below
                // keeps the raw `tm` — `Ts` shifts rendering, not the advance.
                let tm_with_rise = if text_rise.abs() > 1e-12 {
                    Matrix::translate(0.0, text_rise).then(&tm)
                } else {
                    tm
                };
                let (advance, segments) = if is_ltr_h {
                    run_layout(
                        op,
                        &tm_with_rise,
                        &ctm,
                        font_size,
                        text_decoder,
                        char_spacing,
                        word_spacing,
                        h_scale,
                    )
                } else if vertical {
                    (
                        text_run_vadvance(&op.operands, text_decoder, font_size),
                        Vec::new(),
                    )
                } else {
                    (
                        text_run_advance(&op.operands, text_decoder, font_size)
                            .unwrap_or(char_count as f64 * 0.5 * font_size),
                        Vec::new(),
                    )
                };
                let bounds = if vertical {
                    let (col_w, vx, vy) = vertical_run_lead(&op.operands, text_decoder, font_size);
                    vtext_bounds(&tm_with_rise, &ctm, font_size, col_w, vx, vy, advance)
                } else {
                    text_bounds(&tm_with_rise, &ctm, font_size, advance)
                };
                // Combined text→device matrix: decompose into scale, rotation
                // and skew so the host can reconstruct the exact affine transform
                // (the previous `atan2(m[1], m[0])` was only correct for pure
                // rotation and reported wrong angles when skew was present).
                let m = tm.then(&ctm);
                let parts = decompose_affine(&m);
                // On-page glyph size: the `Tf` size times the length of the
                // matrix's y-axis (unchanged by the decomposition above).
                let y_axis_len = m.0[2].hypot(m.0[3]);
                let eff_size = if y_axis_len > 0.0 {
                    font_size * y_axis_len
                } else {
                    font_size
                };
                // Resolve the run's style against the CURRENT scope's font table
                // (`styles` is the page's at depth 0, the form's when recursing),
                // so form-XObject text is styled with the form's fonts rather than
                // the page's — and carry the raw `/BaseFont` for subset targeting.
                let font_style = current_font
                    .as_deref()
                    .and_then(|name| styles.get(name.as_bytes()).cloned());
                let clip_bounds = active_clip_bounds(&clip_stack);
                let bounds = intersect_bounds_with_clip(bounds, clip_bounds);
                elements.push(ContentElement {
                    index: 0,
                    kind: ElementKind::Text,
                    label: text,
                    op_start: i,
                    op_end: i,
                    bounds,
                    font: current_font.clone(),
                    font_style,
                    color: fill_color,
                    font_size: Some(eff_size),
                    rotation_deg: Some(parts.rotation_deg),
                    fill_alpha: Some(fill_alpha),
                    blend_mode: blend_mode.clone(),
                    stroke_color,
                    rendering_mode: text_render_mode,
                    nested,
                    from_annotation: false,
                    segments,
                    scale_x: parts.scale_x,
                    scale_y: parts.scale_y,
                    skew_x: parts.skew_x_deg,
                    skew_y: 0.0,
                    clip_bounds,
                });
                // Advance the pen for the next run: down the page in vertical mode
                // (along the text-space y-axis by the run's vertical displacement),
                // rightward otherwise.
                tm = if vertical {
                    Matrix::translate(0.0, advance).then(&tm)
                } else {
                    Matrix::translate(advance, 0.0).then(&tm)
                };
            }
            b"Do" => {
                let name = op.operands.iter().find_map(|o| o.as_name());
                // A form XObject: recurse, interpreting its content under the
                // CTM in effect here · the form's `/Matrix`, so its nested
                // elements land in page space. Falls through to the image case
                // when the name isn't a (resolvable) form, or nesting is capped.
                let form = if depth < MAX_FORM_DEPTH {
                    name.and_then(resolve_form)
                } else {
                    None
                };
                // Runtime cycle guard: a form already on this path is skipped
                // entirely (don't recurse, and don't fall back to an image box).
                if let Some(form) = form {
                    if form.ref_id.is_some_and(|id| visited.contains(&id)) {
                        continue;
                    }
                    let child_ctm = form.matrix.then(&ctm);
                    // The form's own /BBox is an implicit clip. Map all four
                    // corners through its /Matrix and the active CTM, then use
                    // their page-space bounding rectangle, as the rasterizer does.
                    let form_clip = form.bbox.map(|[x0, y0, x1, y1]| {
                        let points = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                            .map(|(x, y)| child_ctm.apply(x, y));
                        let min_x = points.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                        let min_y = points.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                        let max_x = points
                            .iter()
                            .map(|p| p.0)
                            .fold(f64::NEG_INFINITY, f64::max);
                        let max_y = points
                            .iter()
                            .map(|p| p.1)
                            .fold(f64::NEG_INFINITY, f64::max);
                        [min_x, min_y, max_x, max_y]
                    });
                    // The form inherits the clip in effect at its `Do`, intersected
                    // with its own /BBox. Nested elements report the same collapsed
                    // bounds/`clip_bounds` as top-level content.
                    let inherited_clip = active_clip_bounds(&clip_stack);
                    let child_clip = active_clip_bounds(&[inherited_clip, form_clip]);
                    let pushed = form.ref_id.map(|id| visited.insert(id)).unwrap_or(false);
                    let mut child = elements_from_ops_resolved(
                        &parse_content(&form.content).unwrap_or_default(),
                        &form.fns,
                        &form.styles,
                        gstate_alpha,
                        gstate_blend,
                        color_resolver,
                        child_ctm,
                        child_clip,
                        resolve_form,
                        depth + 1,
                        visited,
                    );
                    if pushed {
                        if let Some(id) = form.ref_id {
                            visited.remove(&id);
                        }
                    }
                    // Re-anchor the form's elements to this `Do`'s op index so the
                    // stable `op_start` sort places them where the form is drawn
                    // (their own op indices are relative to the form's stream and
                    // would otherwise scramble document order). Nested elements
                    // aren't edited by op position, so collapsing the range is safe.
                    for c in &mut child {
                        c.op_start = i;
                        c.op_end = i;
                    }
                    elements.extend(child);
                    continue;
                }
                let label = name
                    .map(|n| String::from_utf8_lossy(n).into_owned())
                    .unwrap_or_default();
                // Decompose the placement CTM into scale/rotation/skew, exactly
                // as for text runs, so the host can reconstruct the exact affine
                // transform applied to the image (stretched, skewed, rotated).
                let parts = decompose_affine(&ctm);
                // Image bounds reflect the full placement CTM (scale/skew/rotation)
                // and are NOT intersected with the active clip: object-fit and other
                // layout modes rely on the unclipped dimensions. The active clip is
                // still exposed via `clip_bounds` so the host can constrain hit-testing
                // or overlay placement without altering the intrinsic geometry.
                let bounds = unit_square_bounds(&ctm);
                let clip_bounds = active_clip_bounds(&clip_stack);
                elements.push(ContentElement {
                    index: 0,
                    kind: ElementKind::Image,
                    label,
                    op_start: i,
                    op_end: i,
                    bounds,
                    font: None,
                    font_style: None,
                    color: None,
                    font_size: None,
                    rotation_deg: Some(parts.rotation_deg),
                    fill_alpha: Some(fill_alpha),
                    blend_mode: blend_mode.clone(),
                    stroke_color: None,
                    rendering_mode: 0,
                    scale_x: parts.scale_x,
                    scale_y: parts.scale_y,
                    skew_x: parts.skew_x_deg,
                    skew_y: 0.0,
                    nested,
                    from_annotation: false,
                    segments: Vec::new(),
                    clip_bounds,
                });
            }
            // Inline image (`BI`…`EI`): like a `Do` image it fills the unit square
            // under the current CTM, so it surfaces as an `Image` element with the
            // same bounds/rotation. The decoded pixels are produced on the render
            // path; here we only need it addressable for extraction/reconstruction.
            b"BI" => {
                // Same decomposition as `Do` images above.
                let parts = decompose_affine(&ctm);
                // Same as `Do` images: bounds are NOT intersected with the
                // active clip so object-fit and layout modes see the full
                // placement geometry. The clip is still exposed via
                // `clip_bounds` for hit-testing / overlay constraints.
                let bounds = unit_square_bounds(&ctm);
                let clip_bounds = active_clip_bounds(&clip_stack);
                elements.push(ContentElement {
                    index: 0,
                    kind: ElementKind::Image,
                    label: "inline image".to_string(),
                    op_start: i,
                    op_end: i,
                    bounds,
                    font: None,
                    color: None,
                    font_size: None,
                    rotation_deg: Some(parts.rotation_deg),
                    fill_alpha: Some(fill_alpha),
                    blend_mode: blend_mode.clone(),
                    stroke_color: None,
                    rendering_mode: 0,
                    scale_x: parts.scale_x,
                    scale_y: parts.scale_y,
                    skew_x: parts.skew_x_deg,
                    skew_y: 0.0,
                    nested,
                    from_annotation: false,
                    segments: Vec::new(),
                    clip_bounds,
                    font_style: None,
                });
            }
            _ if is_path_construction(operator) => {
                path_start.get_or_insert(i);
                accumulate_path(operator, &nums(op), &ctm, &mut path_bb);
            }
            // Clip-path operators (`W`/`W*`, ISO 32000-1 §8.5.4): intersect the
            // current clipping path with the current path and push the resulting
            // conservative bbox onto the clip stack. The path is NOT consumed —
            // a following paint op may still use it — so we do not reset `path_bb`.
            b"W" | b"W*" => {
                if let Some(cb) = path_bb.build() {
                    let arr = [cb.x, cb.y, cb.x + cb.width, cb.y + cb.height];
                    clip_stack.push(Some(arr));
                }
            }
            // `n` ends the path WITHOUT painting (ISO 32000-1 §8.5.3) — the
            // typical `re W n` clip-only construct. Reset the pending path
            // without emitting an element: a ghost Path here would shift
            // element indices and let the index-based edit APIs destroy the
            // clip construct.
            b"n" => {
                path_start = None;
                path_bb = BoundsBuilder::new();
            }
            _ if is_path_painting(operator) => {
                if let Some(start) = path_start.take() {
                    let raw_bounds = path_bb.build();
                    let clip_bounds = active_clip_bounds(&clip_stack);
                    let bounds = intersect_bounds_with_clip(raw_bounds, clip_bounds);
                    elements.push(ContentElement {
                        index: 0,
                        kind: ElementKind::Path,
                        label: "shape".to_string(),
                        op_start: start,
                        op_end: i,
                        bounds,
                        font: None,
                        font_style: None,
                        color: None,
                        font_size: None,
                        rotation_deg: None,
                        fill_alpha: Some(fill_alpha),
                        blend_mode: blend_mode.clone(),
                        stroke_color: None,
                        rendering_mode: 0,
                        scale_x: 1.0,
                        scale_y: 1.0,
                        skew_x: 0.0,
                        skew_y: 0.0,
                        nested,
                        from_annotation: false,
                        segments: Vec::new(),
                        clip_bounds: active_clip_bounds(&clip_stack),
                    });
                }
                path_bb = BoundsBuilder::new();
            }
            _ => {}
        }
    }

    elements.sort_by_key(|e| e.op_start);
    for (idx, element) in elements.iter_mut().enumerate() {
        element.index = idx;
    }
    elements
}

/// List all addressable elements (text, images, shapes) of a content stream,
/// decoding text labels with the page's fonts (WinAnsi + `/ToUnicode`) and
/// resolving each element's fill alpha through `gstate_alpha` (a map of
/// `/ExtGState` resource name → `/ca`, built from the page's resources).
pub fn extract_elements_with(
    content: &[u8],
    fonts: &FontDecoders,
    gstate_alpha: &BTreeMap<String, f64>,
) -> Result<Vec<ContentElement>> {
    extract_elements_with_gstate(content, fonts, gstate_alpha, &BTreeMap::new())
}

/// Like [`extract_elements_with`], also resolving each element's blend mode
/// through `gstate_blend` (`/ExtGState` resource name → `/BM` name), so the
/// top-level element list reports the same `blend_mode` as the deep one.
pub fn extract_elements_with_gstate(
    content: &[u8],
    fonts: &FontDecoders,
    gstate_alpha: &BTreeMap<String, f64>,
    gstate_blend: &BTreeMap<String, String>,
) -> Result<Vec<ContentElement>> {
    let operations = parse_content(content)?;
    Ok(elements_from_ops_gstate(
        &operations,
        fonts,
        gstate_alpha,
        gstate_blend,
    ))
}

/// List all addressable elements (text, images, shapes) of a content stream,
/// **recursing into form XObjects** invoked via `Do`. `resolve_form(name)` maps
/// an XObject resource name to a [`FormXObject`] when it is a form (its content,
/// own fonts, and `/Matrix`); image/unresolvable XObjects fall back to a single
/// opaque `Image` element. Each form's elements are interpreted with the CTM in
/// effect at the `Do` composed with the form's `/Matrix`, so their bounds come
/// out in page user space just like top-level elements. This is what makes text
/// drawn inside reusable form XObjects (invoice/template content) addressable.
pub fn extract_elements_resolved(
    content: &[u8],
    fonts: &FontDecoders,
    styles: &FontStyles,
    gstate_alpha: &BTreeMap<String, f64>,
    resolve_form: &dyn Fn(&[u8]) -> Option<FormXObject>,
) -> Result<Vec<ContentElement>> {
    extract_elements_resolved_with_colors(
        content,
        fonts,
        styles,
        gstate_alpha,
        &BTreeMap::new(),
        &vector::NoNamedColors,
        resolve_form,
    )
}

/// Like [`extract_elements_resolved`], but also resolves `cs`/`sc`/`scn` named
/// fill colour spaces through `color_resolver` so each text element's `color`
/// matches the painted colour even when the text is filled via a `/Separation`,
/// `/ICCBased`, `/Indexed` or `/DeviceN` space (rather than a device `rg`/`g`/`k`).
/// `NoNamedColors` keeps the device-only behaviour (used by callers without a
/// document/`/Resources` context).
pub fn extract_elements_resolved_with_colors(
    content: &[u8],
    fonts: &FontDecoders,
    styles: &FontStyles,
    gstate_alpha: &BTreeMap<String, f64>,
    gstate_blend: &BTreeMap<String, String>,
    color_resolver: &dyn vector::NamedColorResolver,
    resolve_form: &dyn Fn(&[u8]) -> Option<FormXObject>,
) -> Result<Vec<ContentElement>> {
    let operations = parse_content(content)?;
    let mut visited: BTreeSet<(u32, u16)> = BTreeSet::new();
    Ok(elements_from_ops_resolved(
        &operations,
        fonts,
        styles,
        gstate_alpha,
        gstate_blend,
        color_resolver,
        Matrix::IDENTITY,
        None,
        resolve_form,
        0,
        &mut visited,
    ))
}

/// List all addressable elements (text, images, shapes) of a content stream.
pub fn extract_elements(content: &[u8]) -> Result<Vec<ContentElement>> {
    extract_elements_with(content, &FontDecoders::new(), &BTreeMap::new())
}

/// Remove the element at `index` (a text, image, or whole shape), preserving
/// everything else verbatim.
pub fn remove_element(content: &[u8], index: usize) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;
    operations.drain(element.op_start..=element.op_end);
    Ok(encode_content(&operations))
}

/// Strip every marked-content block tagged `/GPHF` whose property dictionary's
/// `/T` value equals `subtype` (`b"h"` for headers, `b"f"` for footers), removing
/// the `BDC … EMC` span **and everything between** from the content stream.
///
/// This is how previously-baked running headers/footers are removed
/// idempotently: the bake wraps each H/F draw in `/GPHF <</T (h)>> BDC … EMC`, so
/// stripping the tagged spans deletes exactly the baked operations (the text is
/// physically gone from the stream, not merely covered) and leaves all other
/// content — including any non-H/F marked content — untouched. Nesting is tracked
/// so a matching `EMC` is found at the depth where the tagged `BDC` opened.
pub fn strip_marked_content(content: &[u8], subtype: &[u8]) -> Result<Vec<u8>> {
    let operations = parse_content(content)?;
    let mut kept: Vec<Operation> = Vec::with_capacity(operations.len());
    // Depth of the currently-open `GPHF`-of-this-subtype block we are dropping;
    // `None` when we are keeping ops. We also track the global BDC/BMC nesting so
    // the right `EMC` closes our block even if it contains nested marked content.
    let mut drop_open_depth: Option<usize> = None;
    let mut depth: usize = 0;
    for op in operations {
        let is_open = op.operator == b"BDC" || op.operator == b"BMC";
        let is_close = op.operator == b"EMC";
        if drop_open_depth.is_some() {
            // Inside a dropped block: skip ops, only tracking depth to find the end.
            if is_open {
                depth += 1;
            } else if is_close {
                depth -= 1;
                if Some(depth) == drop_open_depth {
                    drop_open_depth = None;
                }
            }
            continue;
        }
        if is_open {
            if op.operator == b"BDC" && bdc_is_gphf(&op.operands, subtype) {
                // Open a dropped block at the current depth; drop this BDC too.
                drop_open_depth = Some(depth);
                depth += 1;
                continue;
            }
            depth += 1;
        } else if is_close {
            depth = depth.saturating_sub(1);
        }
        kept.push(op);
    }
    Ok(encode_content(&kept))
}

/// `true` when a `BDC` operator's operands are `/GPHF <</T (subtype) …>>` — our
/// stable marker tagging a baked header (`subtype == b"h"`) or footer (`b"f"`).
fn bdc_is_gphf(operands: &[Object], subtype: &[u8]) -> bool {
    if operands.first().and_then(Object::as_name) != Some(b"GPHF".as_slice()) {
        return false;
    }
    let Some(Object::Dictionary(props)) = operands.get(1) else {
        return false;
    };
    match props.get(b"T") {
        Some(Object::String(bytes, _)) => bytes.as_slice() == subtype,
        Some(Object::Name(name)) => name.as_slice() == subtype,
        _ => false,
    }
}

/// The marked-content tag wrapping every baked running header/footer
/// (`/GPHF <</T (h|f)>> BDC … EMC`). The [`MarkedContentScope`] gate matches this
/// tag regardless of `/T`, so **both** the header and the footer band are dropped
/// from extraction, run counting and the editable element view.
pub(crate) const GPHF_MARKER: &[u8] = b"GPHF";

/// Tracks, op by op in stream order, whether a content-stream walk is currently
/// inside a marked-content span opened by `<marker> [props] BDC` — the boundary
/// `BDC`/`EMC` ops included. Drive it once per operation, in order, with
/// [`observe`](Self::observe); it returns `true` while inside the span. Nesting is
/// tracked like [`strip_marked_content`] so the matching `EMC` closes the span at
/// the depth its `BDC` opened (inner marked content of any other tag is counted
/// for nesting but never opens a span).
///
/// This is the **single source of truth** behind excluding the baked `/GPHF`
/// running header/footer band from: extraction ([`text_runs_inner`],
/// [`elements_from_ops_resolved`]), every index-based run counter
/// ([`nth_text_run`], [`text_run_tf`], [`text_run_font_name`]), and the render
/// op-mask ([`marked_content_op_mask`]) — so all of them drop *exactly* the same
/// ops, keeping run/element indices aligned. The header/footer is never extracted
/// as editable body content; it is shown only by rendering the band (the renderer
/// masks it out so it cannot double with an editable overlay).
struct MarkedContentScope<'a> {
    /// The marked-content tag name to match (e.g. [`GPHF_MARKER`]).
    marker: &'a [u8],
    /// Depth at which the active span opened; `None` when outside one.
    open_depth: Option<usize>,
    /// Global `BDC`/`BMC` nesting depth (so the right `EMC` closes the span).
    depth: usize,
}

impl<'a> MarkedContentScope<'a> {
    /// A fresh tracker for spans tagged `marker`, starting outside any span.
    fn new(marker: &'a [u8]) -> Self {
        Self {
            marker,
            open_depth: None,
            depth: 0,
        }
    }

    /// Observe the next operation in stream order. Returns `true` when this op
    /// lies inside — or is the boundary `BDC`/`EMC` of — a `<marker> … BDC … EMC`
    /// span (so the caller drops it). Must be called for **every** op exactly once
    /// to keep the nesting depth correct.
    fn observe(&mut self, op: &Operation) -> bool {
        let is_open = op.operator == b"BDC" || op.operator == b"BMC";
        let is_close = op.operator == b"EMC";
        if self.open_depth.is_some() {
            // Inside the dropped span: track depth to find the matching `EMC`.
            if is_open {
                self.depth += 1;
            } else if is_close {
                self.depth -= 1;
                if Some(self.depth) == self.open_depth {
                    self.open_depth = None;
                }
            }
            return true;
        }
        if is_open {
            if op.operator == b"BDC"
                && op.operands.first().and_then(Object::as_name) == Some(self.marker)
            {
                self.open_depth = Some(self.depth);
                self.depth += 1;
                return true;
            }
            self.depth += 1;
        } else if is_close {
            self.depth = self.depth.saturating_sub(1);
        }
        false
    }
}

/// A per-operation mask (indexed by this stream's parsed op position) flagging
/// every op inside a marked-content span tagged `marker` — the `BDC`/`EMC`
/// boundaries included. For [`GPHF_MARKER`] this is the baked running
/// header/footer band, so the renderer can suppress it in the **same single
/// raster pass** that drops text / excluded elements (it never doubles against
/// the editable overlay). The mask indexes the same [`parse_content`] op stream
/// the element op-mask and the rasterizer use, so it OR-s straight into the
/// render exclusion mask.
pub fn marked_content_op_mask(content: &[u8], marker: &[u8]) -> Result<Vec<bool>> {
    let operations = parse_content(content)?;
    let mut scope = MarkedContentScope::new(marker);
    Ok(operations.iter().map(|op| scope.observe(op)).collect())
}

/// Recover the text shown inside the **first** `/GPHF <</T (subtype)>> BDC … EMC`
/// span of a content stream (`b"h"` for a baked header, `b"f"` for a footer),
/// the reader counterpart of [`strip_marked_content`]. Walks the operations,
/// and once inside the tagged block collects the string operands of every
/// text-show operator (`Tj`/`TJ`/`'`/`"` — the `"` numeric word/char-spacing
/// operands are ignored, only its string is taken), decoding each as a PDF text
/// string (UTF-16BE BOM, else WinAnsi — the inverse of the bake's
/// `encode_winansi`). Returns the joined text, or `None` when no such span
/// exists. Nesting is tracked like [`strip_marked_content`] so a matching `EMC`
/// closes the block at the depth its `BDC` opened.
pub fn extract_marked_content_text(content: &[u8], subtype: &[u8]) -> Option<String> {
    let operations = parse_content(content).ok()?;
    // Depth at which the tagged block opened (we are collecting while `Some`);
    // `depth` tracks the global BDC/BMC nesting so the right `EMC` ends it.
    let mut collect_open_depth: Option<usize> = None;
    let mut depth: usize = 0;
    let mut out = String::new();
    let mut found = false;
    for op in &operations {
        let is_open = op.operator == b"BDC" || op.operator == b"BMC";
        let is_close = op.operator == b"EMC";
        if collect_open_depth.is_some() {
            if is_open {
                depth += 1;
            } else if is_close {
                depth -= 1;
                if Some(depth) == collect_open_depth {
                    // First tagged span closed — return what we gathered.
                    return Some(out);
                }
            } else if is_text_show(&op.operator) {
                append_show_text(&mut out, &op.operands);
            }
            continue;
        }
        if is_open {
            if op.operator == b"BDC" && bdc_is_gphf(&op.operands, subtype) {
                collect_open_depth = Some(depth);
                found = true;
                depth += 1;
                continue;
            }
            depth += 1;
        } else if is_close {
            depth = depth.saturating_sub(1);
        }
    }
    // An unterminated tagged block (no closing `EMC`) still yields its text.
    if found {
        Some(out)
    } else {
        None
    }
}

/// Append the decoded string operands of one text-show operator to `out`,
/// decoding each `Object::String` (and the strings inside a `TJ` array) as a PDF
/// text string. Non-string operands (the `aw`/`ac` numbers of `"`) are skipped.
fn append_show_text(out: &mut String, operands: &[Object]) {
    for operand in operands {
        match operand {
            Object::String(bytes, _) => out.push_str(&crate::font::decode_pdf_text(bytes)),
            Object::Array(items) => {
                for item in items {
                    if let Object::String(bytes, _) = item {
                        out.push_str(&crate::font::decode_pdf_text(bytes));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Duplicate the element at `index`, inserting the copy right after it (it lands
/// at the same position, ready to be moved). Works for text, images and shapes.
pub fn duplicate_element(content: &[u8], index: usize) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;
    let copy: Vec<Operation> = operations[element.op_start..=element.op_end].to_vec();
    let insert_at = element.op_end + 1;
    for (offset, op) in copy.into_iter().enumerate() {
        operations.insert(insert_at + offset, op);
    }
    Ok(encode_content(&operations))
}

/// Move the element at `index` by `(dx, dy)` user-space units, by wrapping its
/// operations in `q … Q` with a translation matrix. Works for text, images and
/// shapes without touching their internal coordinates.
pub fn move_element(content: &[u8], index: usize, dx: f64, dy: f64) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;

    // Insert closing `Q` after the element, then `q` + `cm` before it, so the
    // final order is: q  1 0 0 1 dx dy cm  <element ops>  Q
    operations.insert(
        element.op_end + 1,
        Operation {
            operator: b"Q".to_vec(),
            operands: Vec::new(),
        },
    );
    operations.insert(
        element.op_start,
        Operation {
            operator: b"cm".to_vec(),
            operands: vec![
                Object::Integer(1),
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(1),
                Object::Real(dx),
                Object::Real(dy),
            ],
        },
    );
    operations.insert(
        element.op_start,
        Operation {
            operator: b"q".to_vec(),
            operands: Vec::new(),
        },
    );
    Ok(encode_content(&operations))
}

/// Apply an arbitrary affine transform to the element at `index` by wrapping its
/// operations in `q … Q` with the caller's matrix `m = [a, b, c, d, e, f]`.
///
/// This generalises [`move_element`] (whose `cm` is the pure translate
/// `[1, 0, 0, 1, dx, dy]`) to a full `cm`, so it covers scale, rotation, shear
/// and translation in one call. Because everything happens via the matrix, it
/// works identically for text, images and shapes — their internal coordinates
/// are never touched. The emitted wrapping is exactly:
/// `q  a b c d e f cm  <element ops>  Q`.
pub fn transform_element(content: &[u8], index: usize, m: [f64; 6]) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;

    // Insert closing `Q` after the element, then `q` + `cm` before it, so the
    // final order is: q  a b c d e f cm  <element ops>  Q
    operations.insert(
        element.op_end + 1,
        Operation {
            operator: b"Q".to_vec(),
            operands: Vec::new(),
        },
    );
    operations.insert(
        element.op_start,
        Operation {
            operator: b"cm".to_vec(),
            operands: vec![
                Object::Real(m[0]),
                Object::Real(m[1]),
                Object::Real(m[2]),
                Object::Real(m[3]),
                Object::Real(m[4]),
                Object::Real(m[5]),
            ],
        },
    );
    operations.insert(
        element.op_start,
        Operation {
            operator: b"q".to_vec(),
            operands: Vec::new(),
        },
    );
    Ok(encode_content(&operations))
}

/// An in-place restyle for a vector path: any `Some(_)` field overrides that part
/// of the graphics state for the path's paint; `None` fields keep the inherited
/// state. RGB colours are `0.0..=1.0` per channel; `dash` is the `d` array
/// (empty = solid). `*_alpha` are best-effort (see [`set_path_style`]).
#[derive(Debug, Clone, Default)]
pub struct PathStyle {
    /// Non-stroking (fill) colour, `r g b rg`.
    pub fill: Option<[f64; 3]>,
    /// Stroking colour, `r g b RG`.
    pub stroke: Option<[f64; 3]>,
    /// Line width, `w w`.
    pub stroke_width: Option<f64>,
    /// Non-stroking alpha (`/ca`). Cannot be set by an inline content operator —
    /// see [`set_path_style`]; ignored when no resource-level `gs` is available.
    pub fill_alpha: Option<f64>,
    /// Stroking alpha (`/CA`). Same limitation as `fill_alpha`.
    pub stroke_alpha: Option<f64>,
    /// Dash pattern (`[ … ] 0 d`), empty array = solid.
    pub dash: Option<Vec<f64>>,
    /// Phase into the dash pattern (`[ … ] phase d`), zero by default. Used
    /// when `dash` is provided.
    pub dash_phase: Option<f64>,
}

/// Re-style the **path** element at `index` in place, wrapping its operation
/// range in `q … Q` and **injecting** the requested state operators *before* the
/// path's construction + paint ops, so they override the inherited graphics
/// state for that run only. The original paint operator (`f`/`S`/`B`/`b`…) is
/// preserved — it now paints with the overridden state — and the `q/Q` isolates
/// the change from following content. The original colour operators in the
/// element are **not** mutated in situ.
///
/// Returns `Err` if the element at `index` is not a [`ElementKind::Path`].
///
/// Only `Some(_)` fields emit an operator (`fill`→`r g b rg`, `stroke`→
/// `r g b RG`, `stroke_width`→`w w`, `dash`→`[ … ] phase d`); `None` fields are left
/// to the inherited state.
///
/// **Opacity:** PDF alpha (`/ca`, `/CA`) can only be set via the `gs` operator,
/// which references a *named* `/ExtGState` resource — something a pure
/// content-stream edit cannot create on its own. When `gstate` is `Some(name)`
/// (the caller having registered an `/ExtGState` resource named `name` carrying
/// the requested `/ca`/`/CA`), a `/<name> gs` op is injected first inside the
/// `q … Q` wrap so the alpha applies to this path run only. When `gstate` is
/// `None`, the `fill_alpha`/`stroke_alpha` fields are ignored (no `gs` is
/// emitted). The document-level [`Document::set_path_style`] registers the
/// resource and passes the name through, so opacity works end-to-end there.
pub fn set_path_style(
    content: &[u8],
    index: usize,
    style: &PathStyle,
    gstate: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;
    if element.kind != ElementKind::Path {
        return Err(EngineError::Unsupported(format!(
            "set_path_style: element #{index} is not a path"
        )));
    }

    // Build the override operators to inject right after the opening `q`, before
    // the path's own construction + paint ops.
    let mut overrides: Vec<Operation> = Vec::new();
    // Opacity first: a `/<name> gs` selects the caller-registered `/ExtGState`
    // (its `/ca`/`/CA`) for this run. Only emitted when the caller supplies a
    // name AND an alpha was actually requested.
    if let Some(name) = gstate {
        if style.fill_alpha.is_some() || style.stroke_alpha.is_some() {
            overrides.push(gs_op(name));
        }
    }
    if let Some([r, g, b]) = style.fill {
        overrides.push(rgb_op(b"rg", r, g, b));
    }
    if let Some([r, g, b]) = style.stroke {
        overrides.push(rgb_op(b"RG", r, g, b));
    }
    if let Some(width) = style.stroke_width {
        overrides.push(Operation {
            operator: b"w".to_vec(),
            operands: vec![Object::Real(width)],
        });
    }
    if let Some(dash) = &style.dash {
        overrides.push(Operation {
            operator: b"d".to_vec(),
            operands: vec![
                Object::Array(dash.iter().map(|v| Object::Real(*v)).collect()),
                Object::Real(style.dash_phase.unwrap_or(0.0).max(0.0)),
            ],
        });
    }
    // Insert closing `Q` after the element, then `q` + the overrides before it,
    // so the final order is: q  <overrides>  <element ops>  Q
    operations.insert(
        element.op_end + 1,
        Operation {
            operator: b"Q".to_vec(),
            operands: Vec::new(),
        },
    );
    // Insert overrides in reverse at op_start so they end up in declared order.
    for op in overrides.into_iter().rev() {
        operations.insert(element.op_start, op);
    }
    operations.insert(
        element.op_start,
        Operation {
            operator: b"q".to_vec(),
            operands: Vec::new(),
        },
    );
    Ok(encode_content(&operations))
}

/// One RGB colour-setting operation (`rg` for fill, `RG` for stroke).
fn rgb_op(operator: &[u8], r: f64, g: f64, b: f64) -> Operation {
    Operation {
        operator: operator.to_vec(),
        operands: vec![Object::Real(r), Object::Real(g), Object::Real(b)],
    }
}

/// A `/<name> gs` operation selecting a named `/ExtGState` resource.
fn gs_op(name: &[u8]) -> Operation {
    Operation {
        operator: b"gs".to_vec(),
        operands: vec![Object::Name(name.to_vec())],
    }
}

/// Apply a constant opacity to the element at `index` (text, image **or** shape)
/// by wrapping its operation range in `q /<gstate> gs … Q`. `gstate` is the
/// resource name of a `/ExtGState` (carrying `/ca` and optionally `/CA`) the
/// caller has registered on the page's `/Resources`. Like [`transform_element`]
/// the element's internal coordinates are untouched; only the graphics state in
/// effect for that run changes. For an image (`Do`) this is the only way to set
/// its alpha; shapes can use this or [`set_path_style`]'s alpha (same mechanism).
///
/// The emitted wrapping is exactly: `q  /<gstate> gs  <element ops>  Q`.
pub fn set_element_opacity(content: &[u8], index: usize, gstate: &[u8]) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;

    // Insert closing `Q` after the element, then `q` + `/<gstate> gs` before it,
    // so the final order is: q  /<gstate> gs  <element ops>  Q
    operations.insert(
        element.op_end + 1,
        Operation {
            operator: b"Q".to_vec(),
            operands: Vec::new(),
        },
    );
    operations.insert(element.op_start, gs_op(gstate));
    operations.insert(
        element.op_start,
        Operation {
            operator: b"q".to_vec(),
            operands: Vec::new(),
        },
    );
    Ok(encode_content(&operations))
}

/// Compute the **effective** graphics state in force at operation `boundary` by a
/// last-write-wins scan over `operations[0..boundary]`, returning the original
/// state-setting [`Operation`]s (cloned, in a canonical re-emit order) that the
/// paint at `boundary` depends on but which live *outside* the element's range.
///
/// Captured slots (each tracks the last value still in scope, honouring the
/// `q`/`Q` save/restore stack): fill colour (`rg`/`g`/`k`, or `cs`+`scn`/`sc`),
/// stroke colour (`RG`/`G`/`K`, or `CS`+`SCN`/`SC`), line width (`w`), dash (`d`),
/// line cap (`J`), line join (`j`), miter limit (`M`), the active `/ExtGState`
/// (`gs`), and the text font+size (`Tf`, painted with the fill colour). Only
/// operators that were *actually set* before `boundary` are emitted — no defaults
/// are fabricated. The colour-space (`cs`/`CS`) op is paired with its `scn`/`SCN`
/// so the colour resolves in the right space at the new position.
///
/// Re-emit order: graphics-state resource (`gs`) first, then line params
/// (`w`/`d`/`J`/`j`/`M`), then fill colour-space + colour, then stroke
/// colour-space + colour, then font (`Tf`). This places appearance state before
/// the moved run inside its `q … Q`; the trailing `Q` restores, so nothing leaks.
fn effective_state_ops(operations: &[Operation], boundary: usize) -> Vec<Operation> {
    /// One save/restore frame: the last-seen op for each tracked slot, `None`
    /// until set. `fill_cs`/`stroke_cs` hold the colour-space op so a later
    /// `scn`/`SCN` re-emits in the right space; `fill`/`stroke` hold the colour op.
    #[derive(Clone, Default)]
    struct Frame {
        gs: Option<Operation>,
        line_width: Option<Operation>,
        dash: Option<Operation>,
        line_cap: Option<Operation>,
        line_join: Option<Operation>,
        miter: Option<Operation>,
        fill_cs: Option<Operation>,
        fill: Option<Operation>,
        stroke_cs: Option<Operation>,
        stroke: Option<Operation>,
        font: Option<Operation>,
    }

    let mut st = Frame::default();
    let mut stack: Vec<Frame> = Vec::new();

    for op in operations.iter().take(boundary) {
        match op.operator.as_slice() {
            b"q" => stack.push(st.clone()),
            b"Q" => {
                if let Some(prev) = stack.pop() {
                    st = prev;
                }
            }
            // Fill colour. A shorthand colour op (`rg`/`g`/`k`) also fixes the
            // space, so a stale `cs` no longer applies → drop the paired `cs`.
            b"rg" | b"g" | b"k" => {
                st.fill = Some(op.clone());
                st.fill_cs = None;
            }
            // Stroke colour shorthand — same reasoning for the stroke `CS`.
            b"RG" | b"G" | b"K" => {
                st.stroke = Some(op.clone());
                st.stroke_cs = None;
            }
            // Explicit colour-space selection (paired with a following scn/SCN).
            b"cs" => st.fill_cs = Some(op.clone()),
            b"CS" => st.stroke_cs = Some(op.clone()),
            b"scn" | b"sc" => st.fill = Some(op.clone()),
            b"SCN" | b"SC" => st.stroke = Some(op.clone()),
            b"w" => st.line_width = Some(op.clone()),
            b"d" => st.dash = Some(op.clone()),
            b"J" => st.line_cap = Some(op.clone()),
            b"j" => st.line_join = Some(op.clone()),
            b"M" => st.miter = Some(op.clone()),
            b"gs" => st.gs = Some(op.clone()),
            b"Tf" => st.font = Some(op.clone()),
            _ => {}
        }
    }

    // Emit in a stable, render-correct order. `cs`/`CS` precede their `scn`/`SCN`.
    let mut out: Vec<Operation> = Vec::new();
    out.extend(st.gs);
    out.extend(st.line_width);
    out.extend(st.dash);
    out.extend(st.line_cap);
    out.extend(st.line_join);
    out.extend(st.miter);
    out.extend(st.fill_cs);
    out.extend(st.fill);
    out.extend(st.stroke_cs);
    out.extend(st.stroke);
    out.extend(st.font);
    out
}

/// Change the paint order (z-order) of the element at `index` by splicing its
/// whole operation range to a new position in the page content stream and
/// re-wrapping it in `q … Q`.
///
/// To keep the element's **appearance** identical at its new home, the graphics
/// state it depends on but does not itself set — fill/stroke colour (`rg`/`g`/`k`,
/// `RG`/`G`/`K`, `cs`/`CS`+`scn`/`SCN`), line width (`w`), dash (`d`), caps/joins
/// (`J`/`j`/`M`), the active `/ExtGState` (`gs`) and, for text, the font (`Tf`) —
/// is captured by a last-write-wins scan over the operators preceding the element
/// and **re-emitted inside the `q … Q`, before the moved run**. The trailing `Q`
/// restores the prior state, so the move neither inherits a wrong state at its new
/// position nor leaks state onto neighbours.
///
/// * `to_front == true` → moved to the **end** of the stream → painted last →
///   visually on top of everything else.
/// * `to_front == false` → moved to the **start** of the stream → painted first
///   → behind everything else.
///
/// Works for text, image and shape elements addressed by their unified index.
/// (Images carry no colour state; capturing nothing extra is harmless.) The
/// element's index changes after the splice (it is now first or last among the
/// elements) — callers should re-read [`extract_elements`]. Returns `Err` for an
/// out-of-range index. The stream stays balanced (the spliced run is
/// self-contained and the `q … Q` it gains is itself balanced).
pub fn reorder_element(content: &[u8], index: usize, to_front: bool) -> Result<Vec<u8>> {
    let mut operations = parse_content(content)?;
    let element = elements_from_ops(&operations, &FontDecoders::new(), &BTreeMap::new())
        .into_iter()
        .nth(index)
        .ok_or_else(|| EngineError::Missing(format!("content element #{index}")))?;

    // Capture the effective graphics state at the element's first op, BEFORE the
    // range is lifted (indices still refer to the original stream).
    let state_ops = effective_state_ops(&operations, element.op_start);

    // Lift the element's operation range out of the stream (it is contiguous).
    let moved: Vec<Operation> = operations
        .drain(element.op_start..=element.op_end)
        .collect();

    // Re-wrap the lifted run in a balanced `q … Q`, re-emitting the captured
    // state before it so it renders identically at its new position and does not
    // leak its own state onto neighbours.
    let mut wrapped: Vec<Operation> = Vec::with_capacity(moved.len() + state_ops.len() + 2);
    wrapped.push(Operation {
        operator: b"q".to_vec(),
        operands: Vec::new(),
    });
    wrapped.extend(state_ops);
    wrapped.extend(moved);
    wrapped.push(Operation {
        operator: b"Q".to_vec(),
        operands: Vec::new(),
    });

    if to_front {
        // Painted last → on top. Append at the very end.
        operations.extend(wrapped);
    } else {
        // Painted first → behind. Prepend at the very start.
        for (offset, op) in wrapped.into_iter().enumerate() {
            operations.insert(offset, op);
        }
    }
    Ok(encode_content(&operations))
}

// ─── content creation (add shapes/frames) ────────────────────────────────────

/// Format a number for a content stream (no scientific notation, trimmed).
pub(crate) fn num(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return (value as i64).to_string();
    }
    let mut text = format!("{value:.3}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

/// RGB colour, components in `0.0..=1.0`.
pub type Rgb = [f64; 3];

/// Build content-stream bytes that draw a rectangle: a **stroked** frame (table
/// cell / box border), a **filled** box, or both. Coordinates are PDF user space
/// (origin bottom-left). Wrapped in `q … Q` so it never leaks graphics state.
pub fn rectangle_ops(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    stroke: Option<Rgb>,
    fill: Option<Rgb>,
    line_width: f64,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"q\n");
    if let Some([r, g, b]) = fill {
        out.extend_from_slice(format!("{} {} {} rg\n", num(r), num(g), num(b)).as_bytes());
    }
    if let Some([r, g, b]) = stroke {
        out.extend_from_slice(format!("{} {} {} RG\n", num(r), num(g), num(b)).as_bytes());
    }
    out.extend_from_slice(format!("{} w\n", num(line_width)).as_bytes());
    out.extend_from_slice(
        format!("{} {} {} {} re\n", num(x), num(y), num(width), num(height)).as_bytes(),
    );
    let paint: &[u8] = match (fill.is_some(), stroke.is_some()) {
        (true, true) => b"B\n",  // fill then stroke
        (true, false) => b"f\n", // fill only
        _ => b"S\n",             // stroke only (default)
    };
    out.extend_from_slice(paint);
    out.extend_from_slice(b"Q\n");
    out
}

/// Build content-stream bytes that draw a straight line from `(x1,y1)` to
/// `(x2,y2)` — table rules, separators, underlines.
pub fn line_ops(x1: f64, y1: f64, x2: f64, y2: f64, stroke: Rgb, line_width: f64) -> Vec<u8> {
    let [r, g, b] = stroke;
    let mut out = Vec::new();
    out.extend_from_slice(b"q\n");
    out.extend_from_slice(format!("{} {} {} RG\n", num(r), num(g), num(b)).as_bytes());
    out.extend_from_slice(format!("{} w\n", num(line_width)).as_bytes());
    out.extend_from_slice(format!("{} {} m\n", num(x1), num(y1)).as_bytes());
    out.extend_from_slice(format!("{} {} l\n", num(x2), num(y2)).as_bytes());
    out.extend_from_slice(b"S\nQ\n");
    out
}

/// Build content-stream bytes that draw an open arrowhead (a stroked "V") at the
/// `(x2,y2)` end of a line whose direction is `(x1,y1) -> (x2,y2)`. Matches the
/// `/LE [/None /OpenArrow]` line-ending of a `/Line` annotation. Returns empty
/// bytes for a degenerate (zero-length) line.
pub fn arrowhead_ops(x1: f64, y1: f64, x2: f64, y2: f64, stroke: Rgb, line_width: f64) -> Vec<u8> {
    let [r, g, b] = stroke;
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt();
    let mut out = Vec::new();
    if len < 1e-6 {
        return out;
    }
    // Unit vector along the line, then its reverse (the barbs splay backwards
    // from the tip). Barb length scales with the stroke but stays visible.
    let (ux, uy) = (dx / len, dy / len);
    let (rx, ry) = (-ux, -uy);
    let head = (3.0 * line_width).max(8.0);
    let angle = 25.0_f64.to_radians();
    let (sin_a, cos_a) = angle.sin_cos();
    // Reversed unit vector rotated by +/- angle, scaled to the barb length.
    let lx = x2 + head * (rx * cos_a - ry * sin_a);
    let ly = y2 + head * (rx * sin_a + ry * cos_a);
    let r2x = x2 + head * (rx * cos_a + ry * sin_a);
    let r2y = y2 + head * (-rx * sin_a + ry * cos_a);
    out.extend_from_slice(b"q\n");
    out.extend_from_slice(format!("{} {} {} RG\n", num(r), num(g), num(b)).as_bytes());
    out.extend_from_slice(format!("{} w\n", num(line_width)).as_bytes());
    out.extend_from_slice(format!("{} {} m\n", num(lx), num(ly)).as_bytes());
    out.extend_from_slice(format!("{} {} l\n", num(x2), num(y2)).as_bytes());
    out.extend_from_slice(format!("{} {} l\n", num(r2x), num(r2y)).as_bytes());
    out.extend_from_slice(b"S\nQ\n");
    out
}

/// Build content-stream bytes that draw an ellipse centered at `(cx, cy)` with
/// radii `(rx, ry)`, approximated by four cubic Béziers. Stroked, filled or both.
pub fn ellipse_ops(
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    stroke: Option<Rgb>,
    fill: Option<Rgb>,
    line_width: f64,
) -> Vec<u8> {
    const K: f64 = 0.552_284_749_8; // 4/3 * (sqrt(2) - 1) — circle→Bézier constant
    let (kx, ky) = (rx * K, ry * K);
    let mut out = Vec::new();
    out.extend_from_slice(b"q\n");
    if let Some([r, g, b]) = fill {
        out.extend_from_slice(format!("{} {} {} rg\n", num(r), num(g), num(b)).as_bytes());
    }
    if let Some([r, g, b]) = stroke {
        out.extend_from_slice(format!("{} {} {} RG\n", num(r), num(g), num(b)).as_bytes());
    }
    out.extend_from_slice(format!("{} w\n", num(line_width)).as_bytes());
    let c = |x1: f64, y1: f64, x2: f64, y2: f64, x3: f64, y3: f64| {
        format!(
            "{} {} {} {} {} {} c\n",
            num(x1),
            num(y1),
            num(x2),
            num(y2),
            num(x3),
            num(y3)
        )
    };
    out.extend_from_slice(format!("{} {} m\n", num(cx + rx), num(cy)).as_bytes());
    out.extend_from_slice(c(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry).as_bytes());
    out.extend_from_slice(c(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy).as_bytes());
    out.extend_from_slice(c(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry).as_bytes());
    out.extend_from_slice(c(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy).as_bytes());
    let paint: &[u8] = match (fill.is_some(), stroke.is_some()) {
        (true, true) => b"B\n",
        (true, false) => b"f\n",
        _ => b"S\n",
    };
    out.extend_from_slice(paint);
    out.extend_from_slice(b"Q\n");
    out
}

/// Build content-stream bytes for a polyline/polygon through `points` (PDF
/// user-space). `close` joins the last point back to the first. Stroked, filled
/// or both. Empty when fewer than two points.
pub fn polygon_ops(
    points: &[(f64, f64)],
    close: bool,
    stroke: Option<Rgb>,
    fill: Option<Rgb>,
    line_width: f64,
) -> Vec<u8> {
    let mut out = Vec::new();
    if points.len() < 2 {
        return out;
    }
    out.extend_from_slice(b"q\n");
    if let Some([r, g, b]) = fill {
        out.extend_from_slice(format!("{} {} {} rg\n", num(r), num(g), num(b)).as_bytes());
    }
    if let Some([r, g, b]) = stroke {
        out.extend_from_slice(format!("{} {} {} RG\n", num(r), num(g), num(b)).as_bytes());
    }
    out.extend_from_slice(format!("{} w\n", num(line_width)).as_bytes());
    let (x0, y0) = points[0];
    out.extend_from_slice(format!("{} {} m\n", num(x0), num(y0)).as_bytes());
    for &(x, y) in &points[1..] {
        out.extend_from_slice(format!("{} {} l\n", num(x), num(y)).as_bytes());
    }
    if close {
        out.extend_from_slice(b"h\n");
    }
    let paint: &[u8] = match (fill.is_some(), stroke.is_some()) {
        (true, true) => b"B\n",
        (true, false) => b"f\n",
        _ if close => b"s\n",
        _ => b"S\n",
    };
    out.extend_from_slice(paint);
    out.extend_from_slice(b"Q\n");
    out
}

/// Build content-stream bytes that draw the image XObject named `name` (already
/// registered in the page's `/Resources /XObject`) into the rectangle at
/// `(x, y)` with size `(w, h)` in PDF user space. Opacity, if any, is applied by
/// the caller wrapping this in an `/ExtGState` block.
pub fn image_ops(name: &[u8], x: f64, y: f64, w: f64, h: f64) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"q\n");
    // An image XObject is drawn through the unit square: this CTM scales it to
    // (w, h) and translates it to (x, y).
    out.extend_from_slice(
        format!("{} 0 0 {} {} {} cm\n", num(w), num(h), num(x), num(y)).as_bytes(),
    );
    out.push(b'/');
    out.extend_from_slice(name);
    out.extend_from_slice(b" Do\nQ\n");
    out
}

/// Content-stream ops to draw image XObject `name` as a `w×h` rectangle whose
/// **centre** sits at `(cx, cy)`, rotated `rotation_deg`° counter-clockwise about
/// that centre. Used for image watermarks.
///
/// An image draws through the unit square, so the single concatenated CTM is
/// `T(cx,cy) · R(θ) · S(w,h) · T(-0.5,-0.5)`: scale the unit square to `w×h`,
/// shift it so its centre is at the origin, rotate, then translate to `(cx,cy)`.
/// Pre-multiplied to the 2×3 form `[a b c d e f]`:
/// `a = w·cos`, `b = w·sin`, `c = -h·sin`, `d = h·cos`,
/// `e = cx - (w·cos - h·sin)/2`, `f = cy - (w·sin + h·cos)/2`.
pub fn image_ops_centered_rotated(
    name: &[u8],
    cx: f64,
    cy: f64,
    w: f64,
    h: f64,
    rotation_deg: f64,
) -> Vec<u8> {
    let (sin, cos) = rotation_deg.to_radians().sin_cos();
    let a = w * cos;
    let b = w * sin;
    let c = -h * sin;
    let d = h * cos;
    let e = cx - (a + c) / 2.0;
    let f = cy - (b + d) / 2.0;
    let mut out = Vec::new();
    out.extend_from_slice(b"q\n");
    out.extend_from_slice(
        format!(
            "{} {} {} {} {} {} cm\n",
            num(a),
            num(b),
            num(c),
            num(d),
            num(e),
            num(f),
        )
        .as_bytes(),
    );
    out.push(b'/');
    out.extend_from_slice(name);
    out.extend_from_slice(b" Do\nQ\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_reencodes_roundtrip_structure() {
        let content = b"BT /F1 12 Tf 100 700 Td (Hello) Tj ET";
        let ops = parse_content(content).unwrap();
        // BT, Tf, Td, Tj, ET
        assert_eq!(ops.len(), 5);
        assert_eq!(ops[3].operator, b"Tj");
        let runs = extract_text_runs(content).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "Hello");
    }

    #[test]
    fn replaces_text_run_text() {
        let content = b"BT /F1 12 Tf 0 0 Td (old) Tj ET";
        let edited = replace_text_run(content, 0, "new").unwrap();
        let runs = extract_text_runs(&edited).unwrap();
        assert_eq!(runs[0].text, "new");
    }

    #[test]
    fn group_lines_joins_adjacent_runs_and_spaces_real_gaps() {
        // Build three text runs on one baseline: a separately-drawn leading "N"
        // butting "om et adresse" (must join → "Nom et adresse"), then a real
        // word "ailleurs" after a clear gap (must keep a space).
        let mk = |text: &str, x: f64, w: f64| ContentElement {
            index: 0,
            kind: ElementKind::Text,
            label: text.to_string(),
            op_start: 0,
            op_end: 0,
            bounds: Some(Bounds {
                x,
                y: 100.0,
                width: w,
                height: 10.0,
            }),
            font: None,
            font_style: None,
            color: None,
            font_size: Some(10.0),
            rotation_deg: None,
            fill_alpha: None,
            nested: false,
            from_annotation: false,
            blend_mode: None,
            stroke_color: None,
            rendering_mode: 0,
            scale_x: 1.0,
            scale_y: 1.0,
            skew_x: 0.0,
            skew_y: 0.0,
            segments: Vec::new(),
            clip_bounds: None,
        };
        // "N" spans x=10..17 (right edge 17); "om et adresse" starts at 17 (gap 0
        // → join); "ailleurs" starts at 120 (large gap → space).
        let els = [
            mk("N", 10.0, 7.0),
            mk("om et adresse", 17.0, 80.0),
            mk("ailleurs", 120.0, 40.0),
        ];
        let lines = group_lines(&els);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Nom et adresse ailleurs");
    }

    #[test]
    fn group_lines_left_wrapped_run_keeps_word_boundary() {
        // Two runs whose baselines fall in the same row-cluster tolerance but the
        // second sits at the left margin (its centre slightly below): the second
        // is appended in row order with a large *negative* gap to the first's
        // right edge. That is a visual wrap, still a word boundary — must NOT fuse
        // "ASSURES" + "cerfa" into "ASSUREScerfa".
        let mk = |text: &str, x: f64, y: f64, w: f64| ContentElement {
            index: 0,
            kind: ElementKind::Text,
            label: text.to_string(),
            op_start: 0,
            op_end: 0,
            bounds: Some(Bounds {
                x,
                y,
                width: w,
                height: 10.0,
            }),
            font: None,
            font_style: None,
            color: None,
            font_size: Some(10.0),
            rotation_deg: None,
            fill_alpha: None,
            nested: false,
            from_annotation: false,
            blend_mode: None,
            stroke_color: None,
            rendering_mode: 0,
            scale_x: 1.0,
            scale_y: 1.0,
            skew_x: 0.0,
            skew_y: 0.0,
            segments: Vec::new(),
            clip_bounds: None,
        };
        // "ASSURES" at top (y=100.5, sorts first); "cerfa" just below (y=99.5,
        // within the 0.6×h tolerance) but at the left margin (x=10).
        let els = [
            mk("ASSURES", 400.0, 100.5, 38.0),
            mk("cerfa", 10.0, 99.5, 30.0),
        ];
        let lines = group_lines(&els);
        assert_eq!(lines.len(), 1, "same row cluster");
        assert_eq!(lines[0].text, "ASSURES cerfa", "wrap is a word boundary");
    }

    #[test]
    fn apostrophe_runs_apply_implicit_line_move_and_are_extracted() {
        // `'` (next-line-show) carries an implicit `T*`: it must drop the
        // baseline by the current leading BEFORE showing, and it is a text-show
        // op so it is extracted. Regression: invoice text shown via `'` was
        // dropped entirely and the whole block drifted up by its leading
        // (e.g. "Abonnement Freebox Ultra" rendered on the title's line).
        let content = b"BT /F1 10 Tf 100 700 Tm (A) Tj 12 TL (B) ' (C) ' ET";
        let texts: Vec<_> = extract_elements(content)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 3, "Tj + two ' runs are all extracted");
        let ys: Vec<f64> = texts.iter().map(|e| e.bounds.unwrap().y).collect();
        // Same font size, so the baseline delta equals the 12-unit leading.
        assert!(
            (ys[0] - ys[1] - 12.0).abs() < 1e-6,
            "first ' moved down 12: {ys:?}"
        );
        assert!(
            (ys[1] - ys[2] - 12.0).abs() < 1e-6,
            "second ' moved down 12: {ys:?}"
        );
    }

    #[test]
    fn quote_run_is_counted_and_editable_in_place() {
        // `aw ac (txt) "` sets spacing then next-line-shows txt. It must be
        // reachable by run index and editable in place, preserving the `"`
        // operator (and so its line-move semantics).
        let content = b"BT /F1 10 Tf 0 700 Tm (a) Tj 14 TL 5 1 (b) \" ET";
        let runs = extract_text_runs(content).unwrap();
        assert_eq!(runs.len(), 2, "Tj + \" run both counted");
        assert_eq!(runs[1].text, "b");
        let edited = replace_text_run(content, 1, "Z").unwrap();
        let runs2 = extract_text_runs(&edited).unwrap();
        assert_eq!(runs2[1].text, "Z");
        assert!(count(&edited, b"\"") >= 1, "the \" operator is preserved");
    }

    #[test]
    fn visual_rtl_run_keeps_its_numbers_left_to_right() {
        // A producer that lays a run out visually also draws the numbers inside
        // it right-to-left: the logical `טופס 0101` arrives as `1010 ספוטב וחומדכ`
        // (and `טופס 801/101` as `101/108 …`). A plain character reversal flips
        // those digits back and loses the number — measured on teum-mass, where
        // the export read `טופס 1010` and `טופס 101/108`. Digits are weak LTR and
        // must keep their own order inside a right-to-left run.
        for logical in ["כמדווח בטופס 0101.", "יש לשמור אישור זה יחד עם טופס 801/101"] {
            // What a producer lays out: the right-to-left text reversed, but the
            // NUMBER already reading left to right — a renderer never reverses
            // digits, even inside a right-to-left line. A plain character
            // reversal flips them back and loses the number.
            let mut visual: String = logical.chars().rev().collect();
            let digits: String = visual
                .chars()
                .filter(|c| c.is_ascii_digit() || *c == '/')
                .collect();
            let reversed_digits: String = digits.chars().rev().collect();
            visual = visual.replacen(&digits, &reversed_digits, 1);

            let recovered = reorder_visual_rtl(&visual).expect("RTL run is reordered");
            let number: String = logical
                .chars()
                .filter(|c| c.is_ascii_digit() || *c == '/')
                .collect();
            assert!(
                recovered.contains(&number),
                "the number {number:?} keeps its order: {recovered:?}"
            );
        }
    }

    #[test]
    fn reorders_visual_hebrew_run_to_logical() {
        // teum-mass.pdf's first heading is stored in VISUAL (reversed) order:
        // "מדינת ישראל / האוצר" (State of Israel / Treasury) surfaces as
        // "רצואה / לארשי תנידמ". Visual→logical reversal must recover the
        // readable order (and `run_direction` then reports RTL).
        let visual = "רצואה / לארשי תנידמ";
        let logical = reorder_visual_rtl(visual).expect("RTL run is reordered");
        assert_eq!(logical, "מדינת ישראל / האוצר");
        assert_eq!(
            crate::text::run_direction(&logical),
            crate::text::Direction::Rtl,
        );
    }

    #[test]
    fn visual_hebrew_with_final_form_at_word_start_is_reversed() {
        // "רשות המיסים בישראל": the visual form puts the final mem ם at a word
        // START (`םיסימה`), proving visual order ⇒ reverse to logical.
        let visual = "לארשיב םיסימה תושר";
        let logical = reorder_visual_rtl(visual).expect("misplaced final ⇒ reverse");
        assert_eq!(logical, "רשות המיסים בישראל");
        // In the recovered logical text every final form ends its word.
        assert!(logical.contains('\u{05DD}')); // final mem present
    }

    #[test]
    fn already_logical_hebrew_run_is_left_untouched() {
        // "שלום עולם" is already logical: final mem ם closes each word, so the
        // guard must NOT double-reverse it.
        let logical = "שלום עולם";
        assert_eq!(
            reorder_visual_rtl(logical),
            None,
            "well-placed final forms ⇒ already logical ⇒ no reversal",
        );
    }

    #[test]
    fn latin_run_is_never_reordered() {
        // No RTL scalar ⇒ leave LTR text and its order completely alone (the
        // s1106-style Latin document must be byte-for-byte unchanged).
        assert_eq!(reorder_visual_rtl("Hello, World 123"), None);
    }

    #[test]
    fn arabic_run_is_reversed_when_rtl_dominant() {
        // No Hebrew final-form heuristic exists for Arabic, so an RTL-dominant
        // Arabic run is reversed wholesale to recover logical order.
        let visual: String = "العربية".chars().rev().collect();
        assert_eq!(reorder_visual_rtl(&visual).as_deref(), Some("العربية"));
    }

    #[test]
    fn removes_text_run_but_keeps_other_ops() {
        let content = b"q 1 0 0 1 0 0 cm /Im0 Do Q BT (gone) Tj ET";
        let edited = remove_text_run(content, 0).unwrap();
        assert!(extract_text_runs(&edited).unwrap().is_empty());
        // The image draw must survive.
        assert!(
            edited.windows(2).any(|w| w == b"Do"),
            "image Do must remain"
        );
    }

    #[test]
    fn inline_image_survives_reencode() {
        let content = b"q BI /W 1 /H 1 ID \x00\xFF EI Q BT (t) Tj ET";
        let ops = parse_content(content).unwrap();
        let reencoded = encode_content(&ops);
        assert!(reencoded.windows(2).any(|w| w == b"BI"));
        assert!(reencoded.windows(2).any(|w| w == b"EI"));
    }

    /// The captured `BI` body (what `capture_inline_image` stores) for the raw of a
    /// parsed `BI` op — the slice after `BI`, up to and including `EI`.
    fn captured_bi_body(content: &[u8]) -> Vec<u8> {
        let ops = parse_content(content).unwrap();
        let op = ops.iter().find(|o| o.operator == b"BI").expect("BI op");
        match op.operands.first() {
            Some(Object::String(raw, _)) => raw.clone(),
            other => panic!("BI operand not a string: {other:?}"),
        }
    }

    #[test]
    fn parse_inline_image_expands_abbreviations() {
        // 2×1 RGB image, 8 bpc, 6 sample bytes, no filter.
        let content = b"BI /W 2 /H 1 /BPC 8 /CS /RGB /IM false ID \x01\x02\x03\x04\x05\x06 EI";
        let raw = captured_bi_body(content);
        let img = parse_inline_image(&raw).expect("inline image parsed");
        // Abbreviated keys mapped to their long names.
        assert_eq!(img.dict.get(b"Width").and_then(Object::as_i64), Some(2));
        assert_eq!(img.dict.get(b"Height").and_then(Object::as_i64), Some(1));
        assert_eq!(
            img.dict.get(b"BitsPerComponent").and_then(Object::as_i64),
            Some(8)
        );
        // `/CS /RGB` device abbreviation expanded to the long name.
        assert_eq!(
            img.dict.get(b"ColorSpace").and_then(Object::as_name),
            Some(b"DeviceRGB".as_slice())
        );
        // Data is exactly the six sample bytes (no `/Filter` → clamped to length).
        assert_eq!(img.data, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn parse_inline_image_normalizes_filter_names() {
        let content = b"BI /W 1 /H 1 /F [/AHx /Fl] ID 78 9c EI";
        let raw = captured_bi_body(content);
        let img = parse_inline_image(&raw).expect("inline image parsed");
        // `/F` → `/Filter`, and each abbreviation expanded so the decode pipeline
        // and the image decoder both recognise the long names.
        let filter = img.dict.get(b"Filter").and_then(Object::as_array).unwrap();
        let names: Vec<&[u8]> = filter.iter().filter_map(Object::as_name).collect();
        assert_eq!(names, vec![b"ASCIIHexDecode".as_slice(), b"FlateDecode"]);
    }

    #[test]
    fn parse_inline_image_finds_ei_past_raw_ei_bytes() {
        // 8×1 image-mask (1 bpc) → ceil(8/8)*1 = 1 byte of data, here `0x45`
        // ("E"). Followed by " EI". A naive "first EI" scan over the data + a
        // literal "EI" later would mis-cut; the length clamp keeps just the byte.
        // Build data whose single sample byte is 'E' (0x45) and ensure a literal
        // 0x45 0x49 ("EI") sits *inside* a longer unfiltered grid is handled.
        // Use a 16-wide mask: ceil(16/8)*1 = 2 bytes = exactly [0x45, 0x49].
        let content = b"BI /W 16 /H 1 /IM true ID \x45\x49 EI";
        let raw = captured_bi_body(content);
        let img = parse_inline_image(&raw).expect("inline image parsed");
        assert_eq!(img.dict.get(b"Width").and_then(Object::as_i64), Some(16));
        assert_eq!(
            img.dict.get(b"ImageMask").and_then(Object::as_bool),
            Some(true)
        );
        // The data is the two real bytes 0x45 0x49 — the trailing ` EI` delimiter
        // was correctly excluded even though the sample bytes spell "EI".
        assert_eq!(img.data, vec![0x45, 0x49]);
    }

    #[test]
    fn inline_image_surfaces_as_image_element() {
        // A `cm` places the unit square, then a 1×1 inline image is drawn.
        let content = b"q 20 0 0 10 5 5 cm BI /W 1 /H 1 /CS /G /BPC 8 ID \x80 EI Q";
        let elements = extract_elements(content).unwrap();
        let img = elements
            .iter()
            .find(|e| e.kind == ElementKind::Image)
            .expect("inline image element");
        assert_eq!(img.label, "inline image");
        // Bounds come from the placement CTM's unit square: 20×10 at (5, 5).
        let b = img.bounds.expect("bounds");
        assert!((b.width - 20.0).abs() < 1e-6 && (b.height - 10.0).abs() < 1e-6);
        assert!((b.x - 5.0).abs() < 1e-6 && (b.y - 5.0).abs() < 1e-6);
    }

    fn count(data: &[u8], needle: &[u8]) -> usize {
        if data.len() < needle.len() {
            return 0;
        }
        data.windows(needle.len()).filter(|w| *w == needle).count()
    }

    #[test]
    fn groups_shapes_images_and_text() {
        // a filled rectangle (frame), an image, and a text run.
        let content = b"10 10 100 50 re f q /Im0 Do Q BT (hi) Tj ET";
        let elements = extract_elements(content).unwrap();
        let kinds: Vec<ElementKind> = elements.iter().map(|e| e.kind.clone()).collect();
        assert!(kinds.contains(&ElementKind::Path), "rectangle => Path");
        assert!(kinds.contains(&ElementKind::Image), "Do => Image");
        assert!(kinds.contains(&ElementKind::Text), "Tj => Text");
    }

    #[test]
    fn removes_a_shape_keeps_the_rest() {
        let content = b"10 10 100 50 re f BT (keep) Tj ET";
        let path_index = extract_elements(content)
            .unwrap()
            .into_iter()
            .position(|e| e.kind == ElementKind::Path)
            .unwrap();
        let edited = remove_element(content, path_index).unwrap();
        assert_eq!(count(&edited, b"re"), 0, "shape removed");
        assert!(count(&edited, b"Tj") >= 1, "text kept");
    }

    #[test]
    fn duplicates_a_shape() {
        let content = b"10 10 100 50 re f";
        let edited = duplicate_element(content, 0).unwrap();
        assert_eq!(count(&edited, b"re"), 2, "shape now appears twice");
    }

    #[test]
    fn computes_shape_bounds_and_hit_tests() {
        let content = b"10 20 100 50 re f";
        let elements = extract_elements(content).unwrap();
        let bounds = elements[0].bounds.expect("shape has bounds");
        assert!((bounds.x - 10.0).abs() < 0.01);
        assert!((bounds.y - 20.0).abs() < 0.01);
        assert!((bounds.width - 100.0).abs() < 0.01);
        assert!((bounds.height - 50.0).abs() < 0.01);
        assert!(bounds.contains(50.0, 40.0), "point inside");
        assert!(!bounds.contains(0.0, 0.0), "point outside");
    }

    #[test]
    fn computes_text_bounds_from_matrices() {
        let content = b"BT /F1 24 Tf 100 700 Td (Hello) Tj ET";
        let elements = extract_elements(content).unwrap();
        let bounds = elements[0].bounds.expect("text has bounds");
        // origin around (100, 700), some positive size
        assert!((bounds.x - 100.0).abs() < 1.0);
        assert!(bounds.width > 0.0 && bounds.height > 0.0);
    }

    #[test]
    fn moves_a_shape_via_translation() {
        let content = b"10 10 100 50 re f";
        let edited = move_element(content, 0, 5.0, -3.0).unwrap();
        assert!(count(&edited, b"cm") >= 1, "translation matrix added");
        assert!(
            count(&edited, b"q") >= 1 && count(&edited, b"Q") >= 1,
            "wrapped in q/Q"
        );
        let paths = extract_elements(&edited)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ElementKind::Path)
            .count();
        assert_eq!(paths, 1, "still one shape after move");
    }

    #[test]
    fn strip_marked_content_removes_only_the_matching_subtype() {
        // A header block (T=h), a footer block (T=f), and untagged body content.
        let content = b"10 10 100 50 re f\n\
/GPHF <</T (h)>> BDC\nBT /F 12 Tf (HEADER) Tj ET\nEMC\n\
/GPHF <</T (f)>> BDC\nBT /F 12 Tf (FOOTER) Tj ET\nEMC\n\
BT /F 12 Tf (BODY) Tj ET";
        let no_header = strip_marked_content(content, b"h").unwrap();
        let s = String::from_utf8_lossy(&no_header);
        assert!(!s.contains("HEADER"), "header stripped");
        assert!(s.contains("FOOTER"), "footer kept");
        assert!(s.contains("BODY"), "body kept");
        assert!(s.contains("re"), "untagged path kept");

        let no_footer = strip_marked_content(content, b"f").unwrap();
        let s = String::from_utf8_lossy(&no_footer);
        assert!(s.contains("HEADER"), "header kept");
        assert!(!s.contains("FOOTER"), "footer stripped");
    }

    #[test]
    fn strip_marked_content_handles_nested_marked_content() {
        // A tagged header block that itself contains a nested (untagged) marked
        // block: the matching outer EMC must close the dropped span, not the inner.
        let content = b"/GPHF <</T (h)>> BDC\n\
(A) Tj\n/Span BDC (inner) Tj EMC\n(B) Tj\nEMC\n(C) Tj";
        let stripped = strip_marked_content(content, b"h").unwrap();
        let s = String::from_utf8_lossy(&stripped);
        assert!(!s.contains("(A)") && !s.contains("inner") && !s.contains("(B)"));
        assert!(s.contains("(C)"), "content after the block is preserved");
    }

    #[test]
    fn strip_marked_content_is_noop_without_marker() {
        let content = b"BT /F 12 Tf (plain) Tj ET";
        let out = strip_marked_content(content, b"h").unwrap();
        assert!(String::from_utf8_lossy(&out).contains("plain"));
    }

    #[test]
    fn extract_marked_content_text_reads_the_matching_subtype() {
        let content = b"10 10 100 50 re f\n\
/GPHF <</T (h)>> BDC\nq 0 0 0 rg BT /F 12 Tf 1 0 0 1 72 760 Tm (HELLO) Tj ET Q\nEMC\n\
/GPHF <</T (f)>> BDC\nBT /F 12 Tf (PAGE 1) Tj ET\nEMC\n\
BT /F 12 Tf (BODY) Tj ET";
        assert_eq!(
            extract_marked_content_text(content, b"h").as_deref(),
            Some("HELLO")
        );
        assert_eq!(
            extract_marked_content_text(content, b"f").as_deref(),
            Some("PAGE 1")
        );
    }

    #[test]
    fn extract_marked_content_text_is_none_without_marker() {
        let content = b"BT /F 12 Tf (plain) Tj ET";
        assert_eq!(extract_marked_content_text(content, b"h"), None);
        assert_eq!(extract_marked_content_text(content, b"f"), None);
    }

    // ─── /GPHF gate: header/footer excluded from extraction + counting ───────

    /// A `/GPHF` header span placed **before** two body runs — proving the gate
    /// is not an artefact of headers being appended last.
    const GPHF_PREFIXED: &[u8] = b"/GPHF <</T (h)>> BDC\n\
q BT /F 12 Tf 50 760 Td (HEADER) Tj ET Q\nEMC\n\
BT /F 12 Tf 50 100 Td (BODY0) Tj ET\n\
BT /F 12 Tf 50 80 Td (BODY1) Tj ET";

    #[test]
    fn gphf_gate_excludes_prefixed_header_run_from_extraction() {
        let runs = extract_text_runs(GPHF_PREFIXED).unwrap();
        assert_eq!(
            runs.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            vec!["BODY0", "BODY1"],
            "the /GPHF header run is dropped; only body runs are extracted"
        );
    }

    #[test]
    fn gphf_gate_keeps_run_index_aligned_for_replace() {
        // Replacing body run #0 must edit BODY0 (not the prefixed HEADER): the
        // counter (nth_text_run) skips the /GPHF run exactly like extraction.
        let edited = replace_text_run(GPHF_PREFIXED, 0, "EDITED0").unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(s.contains("(EDITED0)"), "body run #0 replaced");
        assert!(s.contains("(HEADER)"), "header run untouched");
        assert!(s.contains("(BODY1)"), "other body run untouched");
        assert!(!s.contains("(BODY0)"), "the original body #0 text is gone");
        // After the edit the body runs re-extract as [EDITED0, BODY1] (still gated).
        let runs = extract_text_runs(&edited).unwrap();
        assert_eq!(
            runs.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            vec!["EDITED0", "BODY1"]
        );
    }

    #[test]
    fn gphf_gate_handles_header_and_footer_spans() {
        // Header AND footer /GPHF spans, both before the body run.
        let content = b"/GPHF <</T (h)>> BDC\nq BT /F 12 Tf 50 760 Td (HEAD) Tj ET Q\nEMC\n\
/GPHF <</T (f)>> BDC\nq BT /F 12 Tf 50 20 Td (FOOT) Tj ET Q\nEMC\n\
BT /F 12 Tf 50 100 Td (ONLYBODY) Tj ET";
        let runs = extract_text_runs(content).unwrap();
        assert_eq!(
            runs.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            vec!["ONLYBODY"],
            "both header and footer bands excluded"
        );
        let edited = replace_text_run(content, 0, "NEWBODY").unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(s.contains("(NEWBODY)") && s.contains("(HEAD)") && s.contains("(FOOT)"));
        assert!(!s.contains("(ONLYBODY)"));
    }

    #[test]
    fn gphf_gate_excludes_header_image_from_elements() {
        // A header IMAGE (a `Do`) inside /GPHF, then a body shape: the element view
        // must exclude the image entirely, leaving only the body path at index 0.
        let content = b"/GPHF <</T (h)>> BDC\nq 100 0 0 50 50 700 cm /Im0 Do Q\nEMC\n\
1 0 0 rg 10 10 30 30 re f";
        let elements = extract_elements(content).unwrap();
        assert!(
            elements.iter().all(|e| e.kind != ElementKind::Image),
            "the header image is dropped from the element view"
        );
        assert_eq!(elements.len(), 1, "only the body shape remains");
        assert_eq!(elements[0].kind, ElementKind::Path);
        assert_eq!(elements[0].index, 0, "body element re-indexed from 0");
        // remove_element(0) targets the body shape; the header image's `Do` stays.
        let edited = remove_element(content, 0).unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(s.contains("/Im0 Do"), "the header image Do is preserved");
        let after = extract_elements(&edited).unwrap();
        assert!(
            after.is_empty(),
            "the body shape was removed; the image stays gated"
        );
    }

    #[test]
    fn marked_content_op_mask_flags_only_the_gphf_span() {
        let content = b"BT /F 12 Tf 50 100 Td (BODY) Tj ET\n\
/GPHF <</T (h)>> BDC\nq (H) Tj Q\nEMC\n\
(AFTER) Tj";
        let mask = marked_content_op_mask(content, GPHF_MARKER).unwrap();
        let ops = parse_content(content).unwrap();
        assert_eq!(mask.len(), ops.len());
        let bdc = ops.iter().position(|o| o.operator == b"BDC").unwrap();
        let emc = ops.iter().position(|o| o.operator == b"EMC").unwrap();
        for (i, masked) in mask.iter().enumerate() {
            let inside = i >= bdc && i <= emc;
            assert_eq!(*masked, inside, "op #{i} mask should be {inside}");
        }
    }

    #[test]
    fn extract_marked_content_text_only_takes_the_first_span() {
        // Two header spans: only the first is recovered.
        let content = b"/GPHF <</T (h)>> BDC (FIRST) Tj EMC\n\
/GPHF <</T (h)>> BDC (SECOND) Tj EMC";
        assert_eq!(
            extract_marked_content_text(content, b"h").as_deref(),
            Some("FIRST")
        );
    }

    #[test]
    fn extract_marked_content_text_handles_nested_marked_content() {
        // The text shown directly in the tagged block (plus any nested span's
        // text) is gathered; the matching outer EMC ends collection.
        let content = b"/GPHF <</T (h)>> BDC\n\
(A) Tj\n/Span BDC (B) Tj EMC\n(C) Tj\nEMC\n(D) Tj";
        assert_eq!(
            extract_marked_content_text(content, b"h").as_deref(),
            Some("ABC")
        );
    }

    #[test]
    fn transform_element_wraps_in_q_cm_q() {
        // A scale matrix should wrap the shape in `q a b c d e f cm … Q` without
        // changing the structure (still one path) or its `re` op.
        let content = b"10 10 100 50 re f";
        let edited = transform_element(content, 0, [2.0, 0.0, 0.0, 2.0, 0.0, 0.0]).unwrap();
        assert_eq!(count(&edited, b"cm"), 1, "transform matrix added");
        assert!(
            count(&edited, b"q") >= 1 && count(&edited, b"Q") >= 1,
            "wrapped in q/Q"
        );
        assert_eq!(count(&edited, b"re"), 1, "the original re op is preserved");
        let paths = extract_elements(&edited)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ElementKind::Path)
            .count();
        assert_eq!(paths, 1, "still one shape after transform");
    }

    #[test]
    fn transform_element_identity_roundtrips_structurally() {
        // The identity matrix changes nothing visually; structurally it adds the
        // q/cm/Q wrapper but re-parsing still yields the same kinds of elements.
        let content = b"BT /F1 12 Tf 100 700 Td (Hi) Tj ET";
        let edited = transform_element(content, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]).unwrap();
        let runs = extract_text_runs(&edited).unwrap();
        assert_eq!(runs.len(), 1, "still one text run");
        assert_eq!(runs[0].text, "Hi", "text unchanged");
        assert_eq!(count(&edited, b"cm"), 1);
        assert!(count(&edited, b"q") >= 1 && count(&edited, b"Q") >= 1);
    }

    #[test]
    fn set_path_style_injects_new_fill_before_paint() {
        // Recolour a black rectangle red: a `1 0 0 rg` must be injected inside the
        // q/Q wrapper, the original `re`/`f` ops preserved, and the path still
        // reports the new fill colour when re-extracted.
        let content = b"10 10 100 50 re f";
        let style = PathStyle {
            fill: Some([1.0, 0.0, 0.0]),
            ..PathStyle::default()
        };
        let edited = set_path_style(content, 0, &style, None).unwrap();
        assert!(count(&edited, b"rg") >= 1, "fill colour op injected");
        assert_eq!(count(&edited, b"re"), 1, "original construction preserved");
        assert!(count(&edited, b"f") >= 1, "original paint preserved");
        assert!(
            count(&edited, b"q") >= 1 && count(&edited, b"Q") >= 1,
            "wrapped"
        );
        let paths = vector::vector_paths_from_ops(
            &parse_content(&edited).unwrap(),
            &crate::content::vector::ExtGStateParams::new(),
            &vector::NoNamedColors,
        );
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].fill, Some([1.0, 0.0, 0.0]), "fill is now red");
    }

    #[test]
    fn set_path_style_sets_stroke_width_and_dash() {
        // Stroke a line: override stroke colour, width and dash. The injected ops
        // (`RG`, `w`, `d`) appear and the path reports the new style.
        let content = b"10 10 m 110 10 l S";
        let style = PathStyle {
            stroke: Some([0.0, 0.0, 1.0]),
            stroke_width: Some(3.0),
            dash: Some(vec![4.0, 2.0]),
            ..PathStyle::default()
        };
        let edited = set_path_style(content, 0, &style, None).unwrap();
        assert!(count(&edited, b"RG") >= 1, "stroke colour injected");
        assert!(
            count(&edited, b" w") >= 1 || count(&edited, b"3 w") >= 1,
            "width injected"
        );
        assert!(count(&edited, b" d") >= 1, "dash injected");
        let paths = vector::vector_paths_from_ops(
            &parse_content(&edited).unwrap(),
            &crate::content::vector::ExtGStateParams::new(),
            &vector::NoNamedColors,
        );
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].stroke, Some([0.0, 0.0, 1.0]));
        assert!((paths[0].stroke_width - 3.0).abs() < 1e-9);
        assert_eq!(paths[0].dash, vec![4.0, 2.0]);
        assert_eq!(paths[0].dash_phase, 0.0);
    }

    #[test]
    fn set_path_style_on_non_path_index_errors() {
        // A text run is not a path → set_path_style must return Err.
        let content = b"BT /F1 12 Tf 0 0 Td (txt) Tj ET";
        let text_index = extract_elements(content)
            .unwrap()
            .into_iter()
            .position(|e| e.kind == ElementKind::Text)
            .unwrap();
        let result = set_path_style(content, text_index, &PathStyle::default(), None);
        assert!(result.is_err(), "styling a text element must fail");
    }

    #[test]
    fn set_path_style_emits_gs_for_alpha_when_named() {
        // With a registered gstate name and an alpha, a `/<name> gs` is injected
        // first inside the q/Q wrap, before the colour override.
        let content = b"10 10 100 50 re f";
        let style = PathStyle {
            fill: Some([1.0, 0.0, 0.0]),
            fill_alpha: Some(0.5),
            ..PathStyle::default()
        };
        let edited = set_path_style(content, 0, &style, Some(b"GpGs0")).unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(
            s.contains("/GpGs0 gs"),
            "gs op for the named gstate injected"
        );
        // gs must precede the fill colour op (declared-order injection).
        let gs_at = s.find("/GpGs0 gs").unwrap();
        let rg_at = s.find(" rg").or_else(|| s.find("rg")).unwrap();
        assert!(gs_at < rg_at, "gs comes before the colour op");
        assert!(
            count(&edited, b"re") == 1 && count(&edited, b"f") >= 1,
            "path preserved"
        );
    }

    #[test]
    fn set_path_style_skips_gs_without_alpha() {
        // A name is supplied but no alpha was requested → no gs op.
        let content = b"10 10 100 50 re f";
        let style = PathStyle {
            fill: Some([1.0, 0.0, 0.0]),
            ..PathStyle::default()
        };
        let edited = set_path_style(content, 0, &style, Some(b"GpGs0")).unwrap();
        assert!(
            !String::from_utf8_lossy(&edited).contains("gs"),
            "no gs without alpha"
        );
    }

    #[test]
    fn set_text_run_style_splits_run_into_styled_spans() {
        // "ABCDE" → colour [0,2), size on [2,4), [4,5) untouched. The split must
        // re-emit three shows: a red "AB", a resized "CD", and a plain "E", each
        // styled span wrapped in q/Q, original glyphs preserved across the split.
        let content = b"BT /F1 12 Tf 1 0 0 1 72 700 Tm (ABCDE) Tj ET";
        let spans = vec![
            (
                0usize,
                2usize,
                TextStylePatch {
                    color: Some([1.0, 0.0, 0.0]),
                    ..Default::default()
                },
            ),
            (
                2usize,
                4usize,
                TextStylePatch {
                    size_pt: Some(24.0),
                    ..Default::default()
                },
            ),
        ];
        let edited = set_text_run_style(content, 0, &spans, &FontDecoders::new()).unwrap();
        let s = String::from_utf8_lossy(&edited);
        // The three sub-strings are present, in order.
        let ab = s.find("(AB)").expect("first slice shown");
        let cd = s.find("(CD)").expect("middle slice shown");
        let e = s.find("(E)").expect("last slice shown");
        assert!(ab < cd && cd < e, "slices keep their reading order");
        // A fill colour op was injected for the first span, a Tf for the second.
        assert!(s.contains("rg"), "colour op for span 1");
        assert!(
            count(&edited, b"Tf") >= 2,
            "a Tf is emitted for the resized span"
        );
        // Styled spans are wrapped; the original single Tj is gone.
        assert!(
            count(&edited, b"q") >= 2 && count(&edited, b"Q") >= 2,
            "styled spans wrapped"
        );
        // No text was lost: concatenated shown text still reads ABCDE.
        let runs = extract_text_runs(&edited).unwrap();
        let joined: String = runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(joined, "ABCDE", "all glyphs preserved across the split");
    }

    #[test]
    fn set_text_run_style_clamps_out_of_range_spans() {
        // A span ending past the run length is clamped; styling still applies to
        // the in-range portion and no panic occurs.
        let content = b"BT /F1 12 Tf (HI) Tj ET";
        let spans = vec![(
            0usize,
            999usize,
            TextStylePatch {
                color: Some([0.0, 0.0, 1.0]),
                ..Default::default()
            },
        )];
        let edited = set_text_run_style(content, 0, &spans, &FontDecoders::new()).unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(
            s.contains("(HI)"),
            "whole run styled, clamped to its length"
        );
        assert!(s.contains("rg"), "colour applied to the clamped span");
    }

    #[test]
    fn set_text_run_style_on_unresolved_index_errors() {
        // No text run at index 1 (only one run) → Err, mirroring the
        // text-run-not-found contract for a non-matching index.
        let content = b"BT /F1 12 Tf (only) Tj ET";
        let result = set_text_run_style(
            content,
            1,
            &[(0, 1, TextStylePatch::default())],
            &FontDecoders::new(),
        );
        assert!(result.is_err(), "an index with no run must fail");
    }

    #[test]
    fn set_text_run_style_emits_underline_rule() {
        // An underline span draws a filled rule (re … f) appended after the text,
        // in addition to showing the (unwrapped, style-free) slice.
        let content = b"BT /F1 12 Tf 1 0 0 1 72 700 Tm (WORD) Tj ET";
        let spans = vec![(
            0usize,
            4usize,
            TextStylePatch {
                underline: Some(true),
                ..Default::default()
            },
        )];
        let edited = set_text_run_style(content, 0, &spans, &FontDecoders::new()).unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(s.contains("(WORD)"), "text still shown");
        assert!(
            count(&edited, b"re") >= 1 && count(&edited, b"f") >= 1,
            "an underline rule is drawn"
        );
    }

    #[test]
    fn set_text_run_style_faux_bold_uses_render_mode_two() {
        // Bold with no variant font → faux-bold via `2 Tr` (fill+stroke).
        let content = b"BT /F1 12 Tf (B) Tj ET";
        let spans = vec![(
            0usize,
            1usize,
            TextStylePatch {
                bold: Some(true),
                ..Default::default()
            },
        )];
        let edited = set_text_run_style(content, 0, &spans, &FontDecoders::new()).unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(s.contains("2 Tr"), "faux-bold sets text render mode 2");
        assert!(s.contains("(B)"), "the glyph is still shown");
    }

    #[test]
    fn set_text_run_style_empty_spans_is_noop() {
        let content = b"BT /F1 12 Tf (X) Tj ET";
        let edited = set_text_run_style(content, 0, &[], &FontDecoders::new()).unwrap();
        assert_eq!(
            edited,
            content.to_vec(),
            "no spans leaves content byte-for-byte"
        );
    }

    #[test]
    fn set_element_opacity_wraps_in_q_gs_q() {
        // An image element gets `q /<gs> gs … Do … Q`; the Do op is preserved and
        // the element still resolves after the edit.
        let content = b"q /Im0 Do Q BT (hi) Tj ET";
        let img_index = extract_elements(content)
            .unwrap()
            .into_iter()
            .position(|e| e.kind == ElementKind::Image)
            .unwrap();
        let edited = set_element_opacity(content, img_index, b"GpGs0").unwrap();
        let s = String::from_utf8_lossy(&edited);
        assert!(s.contains("/GpGs0 gs"), "gs op injected");
        assert!(s.contains("Do"), "the image draw is preserved");
        // The image element still exists when re-extracted.
        let imgs = extract_elements(&edited)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ElementKind::Image)
            .count();
        assert_eq!(imgs, 1, "still one image after opacity wrap");
    }

    #[test]
    fn set_element_opacity_invalid_index_errors() {
        let content = b"10 10 100 50 re f";
        assert!(set_element_opacity(content, 99, b"GpGs0").is_err());
    }

    #[test]
    fn reorder_element_to_front_moves_range_to_end() {
        // Two shapes then a text run. Bring the FIRST shape to front: its `re`
        // must now appear after the text's `Tj` in the stream, wrapped in q/Q,
        // and re-extraction still yields the same kinds of elements.
        let content = b"10 10 20 20 re f 50 50 20 20 re f BT (T) Tj ET";
        let edited = reorder_element(content, 0, true).unwrap();
        let s = String::from_utf8_lossy(&edited);
        // The first shape's geometry now trails the text show.
        let tj_at = s.find("(T) Tj").unwrap();
        let first_re_at = s.find("10 10 20 20 re").unwrap();
        assert!(
            first_re_at > tj_at,
            "brought-to-front shape now painted last"
        );
        assert!(
            count(&edited, b"q") >= 1 && count(&edited, b"Q") >= 1,
            "re-wrapped"
        );
        // Stream still parses and the element set is unchanged in composition.
        let els = extract_elements(&edited).unwrap();
        assert_eq!(
            els.iter().filter(|e| e.kind == ElementKind::Path).count(),
            2,
            "still two shapes"
        );
        assert_eq!(
            els.iter().filter(|e| e.kind == ElementKind::Text).count(),
            1,
            "still one text run"
        );
    }

    #[test]
    fn reorder_element_to_back_moves_range_to_start() {
        // Bring the text run (last element) to the back: its `Tj` must precede the
        // first shape's `re`.
        let content = b"10 10 20 20 re f 50 50 20 20 re f BT (T) Tj ET";
        let text_index = extract_elements(content)
            .unwrap()
            .into_iter()
            .position(|e| e.kind == ElementKind::Text)
            .unwrap();
        let edited = reorder_element(content, text_index, false).unwrap();
        let s = String::from_utf8_lossy(&edited);
        let tj_at = s.find("(T) Tj").unwrap();
        let first_re_at = s.find("10 10 20 20 re").unwrap();
        assert!(tj_at < first_re_at, "sent-to-back text now painted first");
        // The text run is still resolvable and reads the same.
        let runs = extract_text_runs(&edited).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "T");
    }

    #[test]
    fn reorder_element_invalid_index_errors() {
        let content = b"10 10 100 50 re f";
        assert!(reorder_element(content, 7, true).is_err());
    }

    #[test]
    fn reorder_element_to_front_preserves_fill_colour() {
        // A red shape whose fill is set by a PRECEDING `rg` (outside its op range).
        // After bringing it to the front it must STILL report the red fill — the
        // captured `rg` is re-emitted inside the new `q … Q` wrap.
        let content = b"1 0 0 rg 10 10 20 20 re f 0 0 1 rg 50 50 20 20 re f";
        let no_color = crate::content::vector::ExtGStateParams::new();
        // Sanity: before the move the first path is red.
        let before = vector::vector_paths_from_ops(
            &parse_content(content).unwrap(),
            &no_color,
            &vector::NoNamedColors,
        );
        assert_eq!(
            before[0].fill,
            Some([1.0, 0.0, 0.0]),
            "first path starts red"
        );

        let edited = reorder_element(content, 0, true).unwrap();
        let paths = vector::vector_paths_from_ops(
            &parse_content(&edited).unwrap(),
            &no_color,
            &vector::NoNamedColors,
        );
        assert_eq!(paths.len(), 2, "still two painted paths");
        // The moved (red) shape is now painted last → last in the path list.
        assert_eq!(
            paths.last().unwrap().fill,
            Some([1.0, 0.0, 0.0]),
            "reordered shape keeps its red fill (not black)"
        );
        // The other (blue) shape is undisturbed.
        assert_eq!(
            paths[0].fill,
            Some([0.0, 0.0, 1.0]),
            "neighbour shape's blue fill is not corrupted"
        );
    }

    #[test]
    fn reorder_element_to_back_preserves_stroke_colour_width_and_dash() {
        // A stroked line whose stroke colour, width and dash are set by PRECEDING
        // ops. Send it to the back: it must keep blue / width 3 / dash [4,2].
        let content = b"0 0 1 RG 3 w [4 2] 0 d 10 10 m 110 10 l S 1 0 0 RG 0 80 m 100 80 l S";
        let no_color = crate::content::vector::ExtGStateParams::new();

        // Path index 1 is the dashed blue line (declared first → drawn first).
        let before = vector::vector_paths_from_ops(
            &parse_content(content).unwrap(),
            &no_color,
            &vector::NoNamedColors,
        );
        assert_eq!(
            before[0].stroke,
            Some([0.0, 0.0, 1.0]),
            "first line starts blue"
        );

        let line_index = extract_elements(content)
            .unwrap()
            .into_iter()
            .position(|e| e.kind == ElementKind::Path)
            .unwrap();
        let edited = reorder_element(content, line_index, false).unwrap();
        let paths = vector::vector_paths_from_ops(
            &parse_content(&edited).unwrap(),
            &no_color,
            &vector::NoNamedColors,
        );
        assert_eq!(paths.len(), 2, "still two painted paths");
        // Sent to back → painted first → first in the path list.
        let moved = &paths[0];
        assert_eq!(moved.stroke, Some([0.0, 0.0, 1.0]), "stroke stays blue");
        assert!(
            (moved.stroke_width - 3.0).abs() < 1e-9,
            "stroke width preserved"
        );
        assert_eq!(moved.dash, vec![4.0, 2.0], "dash preserved");
        // The red neighbour keeps its own stroke colour (not leaked to blue).
        assert_eq!(
            paths[1].stroke,
            Some([1.0, 0.0, 0.0]),
            "neighbour stays red"
        );
    }

    #[test]
    fn reorder_element_does_not_corrupt_second_element_state() {
        // Two red shapes, each relying on a single leading `rg`. Reordering the
        // first must not alter the appearance of the second.
        let content = b"1 0 0 rg 10 10 20 20 re f 50 50 20 20 re f";
        let no_color = crate::content::vector::ExtGStateParams::new();
        let edited = reorder_element(content, 0, true).unwrap();
        let paths = vector::vector_paths_from_ops(
            &parse_content(&edited).unwrap(),
            &no_color,
            &vector::NoNamedColors,
        );
        assert_eq!(paths.len(), 2);
        // Both shapes must still be red.
        for p in &paths {
            assert_eq!(p.fill, Some([1.0, 0.0, 0.0]), "both shapes stay red");
        }
    }

    #[test]
    fn reorder_element_text_preserves_font_and_fill_colour() {
        // A green text run whose font and colour are set by PRECEDING ops. Sending
        // it to the back must keep the green fill colour on the run.
        let content = b"0 1 0 rg BT /F1 12 Tf 0 0 Td (T) Tj ET 10 10 20 20 re f";
        let text_index = extract_elements(content)
            .unwrap()
            .into_iter()
            .position(|e| e.kind == ElementKind::Text)
            .unwrap();
        let edited = reorder_element(content, text_index, false).unwrap();
        let s = String::from_utf8_lossy(&edited);
        // The captured fill colour and font are re-emitted before the moved run.
        assert!(
            s.contains("0 1 0 rg"),
            "fill colour re-emitted for the text"
        );
        assert!(s.contains("/F1 12 Tf"), "font re-emitted for the text");
        // The element's colour, as read back, is green.
        let text = extract_elements(&edited)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        assert_eq!(
            text.color,
            Some([0.0, 1.0, 0.0]),
            "text keeps its green fill"
        );
        assert_eq!(text.font.as_deref(), Some("F1"), "text keeps its font");
    }

    #[test]
    fn reorder_element_skips_state_popped_before_boundary() {
        // A `rg` inside a `q … Q` that closes BEFORE the element must NOT be
        // captured (it is out of scope at the element's first op). The element
        // relies on no preceding colour → default black, no stray `rg` injected.
        let content = b"q 1 0 0 rg 0 0 5 5 re f Q 10 10 20 20 re f";
        let no_color = crate::content::vector::ExtGStateParams::new();
        // Element index 1 is the second (black) rectangle.
        let edited = reorder_element(content, 1, true).unwrap();
        let s = String::from_utf8_lossy(&edited);
        // Exactly one `rg` (the original scoped one) — none injected for the move.
        assert_eq!(
            count(&edited, b"rg"),
            1,
            "popped fill colour is not re-captured"
        );
        let paths = vector::vector_paths_from_ops(
            &parse_content(&edited).unwrap(),
            &no_color,
            &vector::NoNamedColors,
        );
        // The moved shape (last painted) is default black.
        assert_eq!(
            paths.last().unwrap().fill,
            Some([0.0, 0.0, 0.0]),
            "stays black"
        );
        let _ = s;
    }

    /// A text run filled through a NAMED colour space (`cs` + `scn`, e.g. a
    /// `/Separation`) carries the resolver's RGB, not the device fallback (black).
    /// Regression for `textElements()` returning `[0,0,0]` on coloured text that
    /// the rasterizer paints correctly: the extractor ignored `cs`/`sc`/`scn` and
    /// fell back to the last device colour.
    #[test]
    fn text_fill_via_named_separation_space_resolves_non_black() {
        // A resolver that maps the page's `/Cs1` Separation tint to a blue.
        struct Sep;
        impl vector::NamedColorResolver for Sep {
            fn resolve(&self, name: &[u8], comps: &[f64]) -> Option<[f64; 3]> {
                if name == b"Cs1" && comps.len() == 1 {
                    // Full tint → deep blue (mimics a Separation tint transform).
                    let t = comps[0];
                    Some([0.1 * t, 0.1 * t, 0.4 * t])
                } else {
                    None
                }
            }
        }
        // `/Cs1 cs 1 scn` selects the Separation space and sets full tint, then
        // shows text. Without the fix the run reports black (no `rg`/`g`/`k`).
        let content = b"/Cs1 cs 1 scn BT /F1 12 Tf 100 700 Td (Blue) Tj ET";
        let els = extract_elements_resolved_with_colors(
            content,
            &FontDecoders::new(),
            &FontStyles::new(),
            &BTreeMap::<String, f64>::new(),
            &BTreeMap::<String, String>::new(),
            &Sep,
            &|_| None,
        )
        .unwrap();
        let text = els
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .expect("a text element");
        let c = text.color.expect("a resolved fill colour");
        assert_ne!(
            c,
            [0.0, 0.0, 0.0],
            "named-space text must not fall back to black"
        );
        assert!(
            (c[2] - 0.4).abs() < 1e-9 && c[0] < 0.2 && c[1] < 0.2,
            "resolved Separation tint → deep blue, got {c:?}"
        );
    }

    /// Device fill operators (`rg`/`g`/`k`) keep driving text colour unchanged —
    /// the named-space handling must not regress the common device path.
    #[test]
    fn text_fill_via_device_rg_is_unchanged() {
        let content = b"0 0 1 rg BT /F1 12 Tf 100 700 Td (Blue) Tj ET";
        let text = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        assert_eq!(
            text.color,
            Some([0.0, 0.0, 1.0]),
            "device rg keeps its blue"
        );
    }

    /// A justified/positioned run — one `TJ` with a large internal position jump —
    /// splits into positioned [`TextSegment`]s the host tiles 1:1, while a plain run
    /// stays whole. This is the footer "texte emmêlé" fix: the run's collapsed
    /// literal-space label cannot reproduce the jump, the segments can.
    #[test]
    fn tj_position_jump_splits_run_into_positioned_segments() {
        // "AB", a +5em rightward gap (TJ -5000 at 10pt ⇒ +50pt), then "CD".
        let content = b"BT /F1 10 Tf 100 700 Td [(AB) -5000 (CD)] TJ ET";
        let run = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        assert_eq!(run.segments.len(), 2, "run split at the large TJ jump");
        assert_eq!(run.segments[0].text, "AB");
        assert_eq!(run.segments[1].text, "CD");
        // The second fragment starts well right of where the first ends — the gap a
        // single overlay box would have collapsed into a literal space.
        let ab_end = run.segments[0].bounds.x + run.segments[0].bounds.width;
        assert!(
            run.segments[1].bounds.x - ab_end > 40.0,
            "big gap before CD (start {} vs AB end {})",
            run.segments[1].bounds.x,
            ab_end,
        );
        // First fragment anchors at the run's start x.
        assert!((run.segments[0].bounds.x - 100.0).abs() < 1.0);
    }

    /// A plain run (no large internal jump) yields NO segments — its single element
    /// already positions it, so the common path stays byte-identical.
    #[test]
    fn plain_run_has_no_segments() {
        let content = b"BT /F1 10 Tf 100 700 Td (Hello world) Tj ET";
        let run = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        assert!(run.segments.is_empty(), "no split for a plain run");
    }

    /// A *positioned* run (a `TJ` with a real position jump) that also spaces WORDS
    /// via literal spaces inside a fragment splits at EVERY word boundary — not only
    /// at the jump. A single long fragment renders its glyphs at the browser's
    /// natural advance in the overlay, so a space-justified line drifts and collides
    /// with interleaved runs; per-word fragments tile at their exact rasterizer pen x.
    #[test]
    fn positioned_run_splits_at_word_boundaries() {
        // "one two", a +50pt jump (TJ -5000 at 10pt), then "three four".
        let content = b"BT /F1 10 Tf 100 700 Td [(one two) -5000 (three four)] TJ ET";
        let run = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        let texts: Vec<&str> = run.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["one", "two", "three", "four"],
            "positioned run splits at word boundaries, spaces tile as gaps (got {texts:?})",
        );
        // Words tile left→right; the jump is a big gap between "two" and "three".
        let xs: Vec<f64> = run.segments.iter().map(|s| s.bounds.x).collect();
        assert!(
            xs.windows(2).all(|w| w[1] > w[0]),
            "segment x strictly increasing: {xs:?}",
        );
        let two_end = run.segments[1].bounds.x + run.segments[1].bounds.width;
        assert!(
            run.segments[2].bounds.x - two_end > 40.0,
            "big jump gap before 'three' (start {} vs 'two' end {})",
            run.segments[2].bounds.x,
            two_end,
        );
    }

    /// A justification GAP written as a run of spaces is folded into the
    /// inter-segment space, not kept inside the next word's box: the following word
    /// must start at its exact rasterizer pen x (leading spaces rendered at the
    /// browser's natural width would drift the word). Only the FIRST space closes the
    /// preceding word; the extra ones tile as a gap.
    #[test]
    fn positioned_run_folds_wide_gap_into_intersegment_space() {
        // "foo" + a 3-space justification gap + "bar", plus a real jump so the run
        // qualifies as positioned.
        let content = b"BT /F1 10 Tf 100 700 Td [(foo   bar) -5000 (baz)] TJ ET";
        let run = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        let texts: Vec<&str> = run.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["foo", "bar", "baz"],
            "wide gap folded, no leading-space word (got {texts:?})",
        );
        // "bar" begins one space past "foo "'s end PLUS the two folded gap spaces —
        // i.e. clearly right of where "foo " ends (the gap is real, not zero).
        let foo_end = run.segments[0].bounds.x + run.segments[0].bounds.width;
        assert!(
            run.segments[1].bounds.x - foo_end > 0.0,
            "bar starts right of foo's box (gap folded): bar.x {} vs foo end {}",
            run.segments[1].bounds.x,
            foo_end,
        );
    }

    /// A positioned run with a wide LEADING justification gap and a SINGLE word still
    /// emits its one fragment: the run's own bounds.x is the pen BEFORE the gap, so a
    /// lone word (a footer's " financière") would drift left if rendered from the run
    /// box. The fragment carries the gap-folded start, tiling at the word's true pen x.
    #[test]
    fn positioned_single_word_after_wide_gap_emits_one_fragment() {
        // `6 Tw` widens the leading space into a justification gap, then one word.
        let content = b"BT /F1 10 Tf 100 700 Td 6 Tw ( word) Tj ET";
        let run = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        assert_eq!(run.segments.len(), 1, "one word ⇒ one positioned fragment");
        assert_eq!(run.segments[0].text, "word");
        // The word starts well right of the run's own left edge (wide gap folded in).
        let run_x = run.bounds.unwrap().x;
        assert!(
            run.segments[0].bounds.x - run_x > 5.0,
            "word x {} folded past run start {}",
            run.segments[0].bounds.x,
            run_x,
        );
    }

    /// An unresolvable named space falls back to `scn` arity inference (here a
    /// 3-component value → RGB), so even without a document resolver the text gets
    /// a sensible colour rather than black.
    #[test]
    fn text_fill_named_space_unresolved_falls_back_to_arity() {
        // `NoNamedColors` resolves nothing → 3 components inferred as RGB.
        let content = b"/Cs0 cs 0 0.5 1 scn BT /F1 12 Tf 0 0 Td (x) Tj ET";
        let text = extract_elements(content)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        assert_eq!(
            text.color,
            Some([0.0, 0.5, 1.0]),
            "3-comp scn → RGB by arity"
        );
    }

    // ── vertical writing mode (WMode 1 / Identity-V) layout — issue #49 ─────────

    use crate::font::cmap::{Cmap, CodeWidths, VMetric, VerticalMetrics};

    /// A composite (2-byte) Type0 decoder in a given writing mode, with a uniform
    /// horizontal width `w0` (so the `/DW2` position vector `vx = w0/2` is known)
    /// and optional `/W2` overrides.
    fn vmode_decoder(vertical: bool, w0: f64, vmetrics: Option<VerticalMetrics>) -> TextDecoder {
        let code_to_cid = if vertical {
            // Identity-V: a vertical identity CMap (code == CID, wmode 1).
            Cmap::predefined(b"Identity-V")
        } else {
            // Identity-H is the horizontal no-op (None ⇒ raw-code path).
            None
        };
        let widths = CodeWidths::new(std::collections::BTreeMap::new(), w0);
        TextDecoder {
            two_byte: true,
            to_unicode: None,
            widths: Some(widths),
            cid_to_unicode: None,
            code_to_cid,
            cid_to_gid: None,
            simple_encoding: None,
            vmetrics,
        }
    }

    /// One vertical run of two CIDs lays glyphs out top-to-bottom: each glyph's
    /// box descends by the `/DW2` default vertical displacement (−1000 ‰ · size),
    /// and the column is centred on the baseline by the position vector `vx = w0/2`.
    #[test]
    fn vertical_run_descends_in_y_with_centring_offset() {
        // Two 2-byte glyphs (CIDs 1 then 2), Identity-V, no `/W2` (DW2 defaults).
        // Font size 10, w0 = 1000 ‰ ⇒ vx = 500 ‰ = 5 pt; w1y = −1000 ‰ = −10 pt.
        let mut fonts = FontDecoders::new();
        fonts.insert(b"F1".to_vec(), vmode_decoder(true, 1000.0, None));
        // Pen starts at (100, 700). Two glyphs in one Tj.
        let content = b"BT /F1 10 Tf 100 700 Td <00010002> Tj ET";
        let els = extract_elements_with(content, &fonts, &BTreeMap::new()).unwrap();
        let texts: Vec<_> = els.iter().filter(|e| e.kind == ElementKind::Text).collect();
        assert_eq!(texts.len(), 1, "one run element");
        let b = texts[0].bounds.expect("vertical run has bounds");
        // The column is centred on x=100 by vx=5 pt: spans [95, 105].
        assert!((b.x - 95.0).abs() < 1e-6, "left edge centred: {}", b.x);
        assert!((b.width - 10.0).abs() < 1e-6, "column width: {}", b.width);
        // Two glyphs at −10 pt each ⇒ the box reaches from the first glyph's top
        // (vy = 880 ‰ = 8.8 pt above the pen) down past the second glyph.
        let top = b.y + b.height;
        assert!(top <= 709.0, "top near pen+vy: {top}");
        assert!(b.y < 700.0, "box descends below the pen: {}", b.y);
        // The whole column spans at least the two-glyph downward advance (20 pt).
        assert!(b.height >= 20.0, "height covers both glyphs: {}", b.height);
    }

    /// Consecutive vertical runs stack downward: the second run's baseline sits
    /// one glyph-advance below the first (descending Y), proving the pen advances
    /// along −y by the vertical displacement (≈ −DW2 w1y · size/1000).
    #[test]
    fn vertical_consecutive_runs_advance_downward() {
        let mut fonts = FontDecoders::new();
        fonts.insert(b"F1".to_vec(), vmode_decoder(true, 1000.0, None));
        // Two separate single-glyph Tj on the same line (no Td between them): the
        // pen carries from the first to the second within the BT block.
        let content = b"BT /F1 10 Tf 100 700 Td <0001> Tj <0002> Tj ET";
        let els = extract_elements_with(content, &fonts, &BTreeMap::new()).unwrap();
        let ys: Vec<f64> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .map(|e| e.bounds.unwrap().y)
            .collect();
        assert_eq!(ys.len(), 2, "two run elements");
        // Second run is one full glyph-advance (10 pt) lower than the first.
        assert!(ys[1] < ys[0], "second run descends: {} < {}", ys[1], ys[0]);
        assert!(
            ((ys[0] - ys[1]) - 10.0).abs() < 1e-6,
            "advance = -w1y·size/1000 = 10 pt, got {}",
            ys[0] - ys[1]
        );
    }

    /// A `/W2` entry overrides the per-CID vertical displacement and position
    /// vector. The override's `vx` re-centres the glyph column; the override's
    /// `w1y` changes the downward step so the next glyph sits lower than the DW2
    /// default would place it (descending Y from a custom advance). CID 2 (no
    /// `/W2`) reverts to the DW2 default centring.
    #[test]
    fn vertical_w2_entry_overrides_per_cid() {
        let mut map = std::collections::BTreeMap::new();
        // CID 1 → w1y = −1200 ‰ (12 pt step at size 10), vx = 300 ‰, vy = 880 ‰
        // (same vy as DW2 so the two box tops differ only by the pen advance).
        map.insert(
            1u32,
            VMetric {
                w1y: -1200.0,
                vx: 300.0,
                vy: 880.0,
            },
        );
        let vmetrics = VerticalMetrics::new(None, map);
        let mut fonts = FontDecoders::new();
        fonts.insert(b"F1".to_vec(), vmode_decoder(true, 1000.0, Some(vmetrics)));
        // CID 1 (overridden) then CID 2 (DW2 default).
        let content = b"BT /F1 10 Tf 100 700 Td <0001> Tj <0002> Tj ET";
        let els = extract_elements_with(content, &fonts, &BTreeMap::new()).unwrap();
        let texts: Vec<_> = els.iter().filter(|e| e.kind == ElementKind::Text).collect();
        assert_eq!(texts.len(), 2);
        // First glyph centred at vx = 3 pt ⇒ left edge 100 − 3 = 97.
        let b0 = texts[0].bounds.unwrap();
        assert!((b0.x - 97.0).abs() < 1e-6, "W2 vx centring: {}", b0.x);
        // Second glyph reverts to the DW2 default centring (vx = w0/2 = 5 pt).
        let b1 = texts[1].bounds.unwrap();
        assert!((b1.x - 95.0).abs() < 1e-6, "DW2 centring CID 2: {}", b1.x);
        // Pen advanced by the W2 step (12 pt). With both glyphs sharing vy = 880‰,
        // each box top sits `vy` above its pen, so the box tops differ by exactly
        // the pen advance: top0 − top1 = 12 pt (descending Y from the W2 override,
        // vs the 10 pt the DW2 default would give).
        let (top0, top1) = (b0.y + b0.height, b1.y + b1.height);
        assert!(
            ((top0 - top1) - 12.0).abs() < 1e-6,
            "W2 advance = 12 pt (descending), got {}",
            top0 - top1
        );
    }

    /// A horizontal (`Identity-H`) run is byte-identical to the pre-feature layout:
    /// the same content with a horizontal decoder lays out rightward, bounds and
    /// all. This guards the unchanged path.
    #[test]
    fn horizontal_run_byte_identical_to_baseline() {
        let mut fonts = FontDecoders::new();
        fonts.insert(b"F1".to_vec(), vmode_decoder(false, 1000.0, None));
        let content = b"BT /F1 10 Tf 100 700 Td <00010002> Tj ET";
        let els = extract_elements_with(content, &fonts, &BTreeMap::new()).unwrap();
        let texts: Vec<_> = els.iter().filter(|e| e.kind == ElementKind::Text).collect();
        assert_eq!(texts.len(), 1);
        let b = texts[0].bounds.unwrap();
        // Horizontal: the baseline stays at y = 700, the box starts at the pen x
        // and extends rightward by the two-glyph width (2 × 10 pt). No centring
        // offset, no descent.
        assert!((b.x - 100.0).abs() < 1e-6, "starts at pen x: {}", b.x);
        assert!((b.width - 20.0).abs() < 1e-6, "width: {}", b.width);
        // Baseline at the pen y; the ascender/descender box straddles it.
        let straddles = b.y < 700.0 && b.y + b.height > 700.0;
        assert!(straddles, "box straddles baseline y=700");
        // The element's rotation is 0 and its font size is the text size.
        assert_eq!(texts[0].rotation_deg, Some(0.0));
        assert_eq!(texts[0].font_size, Some(10.0));
    }

    /// Decompose `[a, b, c, d]` into `(scale_x, scale_y, skew_x_deg, rotation_deg)`
    /// through the production [`decompose_affine`].
    fn decompose_ctm(m: [f64; 6]) -> (f64, f64, f64, f64) {
        let p = decompose_affine(&Matrix(m));
        (p.scale_x, p.scale_y, p.skew_x_deg, p.rotation_deg)
    }

    /// Rebuild `[a, b, c, d]` from the parts with the documented composition
    /// `R(rotation) · Scale(sx, sy) · SkewX(skew_x)` (Fabric.js `composeMatrix`).
    fn recompose(p: AffineParts) -> [f64; 4] {
        let (sin, cos) = p.rotation_deg.to_radians().sin_cos();
        let t = p.skew_x_deg.to_radians().tan();
        // Scale · SkewX = [[sx, sx·t], [0, sy]] (column-vector form).
        let (m00, m01, m11) = (p.scale_x, p.scale_x * t, p.scale_y);
        // R · that, returned in PDF order [a, b, c, d] (columns (a,b), (c,d)).
        [
            cos * m00,
            sin * m00,
            cos * m01 - sin * m11,
            sin * m01 + cos * m11,
        ]
    }

    #[test]
    fn ctm_decomposition_round_trips_every_matrix_kind() {
        let cases: [[f64; 4]; 7] = [
            [1.0, 0.0, 0.0, 1.0],        // identity
            [2.0, 0.0, 0.0, 3.0],        // anamorphic scale
            [1.5, 0.0, 0.3, 1.0],        // obliqued text (Tm)
            [0.0, 1.0, -1.0, 0.0],       // 90° rotation
            [1.0, 0.0, 0.0, -1.0],       // vertical mirror
            [0.866, 0.5, -0.326, 1.024], // rotation + skew
            [-12.0, 3.0, 4.0, 7.5],      // arbitrary
        ];
        for m in cases {
            let p = decompose_affine(&Matrix([m[0], m[1], m[2], m[3], 0.0, 0.0]));
            let back = recompose(p);
            for k in 0..4 {
                assert!((back[k] - m[k]).abs() < 1e-9, "{m:?} → {p:?} → {back:?}");
            }
        }
    }

    #[test]
    fn ctm_decomposition_identity() {
        let (sx, sy, kx, rot) = decompose_ctm([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert!((sx - 1.0).abs() < 1e-9, "sx={}", sx);
        assert!((sy - 1.0).abs() < 1e-9, "sy={}", sy);
        assert!(kx.abs() < 1e-9, "skew_x={}", kx);
        assert_eq!(rot, 0.0);
    }

    #[test]
    fn ctm_decomposition_uniform_scale() {
        let (sx, sy, kx, rot) = decompose_ctm([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
        assert!((sx - 2.0).abs() < 1e-9, "sx={}", sx);
        assert!((sy - 2.0).abs() < 1e-9, "sy={}", sy);
        assert!(kx.abs() < 1e-9, "skew_x={}", kx);
        assert_eq!(rot, 0.0);
    }

    #[test]
    fn ctm_decomposition_horizontal_skew() {
        // Pure horizontal skew of 17°: [1, 0, tan(17°), 1] — the y-axis leans
        // right by 17°, nothing else changes: a positive 17° skew and unit scale.
        let tan17 = 17.0_f64.to_radians().tan();
        let (sx, sy, kx, rot) = decompose_ctm([1.0, 0.0, tan17, 1.0, 0.0, 0.0]);
        assert!((sx - 1.0).abs() < 1e-9, "sx={}", sx);
        assert!((sy - 1.0).abs() < 1e-9, "sy={}", sy);
        assert!((kx - 17.0).abs() < 1e-9, "skew_x={}", kx);
        assert_eq!(rot, 0.0);
    }

    #[test]
    fn ctm_decomposition_rotation_90() {
        // 90° rotation [0, 1, -1, 0]: unit scale, no skew — the previous
        // decomposition reported a meaningless −180° y-skew here.
        let (sx, sy, kx, rot) = decompose_ctm([0.0, 1.0, -1.0, 0.0, 0.0, 0.0]);
        assert!((sx - 1.0).abs() < 1e-9, "sx={}", sx);
        assert!((sy - 1.0).abs() < 1e-9, "sy={}", sy);
        assert!(kx.abs() < 1e-9, "skew_x={}", kx);
        assert!((rot - 90.0).abs() < 1e-9, "rotation={}", rot);
    }

    #[test]
    fn ctm_decomposition_mirror_yields_negative_scale_y() {
        let (sx, sy, kx, rot) = decompose_ctm([1.0, 0.0, 0.0, -1.0, 0.0, 0.0]);
        assert!(
            (sx - 1.0).abs() < 1e-9 && (sy + 1.0).abs() < 1e-9,
            "{sx} {sy}"
        );
        assert!(kx.abs() < 1e-9 && rot == 0.0, "{kx} {rot}");
    }

    #[test]
    fn ctm_decomposition_rotation_plus_skew() {
        // R(30°) · SkewX(10°): col1 = R.col1, col2 = R.col2 + tan(10°)·R.col1.
        // The decomposition recovers exactly the injected rotation and skew.
        let r30 = 30.0_f64.to_radians();
        let t10 = 10.0_f64.to_radians().tan();
        let a = r30.cos();
        let b = r30.sin();
        let c = -r30.sin() + t10 * r30.cos();
        let d = r30.cos() + t10 * r30.sin();
        let (sx, sy, kx, rot) = decompose_ctm([a, b, c, d, 0.0, 0.0]);
        assert!((sx - 1.0).abs() < 1e-9, "sx={}", sx);
        assert!((sy - 1.0).abs() < 1e-9, "sy={}", sy);
        assert!((kx - 10.0).abs() < 1e-9, "skew_x={}", kx);
        assert!((rot - 30.0).abs() < 1e-9, "rotation={}", rot);
    }

    // ── RTL bracket mirroring ────────────────────────────────────────────────

    #[test]
    fn mirror_brackets_swaps_ascii_pairs() {
        // Each character is individually substituted: ( → ), ) → (, etc.
        assert_eq!(super::mirror_brackets("()[]{}"), ")(][}{");
    }

    #[test]
    fn mirror_brackets_preserves_non_mirrored_chars() {
        assert_eq!(super::mirror_brackets("abc 123"), "abc 123");
    }

    #[test]
    fn mirror_brackets_handles_hebrew_with_parens() {
        // Visual-order Hebrew "(הכנסה)" — simulate what reorder_visual_rtl does:
        // reverse then mirror.
        // Visual chars: '(' 'ה' 'כ' 'נ' 'ס' 'ה' ')'
        // Reversed: ')' 'ה' 'ס' 'נ' 'כ' 'ה' '(' = ")הסנכה("
        // Mirrored: '(' 'ה' 'ס' 'נ' 'כ' 'ה' ')' = "(הסנכה)"
        let visual = "(הכנסה)";
        let reversed: String = visual.chars().rev().collect();
        let mirrored = super::mirror_brackets(&reversed);
        assert_eq!(mirrored, "(הסנכה)");
    }

    #[test]
    fn mirror_brackets_handles_nested_brackets() {
        // "([{}])" reversed char-by-char: ) ] } { [ ( = ")]}{[("
        // Char-by-char mirror: ) → (, ] → [, } → {, { → }, [ → ], ( → )
        // Result: "([{)}]" — wait, let's be precise:
        //   ')' → '('
        //   ']' → '['
        //   '}' → '{'
        //   '{' → '}'
        //   '[' → ']'
        //   '(' → ')'
        // = "([{}])"
        let visual = "([{}])";
        let reversed: String = visual.chars().rev().collect();
        assert_eq!(reversed, ")]}{[(");
        let mirrored = super::mirror_brackets(&reversed);
        assert_eq!(mirrored, "([{}])");
    }

    #[test]
    fn mirror_brackets_handles_cjk_angle_brackets() {
        // 〈 〉 (U+3008, U+3009)
        let s = "\u{3008}\u{3009}";
        assert_eq!(super::mirror_brackets(s), "\u{3009}\u{3008}");
    }

    #[test]
    fn mirror_brackets_handles_fullwidth_parens() {
        // ＦＵＬＬＷＩＤＴＨ （ ） U+FF08, U+FF09
        let s = "\u{FF08}\u{FF09}";
        assert_eq!(super::mirror_brackets(s), "\u{FF09}\u{FF08}");
    }

    #[test]
    fn reorder_visual_rtl_mirrors_brackets_in_hebrew_with_final_form() {
        // Use a Hebrew word with a final form NOT at word-end to force the
        // visual heuristic to trigger reversal + mirroring.
        // "ם" (final mem) in non-final position signals visual order.
        // Visual: "(םלה)" — final mem inside word → hebrew_run_is_visual = true
        // Chars: '(' 'ם' 'ל' 'ה' ')'
        // Reversed: ')' 'ה' 'ל' 'ם' '(' = ")הלם("
        // Mirrored: '(' 'ה' 'ל' 'ם' ')' = "(הלם)"
        let visual = "(םלה)";
        let result = super::reorder_visual_rtl(visual);
        assert!(result.is_some(), "Hebrew run with misplaced final should be reordered");
        let logical = result.unwrap();
        assert!(logical.starts_with('('), "should start with open paren: {logical}");
        assert!(logical.ends_with(')'), "should end with close paren: {logical}");
    }

    #[test]
    fn reorder_visual_rtl_no_reorder_for_ltr_leaves_brackets_untouched() {
        // Pure LTR text should not be touched at all.
        let ltr = "(hello)";
        assert_eq!(super::reorder_visual_rtl(ltr), None);
    }

    /// `Q` must restore the clip stack to the depth saved by its matching `q`:
    /// EVERY clip (`W`/`W*`) pushed inside the pair is popped, not just one
    /// entry. A surviving clip would intersect later elements' bounds with a
    /// stale region (here collapsing Y to zero area outside the old clip).
    #[test]
    fn q_restores_all_clips_pushed_since_matching_save() {
        let content = b"q 0 0 100 100 re W n q 0 0 50 50 re W n \
                        BT /F1 10 Tf 10 10 Td (X) Tj ET Q Q \
                        BT /F1 10 Tf 500 700 Td (Y) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2, "X and Y only, no ghost shapes");
        // X is painted inside both clips → the tightest intersection (50×50).
        assert_eq!(texts[0].clip_bounds, Some([0.0, 0.0, 50.0, 50.0]));
        // After the two Q, no clip survives: Y reports None and keeps its
        // natural bounds (a stale 100×100 clip would collapse them to zero).
        let y = texts[1];
        assert_eq!(y.clip_bounds, None, "both clips restored after two Q");
        let b = y.bounds.unwrap();
        assert!((b.x - 500.0).abs() < 1e-6, "natural x, got {}", b.x);
        assert!(b.width > 0.0, "natural width, got {}", b.width);
        assert!(b.height > 0.0, "natural height, got {}", b.height);
    }

    /// Several `W` clips pushed inside a SINGLE `q … Q` are all popped by the
    /// one restore.
    #[test]
    fn q_restores_multiple_clips_from_one_save() {
        let content = b"q 0 0 100 100 re W n 0 0 80 80 re W n \
                        BT /F1 10 Tf 10 10 Td (X) Tj ET Q \
                        BT /F1 10 Tf 500 700 Td (Y) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0].clip_bounds, Some([0.0, 0.0, 80.0, 80.0]));
        assert_eq!(
            texts[1].clip_bounds, None,
            "single Q pops both clips pushed in its q"
        );
    }

    /// Empty `q Q` pairs and an unbalanced trailing `Q` leave the clip stack
    /// consistent (no panic, no phantom clip).
    #[test]
    fn empty_and_unbalanced_q_q_leave_no_clip() {
        let content = b"q Q q 0 0 50 50 re W n Q Q \
                        BT /F1 10 Tf 500 700 Td (Y) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].clip_bounds, None);
    }

    /// Mirror of vector.rs `clip_only_path_is_not_emitted`: `re W n` sets the
    /// clip and ends the path WITHOUT painting — the element list must contain
    /// only the text, no ghost `Path` element (a ghost shifts element indices
    /// and lets the index-based edit APIs destroy the clip construct).
    #[test]
    fn clip_only_path_emits_no_shape_element() {
        let content = b"0 0 200 100 re W n BT /F1 10 Tf 10 10 Td (Hi) Tj ET";
        let els = extract_elements(content).unwrap();
        assert_eq!(els.len(), 1, "only the text element, no clip-only shape");
        assert_eq!(els[0].kind, ElementKind::Text);
        assert_eq!(els[0].label, "Hi");
        assert_eq!(els[0].clip_bounds, Some([0.0, 0.0, 200.0, 100.0]));
    }

    /// `Ts` (text rise) translates the baseline; a positioned `TJ` run's
    /// segments must ride the SAME translation as the element box, otherwise
    /// the host tiles each fragment `rise` points off its glyphs.
    #[test]
    fn text_rise_shifts_positioned_segments_with_the_run() {
        let seg_run = |c: &[u8]| {
            extract_elements(c)
                .unwrap()
                .into_iter()
                .find(|e| e.kind == ElementKind::Text)
                .unwrap()
        };
        let plain = seg_run(b"BT /F1 10 Tf 100 700 Td [(AB) -5000 (CD)] TJ ET");
        let risen = seg_run(b"BT /F1 10 Tf 100 700 Td 3 Ts [(AB) -5000 (CD)] TJ ET");
        assert_eq!(risen.segments.len(), 2, "TJ jump still splits the run");
        for (a, b) in plain.segments.iter().zip(risen.segments.iter()) {
            assert!(
                (b.bounds.y - a.bounds.y - 3.0).abs() < 1e-6,
                "segment rises with the run: {} vs {}",
                b.bounds.y,
                a.bounds.y,
            );
        }
        // The element box rises by the same 3 (no double translation).
        let dy = risen.bounds.unwrap().y - plain.bounds.unwrap().y;
        assert!((dy - 3.0).abs() < 1e-6, "element box rises by Ts: {dy}");
    }

    #[test]
    fn bt_preserves_text_rise_for_editable_positions() {
        let content = b"BT /F1 10 Tf 100 700 Td 3 Ts (A) Tj ET BT 100 710 Td (B) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2);
        let ya = texts[0].bounds.unwrap().y;
        let yb = texts[1].bounds.unwrap().y;
        assert!(
            (yb - ya - 10.0).abs() < 1e-6,
            "B must keep the inherited rise: {ya} vs {yb}"
        );
    }

    // ── q/Q restores the full graphics + text state ─────────────────────────

    /// `Q` restores the fill colour AND the text state (`Tc` here), per ISO
    /// 32000-1 §8.4.1 (text state is part of the graphics state). A run after
    /// the `Q` paints with the colour in effect before the `q` (default black)
    /// and advances without the char spacing injected inside the pair.
    #[test]
    fn q_restores_fill_color_and_char_spacing() {
        let content = b"BT /F1 10 Tf q 5 Tc 1 0 0 rg (A) Tj Q (B) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0].color, Some([1.0, 0.0, 0.0]), "A painted red");
        let b = texts[1];
        assert_eq!(b.color, None, "B back to default black after Q");
        // B's width equals a plain (B) run — no +5 char spacing per glyph.
        let plain_b = extract_elements(b"BT /F1 10 Tf (B) Tj ET")
            .unwrap()
            .into_iter()
            .find(|e| e.kind == ElementKind::Text)
            .unwrap();
        let wb = b.bounds.unwrap().width;
        let wp = plain_b.bounds.unwrap().width;
        assert!(
            (wb - wp).abs() < 1e-6,
            "B advances without the scoped Tc: {wb} vs {wp}"
        );
    }

    /// `Q` restores the current font and font size (set by `Tf`): a run after
    /// the pair is measured and styled with the font selected before the `q`.
    #[test]
    fn q_restores_font_and_font_size() {
        let content = b"BT /F1 10 Tf q /F2 40 Tf (A) Tj Q (B) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2);
        let b = texts[1];
        assert_eq!(b.font.as_deref(), Some("F1"), "font restored by Q");
        assert_eq!(b.font_size, Some(10.0), "font size restored by Q");
    }

    /// `Q` restores text rise (`Ts`): the baseline of a run after the pair is
    /// NOT shifted by the rise set inside it.
    #[test]
    fn q_restores_text_rise() {
        let content = b"BT /F1 10 Tf 100 700 Td (P) Tj q 5 Ts (A) Tj Q (B) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 3);
        let yp = texts[0].bounds.unwrap().y;
        let ya = texts[1].bounds.unwrap().y;
        let yb = texts[2].bounds.unwrap().y;
        assert!((ya - yp - 5.0).abs() < 1e-6, "A risen inside the pair: {ya}");
        assert!((yb - yp).abs() < 1e-6, "B baseline back after Q: {yb} vs {yp}");
    }

    /// `Q` restores the horizontal scale (`Tz`): a run after the pair is not
    /// squeezed by the scale set inside it.
    #[test]
    fn q_restores_h_scale() {
        let content = b"BT /F1 10 Tf q 50 Tz (AAAA) Tj Q (AAAA) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2);
        let w1 = texts[0].bounds.unwrap().width;
        let w2 = texts[1].bounds.unwrap().width;
        assert!(
            (w2 - 2.0 * w1).abs() < 1e-6,
            "restored 100% scale doubles the 50% run: {w2} vs 2×{w1}"
        );
    }

    /// `Q` restores the leading (`TL`): `T*` after the pair steps by the
    /// leading in effect before the `q` (initial 0), not the scoped one.
    #[test]
    fn q_restores_leading() {
        let content = b"BT /F1 10 Tf 100 700 Td q 30 TL Q (A) Tj T* (B) Tj ET";
        let els = extract_elements(content).unwrap();
        let texts: Vec<_> = els
            .iter()
            .filter(|e| e.kind == ElementKind::Text)
            .collect();
        assert_eq!(texts.len(), 2);
        let ya = texts[0].bounds.unwrap().y;
        let yb = texts[1].bounds.unwrap().y;
        assert!(
            (yb - ya).abs() < 1e-6,
            "leading restored to 0: B stays on A's line ({yb} vs {ya})"
        );
    }

    // ── Form XObject clip inheritance ───────────────────────────────────────

    fn clip_test_form_resolver(
        form_content: &'static [u8],
    ) -> impl Fn(&[u8]) -> Option<FormXObject> {
        move |name: &[u8]| {
            if name == b"Fm1" {
                Some(FormXObject {
                    content: form_content.to_vec(),
                    fns: FontDecoders::new(),
                    styles: FontStyles::new(),
                    matrix: Matrix::IDENTITY,
                    bbox: None,
                    ref_id: None,
                })
            } else {
                None
            }
        }
    }

    /// A form XObject drawn inside an active clip inherits it: nested text
    /// outside the parent's clip reports collapsed (zero-area) bounds and the
    /// inherited `clip_bounds`, exactly like top-level content — the rasterizer
    /// clips form content the same way.
    #[test]
    fn form_xobject_inherits_parent_clip() {
        let content = b"q 0 0 100 100 re W n /Fm1 Do Q";
        let els = extract_elements_resolved(
            content,
            &FontDecoders::new(),
            &FontStyles::new(),
            &BTreeMap::new(),
            &clip_test_form_resolver(b"BT /F1 10 Tf 300 300 Td (X) Tj ET"),
        )
        .unwrap();
        let text = els
            .iter()
            .find(|e| e.kind == ElementKind::Text)
            .expect("the nested form text");
        assert!(text.nested, "element comes from inside the form");
        assert_eq!(
            text.clip_bounds,
            Some([0.0, 0.0, 100.0, 100.0]),
            "nested text inherits the parent clip"
        );
        let b = text.bounds.unwrap();
        assert_eq!(
            (b.width, b.height),
            (0.0, 0.0),
            "text at 300,300 is outside the clip → collapsed bounds, got {b:?}"
        );
    }

    /// Control: nested form text INSIDE the parent's clip keeps its natural
    /// bounds — the inherited clip must not over-clip visible content.
    #[test]
    fn form_xobject_clip_keeps_visible_content_intact() {
        let content = b"q 0 0 100 100 re W n /Fm1 Do Q";
        let els = extract_elements_resolved(
            content,
            &FontDecoders::new(),
            &FontStyles::new(),
            &BTreeMap::new(),
            &clip_test_form_resolver(b"BT /F1 10 Tf 50 50 Td (X) Tj ET"),
        )
        .unwrap();
        let text = els
            .iter()
            .find(|e| e.kind == ElementKind::Text)
            .expect("the nested form text");
        assert_eq!(text.clip_bounds, Some([0.0, 0.0, 100.0, 100.0]));
        let b = text.bounds.unwrap();
        assert!((b.x - 50.0).abs() < 1e-6, "natural x kept: {}", b.x);
        assert!(b.width > 0.0 && b.height > 0.0, "visible bounds kept: {b:?}");
    }
}
