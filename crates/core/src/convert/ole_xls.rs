//! From-scratch reader for legacy **Excel 97–2003 `.xls`** workbooks
//! (MS-XLS / BIFF8), with zero third-party dependencies.
//!
//! A `.xls` file is an OLE2 compound file (see [`crate::convert::cfb`]) whose
//! `Workbook` stream (BIFF5 used the name `Book`) is a flat sequence of
//! **records**: a `u16` type, a `u16` byte length, then `length` payload bytes.
//! Records longer than `8224` payload bytes are split, the tail carried in
//! `CONTINUE` (0x003C) records; this reader concatenates them transparently.
//!
//! The output is the *same* editable [`Document`] the modern XLSX importer
//! (`xlsx_to_model`) produces — typed [`SheetCell`]s in a rectangular grid,
//! shared strings, per-cell font styling and number format, merge ranges and
//! per-column widths — not a rasterised page. BIFF chart substreams resolve their
//! `AI` cell ranges into the shared vector chart renderer and an accessible data
//! table; column, bar, line, area, scatter, radar, radar-area (filled),
//! pie and bubble charts render (a bubble is a scatter group whose series
//! carry a size link), and a Bar/Column group whose substream carries a `3D`
//! record renders natively as a 3D bar chart (direction, grouping, gap and
//! overlap from the Bar record; the group shape from the first
//! `Chart3DBarShape` record, `box` by default). Surface groups use the native
//! filled/wireframe mesh path. Combinations, truncated records and bubbles
//! without a single readable size are signalled explicitly with their data
//! preserved, never silently drawn as columns. Pivot caches are not editable objects; their computed result
//! cells are imported like other
//! worksheet values.
//!
//! Every read is length-bounded: a truncated or garbage stream yields whatever
//! parsed so far (or `None` when nothing did), never a panic or an infinite
//! loop.

use crate::convert::style::parse_base_font;
use crate::model::{
    Align, Block, BlockKind, BorderStyle, CellVAlign, CellValue, CharStyle, Document, Margins,
    MergeRange, Page, PageGeometry, Section, Sheet, SheetBlock, SheetCell, SheetRow,
};

// ── BIFF record type codes (the subset this reader understands) ──

const REC_FORMULA: u16 = 0x0006;
const REC_EOF: u16 = 0x000A;
const REC_CONTINUE: u16 = 0x003C;
const REC_FONT: u16 = 0x0031;
const REC_NUMBER: u16 = 0x0203;
const REC_BLANK: u16 = 0x0201;
const REC_LABEL: u16 = 0x0204;
const REC_BOOLERR: u16 = 0x0205;
const REC_STRING: u16 = 0x0207;
const REC_ROW: u16 = 0x0208;
const REC_INDEX: u16 = 0x020B;
const REC_BOF: u16 = 0x0809;
const REC_MSODRAWING_GROUP: u16 = 0x00EB;
const REC_MSODRAWING: u16 = 0x00EC;
const REC_CHART_SERIES: u16 = 0x1003;
const REC_CHART_TEXT: u16 = 0x100D;
const REC_CHART_BAR: u16 = 0x1017;
const REC_CHART_LINE: u16 = 0x1018;
const REC_CHART_PIE: u16 = 0x1019;
const REC_CHART_AREA: u16 = 0x101A;
const REC_CHART_SCATTER: u16 = 0x101B;
const REC_CHART_RADAR: u16 = 0x1036;
const REC_CHART_SURF: u16 = 0x1037;
/// The BIFF `3D` record (0x103A): the 3D view of a chart (rotation, elevation,
/// perspective distance, height/depth percents, `fRightAngAxes`).
const REC_CHART_3D: u16 = 0x103A;
const REC_CHART_RADARAREA: u16 = 0x1038;
const REC_CHART_AI: u16 = 0x1051;
/// The BIFF `Chart3DBarShape` record (0x105F): the shape (riser/taper) of a
/// 3D Bar/Column chart GROUP — it is a chart-group record (in the DAT
/// sequence), not a per-series override. Several occurrences mean several
/// chart groups or a pathological file, so honouring the first is safe (see
/// [`bar3d_shape_from_record`]).
const REC_CHART_3DBARSHAPE: u16 = 0x105F;
const REC_MULRK: u16 = 0x00BD;
const REC_MULBLANK: u16 = 0x00BE;
const REC_COLINFO: u16 = 0x007D;
const REC_PALETTE: u16 = 0x0092;
const REC_BOUNDSHEET: u16 = 0x0085;
const REC_SUPBOOK: u16 = 0x01AE;
const REC_EXTERNSHEET: u16 = 0x0017;
const REC_NAME: u16 = 0x0018;
const REC_MERGEDCELLS: u16 = 0x00E5;
const REC_FORMAT: u16 = 0x041E;
const REC_XF: u16 = 0x00E0;
const REC_LABELSST: u16 = 0x00FD;
const REC_RK: u16 = 0x027E;
const REC_SST: u16 = 0x00FC;

/// BIFF substream kind, taken from the `dt` field of a `BOF` record.
const BOF_GLOBALS: u16 = 0x0005;
const BOF_WORKSHEET: u16 = 0x0010;
const BOF_CHART: u16 = 0x0020;

/// Single record extracted from the stream, with any `CONTINUE` payload already
/// concatenated onto `data`.
struct Record {
    /// Record type code.
    typ: u16,
    /// Concatenated payload (record body + every following `CONTINUE` body).
    data: Vec<u8>,
    /// For records merged from `CONTINUE`s, the byte length of each contributing
    /// payload segment. A BIFF8 unicode string that straddles a `CONTINUE`
    /// boundary re-reads its compression flag at the split, so the decoder must
    /// know exactly where the joins fall. Empty ⇒ a single, un-split record.
    segments: Vec<usize>,
}

/// Cursor over the workbook stream that yields whole [`Record`]s. All slicing is
/// bounds-checked, so a truncated stream simply ends the iteration.
struct RecordReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> RecordReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        RecordReader { buf, pos: 0 }
    }

    /// Peek the type of the record at the current position without consuming it.
    fn peek_type(&self) -> Option<u16> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        Some(u16::from_le_bytes([
            self.buf[self.pos],
            self.buf[self.pos + 1],
        ]))
    }

    /// Read the next record (folding in any trailing `CONTINUE` records), or
    /// `None` at end-of-stream / on a truncated header.
    fn next(&mut self) -> Option<Record> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        let typ = u16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
        let len = u16::from_le_bytes([self.buf[self.pos + 2], self.buf[self.pos + 3]]) as usize;
        let start = self.pos + 4;
        let end = start.saturating_add(len).min(self.buf.len());
        let mut data = self.buf[start..end].to_vec();
        let mut segments = vec![data.len()];
        self.pos = end;

        // Fold any immediately-following CONTINUE records into this one. A
        // CONTINUE never directly follows BOF/EOF, so this only triggers for
        // genuinely split records (SST, big strings, drawings…).
        while self.peek_type() == Some(REC_CONTINUE) {
            let clen =
                u16::from_le_bytes([self.buf[self.pos + 2], self.buf[self.pos + 3]]) as usize;
            let cstart = self.pos + 4;
            let cend = cstart.saturating_add(clen).min(self.buf.len());
            segments.push(cend - cstart);
            data.extend_from_slice(&self.buf[cstart..cend]);
            self.pos = cend;
            if cend == cstart {
                break; // zero-length CONTINUE: nothing more to gain, avoid spin
            }
        }
        if segments.len() == 1 {
            segments.clear();
        }
        Some(Record {
            typ,
            data,
            segments,
        })
    }
}

// ── Little-endian readers over a record payload (all bounds-checked) ──

fn u8_at(b: &[u8], o: usize) -> Option<u8> {
    b.get(o).copied()
}
fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(o)?, *b.get(o + 1)?]))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(o)?,
        *b.get(o + 1)?,
        *b.get(o + 2)?,
        *b.get(o + 3)?,
    ]))
}
fn f64_at(b: &[u8], o: usize) -> Option<f64> {
    let s = b.get(o..o + 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(f64::from_le_bytes(a))
}

// ── BIFF8 unicode string decoding ──────────────────────────────────────────

/// A reader for a BIFF8 `XLUnicodeRichExtendedString` that may span the
/// `CONTINUE` boundaries of an SST record. The crucial subtlety: when a string's
/// character data is split across a `CONTINUE`, the **first byte of the new
/// segment is a fresh compression flag** (`grbit`), *not* string data. This
/// reader tracks segment boundaries to honour that rule.
struct SstCursor<'a> {
    buf: &'a [u8],
    /// Sorted absolute offsets at which a new payload segment begins (i.e. the
    /// byte right after a `CONTINUE` join). Empty ⇒ no splits.
    breaks: &'a [usize],
    pos: usize,
}

impl<'a> SstCursor<'a> {
    fn new(buf: &'a [u8], breaks: &'a [usize]) -> Self {
        SstCursor {
            buf,
            breaks,
            pos: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Option<u8> {
        let v = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }

    fn read_u16(&mut self) -> Option<u16> {
        let v = u16_at(self.buf, self.pos)?;
        self.pos += 2;
        Some(v)
    }

    fn read_u32(&mut self) -> Option<u32> {
        let v = u32_at(self.buf, self.pos)?;
        self.pos += 4;
        Some(v)
    }

    /// Is `self.pos` exactly at the start of a continued segment? When `true`,
    /// the next byte is a fresh `grbit` flag for the spilled-over characters.
    fn at_break(&self) -> bool {
        self.breaks.binary_search(&self.pos).is_ok()
    }

    /// Decode one full BIFF8 string starting at the cursor: a 16-bit char count,
    /// then the body. Advances past character data, the rich-text run table and
    /// the far-east extended block.
    fn read_string(&mut self) -> Option<String> {
        let nchars = self.read_u16()? as usize;
        self.read_string_body(nchars)
    }

    /// Decode the body of a string whose character count `nchars` was already
    /// consumed by the caller.
    fn read_string_body(&mut self, nchars: usize) -> Option<String> {
        let mut flags = self.read_u8()?;
        let mut wide = flags & 0x01 != 0; // 0x01: 16-bit chars
        let ext = flags & 0x04 != 0; // 0x04: phonetic (far-east) block follows
        let rich = flags & 0x08 != 0; // 0x08: rich-text run table follows

        let run_count = if rich { self.read_u16()? as usize } else { 0 };
        let ext_size = if ext { self.read_u32()? as usize } else { 0 };

        // Character data: read `nchars` code units, re-reading the compression
        // flag at every CONTINUE boundary that falls *inside* the run.
        let mut units: Vec<u16> = Vec::with_capacity(nchars.min(1 << 20));
        let mut read = 0usize;
        while read < nchars {
            if self.at_break() {
                // A new segment begins: its first byte is a fresh grbit, and a
                // run may switch between compressed and wide here.
                flags = self.read_u8()?;
                wide = flags & 0x01 != 0;
            }
            if wide {
                units.push(self.read_u16()?);
            } else {
                units.push(self.read_u8()? as u16);
            }
            read += 1;
            // Guard against a corrupt count that outruns the buffer.
            if self.remaining() == 0 && read < nchars {
                break;
            }
        }

        // Skip the rich-text run table (each run is 4 bytes: char index + font
        // index) and the far-east extension block — neither carries text we
        // surface. These may also span CONTINUE breaks, but contain no grbit.
        self.skip(run_count.saturating_mul(4));
        self.skip(ext_size);

        Some(String::from_utf16_lossy(&units))
    }

    /// Advance the cursor by `n` bytes, clamped to the buffer end.
    fn skip(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n).min(self.buf.len());
    }
}

/// Parse the shared-string table (`SST`, 0x00FC). Layout: total-count `u32`,
/// unique-count `u32`, then `unique` BIFF8 strings back-to-back, possibly
/// straddling the record's `CONTINUE` joins (encoded in `breaks`).
fn parse_sst(data: &[u8], breaks: &[usize]) -> Vec<String> {
    let unique = match u32_at(data, 4) {
        Some(n) => n as usize,
        None => return Vec::new(),
    };
    // Cap the announced count against the buffer so a corrupt header can't
    // pre-allocate absurdly (1 string costs ≥ 3 bytes).
    let cap = unique.min(data.len().saturating_add(1));
    let mut out = Vec::with_capacity(cap.min(1 << 20));
    let mut cur = SstCursor::new(data, breaks);
    cur.pos = 8;
    for _ in 0..unique {
        match cur.read_string() {
            Some(s) => out.push(s),
            None => break,
        }
    }
    out
}

// ── RK number decoding (the 4 encodings) ─────────────────────────────────────

/// Decode an `RKNumber` (`u32` little-endian). Bit 0: divide-by-100; bit 1:
/// integer (vs the top 30 bits of an IEEE-754 double's mantissa/exponent).
fn decode_rk(rk: u32) -> f64 {
    let div100 = rk & 0x01 != 0;
    let is_int = rk & 0x02 != 0;
    let val = if is_int {
        // Top 30 bits are a signed 30-bit integer (arithmetic shift keeps sign).
        ((rk as i32) >> 2) as f64
    } else {
        // Top 30 bits are the high 30 bits of a 64-bit double; low 34 are zero.
        let bits = ((rk & 0xFFFF_FFFC) as u64) << 32;
        f64::from_bits(bits)
    };
    if div100 {
        val / 100.0
    } else {
        val
    }
}

// ── Globals (workbook-level) tables ──────────────────────────────────────────

/// A FONT record's surfaced attributes (the ones that map onto [`CharStyle`]).
#[derive(Clone)]
struct FontRec {
    name: String,
    /// Height in twips (1/20 pt).
    height_twips: u16,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    /// Palette colour index, resolved against [`Globals::palette`] later.
    color_idx: u16,
}

impl Default for FontRec {
    fn default() -> Self {
        FontRec {
            name: String::new(),
            height_twips: 200, // 10 pt
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color_idx: 0x7FFF, // automatic
        }
    }
}

/// An XF (extended format) record's surfaced fields.
#[derive(Clone, Default)]
struct XfRec {
    /// Index into the FONT table.
    font_idx: u16,
    /// Index into the FORMAT table (or a built-in id).
    fmt_idx: u16,
    /// `true` for a *style* XF (vs a cell XF) — bit 2 of the type/protection
    /// word at offset 4. Style XFs always own their attributes.
    is_style: bool,
    /// Parent style-XF index (bits 4–15 of the word at offset 4); `0xFFF`
    /// means "no parent" (the value style XFs carry).
    parent_xf: u16,
    /// `fAtrNum`: for a cell XF, whether its own `fmt_idx` applies (set) or the
    /// parent style's number format is inherited instead (clear) — the BIFF
    /// equivalent of OOXML's `applyNumberFormat`.
    fmt_used: bool,
    /// Horizontal alignment code (low 3 bits of the alignment byte).
    halign: u8,
    /// Vertical alignment code (bits 4–6 of the alignment byte).
    valign: u8,
    /// Wrap-text flag (bit 3 of the alignment byte).
    wrap: bool,
    /// Whether any of the four borders is present (for [`BorderStyle`]).
    has_border: bool,
    /// Fill foreground palette index when a solid pattern is set, else `None`.
    fill_idx: Option<u16>,
}

/// One worksheet's directory entry, from a `BOUNDSHEET` record.
struct BoundSheet {
    /// Absolute byte offset, in the workbook stream, of this sheet's `BOF`.
    bof_offset: usize,
    name: String,
}

/// Everything collected from the globals substream, consumed when materialising
/// each worksheet.
#[derive(Default)]
struct Globals {
    /// `true` when the globals BOF declares version ≥ 0x0600 (BIFF8) — selects
    /// the FORMAT/XF record layouts. Set by [`parse_globals`]; the `Default`
    /// (`false`) is only a placeholder before it runs.
    biff8: bool,
    sst: Vec<String>,
    fonts: Vec<FontRec>,
    xfs: Vec<XfRec>,
    /// Number-format code by format id (built-ins are filled lazily).
    formats: std::collections::HashMap<u16, String>,
    bound_sheets: Vec<BoundSheet>,
    /// Custom palette colours (`RRGGBB` as `[f64;3]`), indexed from palette
    /// index 8 upward per the BIFF convention. Empty ⇒ use the default palette.
    palette: Vec<[f64; 3]>,
    /// One flag per SUPBOOK record: `true` when it is the internal
    /// (self-referential) kind, so EXTERNSHEET tab indexes address this
    /// workbook's own bound sheets.
    supbooks_internal: Vec<bool>,
    /// EXTERNSHEET, one entry per `ixti`: the referenced bound-sheet index when
    /// it points inside this workbook, `None` for external workbooks or
    /// deleted references. Chart 3D formula tokens resolve through this.
    extern_sheets: Vec<Option<usize>>,
    /// `NAME` records (defined names), raw: (display name, `itab` scope —
    /// 0 = global, else the 1-based bound-sheet index, the RPN token bytes).
    /// Resolved to A1 text after the full globals pass, when the externsheet
    /// table and every bound sheet are known.
    names_raw: Vec<(String, u16, Vec<u8>)>,
}

/// Parse a FONT record body into a [`FontRec`].
fn parse_font(d: &[u8]) -> FontRec {
    let mut f = FontRec::default();
    if let Some(h) = u16_at(d, 0) {
        f.height_twips = h;
    }
    let grbit = u16_at(d, 2).unwrap_or(0);
    f.italic = grbit & 0x02 != 0;
    f.strike = grbit & 0x08 != 0;
    f.color_idx = u16_at(d, 4).unwrap_or(0x7FFF);
    // Bold weight: ≥ 0x02BC (700) is bold; the grbit "bold" bit is legacy.
    let weight = u16_at(d, 6).unwrap_or(400);
    f.bold = weight >= 0x02BC || grbit & 0x01 != 0;
    f.underline = u8_at(d, 10).unwrap_or(0) != 0;
    // Font name: 1-byte char count at offset 14, 1-byte flags at 15, then the
    // (compressed or wide) name characters.
    if let Some(nchars) = u8_at(d, 14) {
        let wide = u8_at(d, 15).map(|fl| fl & 0x01 != 0).unwrap_or(false);
        f.name = read_short_string(d.get(16..).unwrap_or(&[]), nchars as usize, wide);
    }
    f
}

/// Decode a short (1-byte-count) string body of `nchars` code units that
/// needs no per-segment grbit handling: BIFF8 font/sheet names (they always
/// fit one record) and BIFF≤7 byte strings (a CONTINUE there carries plain
/// bytes, no fresh flag).
fn read_short_string(d: &[u8], nchars: usize, wide: bool) -> String {
    let mut units = Vec::with_capacity(nchars.min(1 << 16));
    let mut o = 0usize;
    for _ in 0..nchars {
        if wide {
            match u16_at(d, o) {
                Some(u) => units.push(u),
                None => break,
            }
            o += 2;
        } else {
            match u8_at(d, o) {
                Some(u) => units.push(u as u16),
                None => break,
            }
            o += 1;
        }
    }
    String::from_utf16_lossy(&units)
}

/// XF type/protection word (offset 4): the XF is a *style* XF when bit 2 is
/// set; the parent style-XF index lives in bits 4–15 (`0xFFF` = none).
const XF_TYPE_STYLE: u16 = 0x0004;
/// "No parent" marker in the XF parent field.
const XF_PARENT_NONE: u16 = 0x0FFF;
/// Used-attributes flag "number format applies" (`fAtrNum`): bit 2 of the
/// used-attributes byte — at offset 9 in a BIFF8 XF, and bit 10 of the
/// alignment word at offset 6 in a BIFF5 XF (the same mask on a `u16` read
/// one byte earlier).
const XF_USED_NUMFMT: u16 = 0x0400;

/// Parse an XF record body into an [`XfRec`]. `biff8` selects the BIFF8
/// (20-byte) or BIFF5 (16-byte) field layout.
fn parse_xf(d: &[u8], biff8: bool) -> XfRec {
    let type_prot = u16_at(d, 4).unwrap_or(0);
    // Used-attributes flags: byte 9 in BIFF8 (read here as the high byte of
    // the u16 at 8), bits 10–15 of the alignment word at 6 in BIFF5.
    let used = u16_at(d, if biff8 { 8 } else { 6 }).unwrap_or(0);
    let mut xf = XfRec {
        font_idx: u16_at(d, 0).unwrap_or(0),
        fmt_idx: u16_at(d, 2).unwrap_or(0),
        is_style: type_prot & XF_TYPE_STYLE != 0,
        parent_xf: (type_prot >> 4) & XF_PARENT_NONE,
        fmt_used: used & XF_USED_NUMFMT != 0,
        ..XfRec::default()
    };
    // Alignment byte at offset 6: bits 0–2 halign, bit 3 wrap, bits 4–6 valign.
    let align = u8_at(d, 6).unwrap_or(0);
    xf.halign = align & 0x07;
    xf.wrap = align & 0x08 != 0;
    xf.valign = (align >> 4) & 0x07;
    // Border presence: the line-style nibbles live at offsets 10–11 (left/right/
    // top/bottom each a 4-bit style). Any non-zero ⇒ a border exists.
    let b1 = u16_at(d, 10).unwrap_or(0);
    xf.has_border = b1 & 0x7777 != 0;
    // Fill: pattern is bits 10–15 of the u16 at offset 16; the foreground colour
    // index is bits 0–6 of the u16 at offset 18. Pattern 1 = solid fill.
    let pattern = (u16_at(d, 16).unwrap_or(0) >> 10) & 0x3F;
    if pattern == 1 {
        xf.fill_idx = Some(u16_at(d, 18).unwrap_or(0) & 0x7F);
    }
    xf
}

/// Parse a FORMAT record (format id + format string) into `(id, code)`. The
/// BIFF8 body is a `u16`-counted unicode string that may straddle `CONTINUE`
/// records (`breaks` — a fresh grbit opens each new segment, exactly like an
/// SST string); the BIFF≤7 body is a byte string with a 1-byte count and no
/// compression flag. Truncated bodies reject (id only) or degrade to a
/// partial code, never panic.
fn parse_format(d: &[u8], breaks: &[usize], biff8: bool) -> Option<(u16, String)> {
    let id = u16_at(d, 0)?;
    let code = if biff8 {
        let mut cur = SstCursor::new(d, breaks);
        cur.pos = 2; // past the ifmt word
        cur.read_string()?
    } else {
        let nchars = u8_at(d, 2)? as usize;
        read_short_string(d.get(3..)?, nchars, false)
    };
    Some((id, code))
}

/// Parse a BOUNDSHEET record into a [`BoundSheet`]. The visibility byte (offset
/// 4) is read past but not surfaced — the model keeps every sheet regardless.
fn parse_boundsheet(d: &[u8]) -> Option<BoundSheet> {
    let bof_offset = u32_at(d, 0)? as usize;
    let nchars = u8_at(d, 6)? as usize;
    let wide = u8_at(d, 7)? & 0x01 != 0;
    let name = read_short_string(d.get(8..)?, nchars, wide);
    Some(BoundSheet { bof_offset, name })
}

/// A SUPBOOK record: `true` when it is the internal (self-referential) kind —
/// `ctab` followed by the `0x0401` marker — so EXTERNSHEET entries referencing
/// it index this workbook's own bound sheets.
fn parse_supbook(d: &[u8]) -> bool {
    u16_at(d, 2) == Some(0x0401)
}

/// Parse a BIFF8 `NAME` record body (MS-XLS, record `NAME` 0x0018): the fixed
/// 14-byte header (grbit flags, `chKey`, `cch`, `cce`, `reserved3`, `itab`,
/// `reserved4..7`), then the `XLUnicodeStringNoCch` name, then the `rgce`
/// RPN token stream. Returns `(name, itab, rgce)`; built-in names
/// (`fBuiltin`, bit 5 of grbit) are skipped — their Name field is an index,
/// not a display name. `itab` is 0 for a workbook-global name, else the
/// 1-based bound-sheet index of the local scope.
fn parse_name_record(d: &[u8]) -> Option<(String, u16, Vec<u8>)> {
    let grbit = u16_at(d, 0)?;
    if grbit & 0x0020 != 0 {
        return None; // built-in name: an index byte, not a display name
    }
    let cch = *d.get(3)? as usize;
    let cce = u16_at(d, 4)? as usize;
    let itab = u16_at(d, 8)?;
    let name_off = 14usize;
    let flags = *d.get(name_off)?;
    let wide = flags & 0x01 != 0;
    let name = read_short_string(d.get(name_off + 1..)?, cch, wide);
    if name.is_empty() {
        return None;
    }
    let rgce_off = name_off.checked_add(1 + cch.checked_mul(if wide { 2 } else { 1 })?)?;
    let rgce = d.get(rgce_off..rgce_off.checked_add(cce)?)?.to_vec();
    Some((name, itab, rgce))
}

/// One parsed BIFF `NAME` record reduced for chart-reference resolution:
/// display name, local scope (0-based **data-sheet** index, `None` =
/// workbook-global), and the A1 text of its formula resolved from the simple
/// Ref/Area/Ref3d/Area3d/Union/Name tokens.
#[derive(Debug, Clone)]
pub(crate) struct BiffDefinedName {
    pub name: String,
    pub local_sheet: Option<usize>,
    pub formula_a1: String,
}

/// The column word of a Ref/Area token: bits 0–13 = 0-based column, bit 14 =
/// `fRwRel` (row is relative), bit 15 = `fColRel` (column is relative).
/// Returns `(col, col_rel, row_rel)`.
fn col_bits(w: u16) -> (usize, bool, bool) {
    ((w & 0x3FFF) as usize, w & 0x8000 != 0, w & 0x4000 != 0)
}

/// A 0-based column index as A1 letters (`A`…`XFD`).
fn col_letter(mut col: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (col % 26) as u8);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Quote a sheet name for A1 text when it is not a bare identifier
/// (`O'Brien` → `'O''Brien'`).
fn quote_sheet_name(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

/// One cell as A1 text, honouring the token's relative bits (`$A$1`, `A$1`,
/// `$A1`, `A1`), optionally sheet-qualified.
fn cell_text(sheet: Option<&str>, rw: u16, col: usize, col_rel: bool, row_rel: bool) -> String {
    let sheet_prefix = sheet
        .map(|s| format!("{}!", quote_sheet_name(s)))
        .unwrap_or_default();
    format!(
        "{sheet_prefix}{}{}{}{}",
        if col_rel { "" } else { "$" },
        col_letter(col),
        if row_rel { "" } else { "$" },
        // BIFF autorise rw = 0xFFFF (dernière ligne d'un classeur 97-2003) :
        // `rw + 1` déborderait — panic en debug, piège WASM `unreachable` en
        // release, donc conversion impossible. On élargit avant d'ajouter :
        // 65536 est la dernière ligne A1 valide.
        u32::from(rw) + 1
    )
}

/// One area as A1 text — the sheet qualifies the whole range once
/// (`Data!$B$1:$B$3`, never `Data!$B$1:Data!$B$3`); collapses to a single
/// cell when degenerate. Each corner is `(row, col, col_rel, row_rel)` as
/// decoded by [`col_bits`].
type RelCell = (u16, usize, bool, bool);

fn area_text(sheet: Option<&str>, first: RelCell, last: RelCell) -> String {
    let sheet_prefix = sheet
        .map(|s| format!("{}!", quote_sheet_name(s)))
        .unwrap_or_default();
    let cell = |(rw, col, col_rel, row_rel): RelCell| {
        format!(
            "{}{}{}{}",
            if col_rel { "" } else { "$" },
            col_letter(col),
            if row_rel { "" } else { "$" },
            u32::from(rw) + 1
        )
    };
    let first = cell(first);
    let last = cell(last);
    if first == last {
        format!("{sheet_prefix}{first}")
    } else {
        format!("{sheet_prefix}{first}:{last}")
    }
}

/// Convert an RPN token stream (a NAME record's `rgce`) into A1 formula text.
/// Supported tokens, base class only: `PtgRef`/`PtgArea` (2D),
/// `PtgRef3d`/`PtgArea3d` (via EXTERNSHEET), `PtgUnion`, and `PtgName`
/// (a 1-based alias into the NAME collection). Anything else — constants,
/// functions, dynamic names, error tokens, V/A-class variants — rejects the
/// whole formula (`None`); nothing is fabricated from a partial parse.
/// `default_sheet` qualifies 2D references (Excel evaluates them against the
/// name's scope; the caller passes the local sheet or the first sheet).
fn rpn_to_a1(
    rgce: &[u8],
    extern_sheets: &[Option<usize>],
    bound_names: &[String],
    name_names: &[String],
    default_sheet: Option<&str>,
) -> Option<String> {
    let mut stack: Vec<String> = Vec::new();
    let mut pos = 0usize;
    while pos < rgce.len() {
        let token = rgce[pos];
        pos += 1;
        match token {
            0x24 => {
                // PtgRef: rw(2), col(2 with rel bits).
                let rw = u16_at(rgce, pos)?;
                let (col, col_rel, row_rel) = col_bits(u16_at(rgce, pos + 2)?);
                stack.push(cell_text(default_sheet, rw, col, col_rel, row_rel));
                pos += 4;
            }
            0x25 => {
                // PtgArea: rwFirst, rwLast, colFirst, colLast (all rel-bit words).
                let r0 = u16_at(rgce, pos)?;
                let r1 = u16_at(rgce, pos + 2)?;
                let (c0, c0_rel, r0_rel) = col_bits(u16_at(rgce, pos + 4)?);
                let (c1, c1_rel, r1_rel) = col_bits(u16_at(rgce, pos + 6)?);
                stack.push(area_text(
                    default_sheet,
                    (r0, c0, c0_rel, r0_rel),
                    (r1, c1, c1_rel, r1_rel),
                ));
                pos += 8;
            }
            0x3A => {
                // PtgRef3d: ixti(2), rw, col.
                let bound = extern_sheets
                    .get(u16_at(rgce, pos)? as usize)
                    .copied()
                    .flatten()?;
                let sheet = bound_names.get(bound)?;
                let rw = u16_at(rgce, pos + 2)?;
                let (col, col_rel, row_rel) = col_bits(u16_at(rgce, pos + 4)?);
                stack.push(cell_text(Some(sheet), rw, col, col_rel, row_rel));
                pos += 6;
            }
            0x3B => {
                // PtgArea3d: ixti(2), rwFirst, rwLast, colFirst, colLast.
                let bound = extern_sheets
                    .get(u16_at(rgce, pos)? as usize)
                    .copied()
                    .flatten()?;
                let sheet = bound_names.get(bound)?;
                let r0 = u16_at(rgce, pos + 2)?;
                let r1 = u16_at(rgce, pos + 4)?;
                let (c0, c0_rel, r0_rel) = col_bits(u16_at(rgce, pos + 6)?);
                let (c1, c1_rel, r1_rel) = col_bits(u16_at(rgce, pos + 8)?);
                stack.push(area_text(
                    Some(sheet),
                    (r0, c0, c0_rel, r0_rel),
                    (r1, c1, c1_rel, r1_rel),
                ));
                pos += 10;
            }
            0x23 => {
                // PtgName: 1-based index into the NAME collection (alias).
                let idx = u32_at(rgce, pos)? as usize;
                pos += 4;
                let name = name_names.get(idx.checked_sub(1)?)?;
                stack.push(name.clone());
            }
            0x10 => {
                // PtgUnion: pop two, join with a comma.
                let b = stack.pop()?;
                let a = stack.pop()?;
                stack.push(format!("{a},{b}"));
            }
            _ => return None,
        }
    }
    match stack.as_slice() {
        [text] => Some(text.clone()),
        _ => None,
    }
}

/// An EXTERNSHEET record: one entry per `ixti`, resolved to a bound-sheet
/// index (`iTabFirst`) when the referenced SUPBOOK is internal; `None` for
/// external workbooks or deleted references (`0xFFFF`).
fn parse_externsheet(d: &[u8], supbooks_internal: &[bool]) -> Vec<Option<usize>> {
    let count = u16_at(d, 0).unwrap_or(0) as usize;
    let mut out = Vec::with_capacity(count.min(1 << 14));
    for i in 0..count {
        let base = 2 + i * 6;
        let (Some(sup), Some(tab)) = (u16_at(d, base), u16_at(d, base + 2)) else {
            break;
        };
        let internal = supbooks_internal
            .get(sup as usize)
            .copied()
            .unwrap_or(false);
        out.push((internal && tab != 0xFFFF).then_some(tab as usize));
    }
    out
}

/// Parse a PALETTE record into custom colours (each entry `RRGGBBxx`).
fn parse_palette(d: &[u8]) -> Vec<[f64; 3]> {
    let count = u16_at(d, 0).unwrap_or(0) as usize;
    let mut out = Vec::with_capacity(count.min(256));
    let mut o = 2usize;
    for _ in 0..count {
        match (u8_at(d, o), u8_at(d, o + 1), u8_at(d, o + 2)) {
            (Some(r), Some(g), Some(b)) => {
                out.push([r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0]);
            }
            _ => break,
        }
        o += 4;
    }
    out
}

/// Resolve a palette colour index to an RGB triple, or `None` for "automatic" /
/// black. Indices `< 8` are the fixed system colours; `8..` index the custom
/// palette (or the BIFF default palette when no `PALETTE` record was present).
fn resolve_color(idx: u16, palette: &[[f64; 3]]) -> Option<[f64; 3]> {
    // 0x7FFF means "automatic", and 0/1/64 are black/auto ⇒ default (black).
    if idx == 0x7FFF || idx == 0 || idx == 1 || idx == 64 {
        return None;
    }
    let table_idx = idx as usize;
    if table_idx >= 8 {
        let off = table_idx - 8;
        if let Some(c) = palette.get(off) {
            return Some(*c);
        }
        return DEFAULT_PALETTE.get(off).copied();
    }
    // System colours 2..=7 (red/green/blue/yellow/magenta/cyan).
    DEFAULT_PALETTE.get(table_idx.saturating_sub(2)).copied()
}

/// The BIFF default colour palette from index 8 onward (the standard colours),
/// as RGB `0.0..=1.0`. Truncated to the common subset; out-of-range indices fall
/// back to "no colour" (default black) rather than panicking.
const DEFAULT_PALETTE: &[[f64; 3]] = &[
    [0.0, 0.0, 0.0],    // 8  black
    [1.0, 1.0, 1.0],    // 9  white
    [1.0, 0.0, 0.0],    // 10 red
    [0.0, 1.0, 0.0],    // 11 green
    [0.0, 0.0, 1.0],    // 12 blue
    [1.0, 1.0, 0.0],    // 13 yellow
    [1.0, 0.0, 1.0],    // 14 magenta
    [0.0, 1.0, 1.0],    // 15 cyan
    [0.5, 0.0, 0.0],    // 16 dark red
    [0.0, 0.5, 0.0],    // 17 dark green
    [0.0, 0.0, 0.5],    // 18 dark blue
    [0.5, 0.5, 0.0],    // 19 olive
    [0.5, 0.0, 0.5],    // 20 purple
    [0.0, 0.5, 0.5],    // 21 teal
    [0.75, 0.75, 0.75], // 22 silver
    [0.5, 0.5, 0.5],    // 23 gray
];

/// Built-in number-format code for a format id when no FORMAT record overrode
/// it. Covers every **locale-independent** BIFF8 built-in (MS-XLS `FORMAT`
/// built-in table / ECMA-376 §18.8.30): plain and grouped numbers, red-negative
/// variants, percentages, scientific, fractions, dates, times, the
/// currency-free accounting layouts, and the text placeholder. Ids whose
/// built-in code depends on the user's locale — 23–36 (system date/time),
/// 42/44 (accounting with the locale currency symbol) and 50–58 (East-Asian
/// variants) — stay unmapped, as do unknown ids: a guessed code would be
/// wrong, so `None` ("General") is the honest answer.
fn builtin_format(id: u16) -> Option<&'static str> {
    Some(match id {
        0 => return None, // "General" ⇒ no explicit code (matches XLSX default)
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        5 => "#,##0",
        6 => "#,##0;[Red]-#,##0",
        7 => "#,##0.00",
        8 => "#,##0.00;[Red]-#,##0.00",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        12 => "# ?/?",
        13 => "# ??/??",
        14 => "m/d/yyyy",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "m/d/yyyy h:mm",
        37 => "#,##0_);(#,##0)",
        38 => "#,##0_);[Red](#,##0)",
        39 => "#,##0.00_);(#,##0.00)",
        40 => "#,##0.00_);[Red](#,##0.00)",
        41 => "_(* #,##0_);_(* (#,##0);_(* \"-\"_);_(@_)",
        43 => "_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mmss.0",
        48 => "##0.0E+0",
        49 => "@",
        _ => return None,
    })
}

// ── Public entry point ───────────────────────────────────────────────────────

/// Parse a legacy Excel 97–2003 `.xls` (BIFF8, BIFF5 fallback) workbook into the
/// editable [`Document`] model. Returns `None` when `bytes` is not a usable
/// `.xls` (not a compound file, no workbook stream, or no parseable globals).
pub fn xls_to_model(bytes: &[u8]) -> Option<Document> {
    xls_to_model_with_names(bytes).map(|(doc, _)| doc)
}

/// Parse a legacy `.xls` like [`xls_to_model`], additionally returning the
/// workbook's defined names ([`BiffDefinedName`]) resolved to A1 text — a
/// single CFB/BIFF pass for importers that resolve chart references against
/// the embedded workbook. Names whose formula uses anything beyond the
/// simple Ref/Area/Union/Name tokens are dropped, never fabricated.
pub(crate) fn xls_to_model_with_names(bytes: &[u8]) -> Option<(Document, Vec<BiffDefinedName>)> {
    let cfb = crate::convert::cfb::Cfb::open(bytes)?;
    // BIFF8 names the workbook stream "Workbook"; BIFF5/7 used "Book".
    let stream = cfb
        .read_stream("Workbook")
        .or_else(|| cfb.read_stream("Book"))?;

    let globals = parse_globals(&stream)?;
    if globals.bound_sheets.is_empty() {
        return None;
    }

    // Classify each bound sheet by the BOF its offset points at: worksheets go
    // to the SheetBlock, standalone chart sheets get their own named page.
    let mut sheets = Vec::with_capacity(globals.bound_sheets.len());
    let mut chart_sheets: Vec<&BoundSheet> = Vec::new();
    let mut chart_sheet_offsets = std::collections::BTreeSet::new();
    // Bound-sheet index → data-sheet index (chart sheets map to `None`).
    let mut bound_to_data: Vec<Option<usize>> = Vec::new();
    for bs in &globals.bound_sheets {
        if bound_sheet_substream(&stream, bs) == Some(BOF_CHART) {
            bound_to_data.push(None);
            chart_sheet_offsets.insert(bs.bof_offset);
            chart_sheets.push(bs);
        } else {
            bound_to_data.push(Some(sheets.len()));
            sheets.push(parse_worksheet(&stream, bs, &globals));
        }
    }

    // Compose EXTERNSHEET (ixti → bound sheet) with the classification into
    // ixti → data-sheet index, for chart formula resolution.
    let extern_data: Vec<Option<usize>> = globals
        .extern_sheets
        .iter()
        .map(|bound| bound.and_then(|b| bound_to_data.get(b).copied().flatten()))
        .collect();

    let (mut images, resources) = legacy_drawing_images(&stream, &sheets);
    images.extend(legacy_chart_blocks(
        &stream,
        &sheets,
        &extern_data,
        &chart_sheet_offsets,
    ));

    let chart_pages: Vec<Vec<Block>> = chart_sheets
        .into_iter()
        .map(|bs| parse_chart_sheet(&stream, bs, &sheets, &extern_data))
        .collect();

    let data_sheet_names: Vec<String> = sheets.iter().map(|s| s.name.clone()).collect();
    let document = build_document(sheets, images, resources, chart_pages);

    // Defined names: resolve the RPN formulas to A1 text now that the whole
    // globals pass (externsheet table, every bound sheet) is known. 2D
    // references qualify against the name's scope sheet (Excel evaluates
    // them against the active sheet — for chart refs, the first data sheet).
    let bound_names: Vec<String> = globals
        .bound_sheets
        .iter()
        .map(|b| b.name.clone())
        .collect();
    let name_names: Vec<String> = globals
        .names_raw
        .iter()
        .map(|(name, _, _)| name.clone())
        .collect();
    let defined_names = globals
        .names_raw
        .iter()
        .filter_map(|(name, itab, rgce)| {
            let local_sheet = if *itab == 0 {
                None
            } else {
                let idx = (*itab as usize).checked_sub(1)?;
                Some(bound_to_data.get(idx).copied().flatten()?)
            };
            let default_sheet = match local_sheet {
                Some(idx) => data_sheet_names.get(idx).map(String::as_str),
                None => data_sheet_names.first().map(String::as_str),
            };
            let formula_a1 = rpn_to_a1(
                rgce,
                &globals.extern_sheets,
                &bound_names,
                &name_names,
                default_sheet,
            )?;
            Some(BiffDefinedName {
                name: name.clone(),
                local_sheet,
                formula_a1,
            })
        })
        .collect();

    Some((document, defined_names))
}

fn legacy_drawing_images(
    stream: &[u8],
    sheets: &[Sheet],
) -> (
    Vec<Block>,
    std::collections::BTreeMap<u64, crate::model::ImageResource>,
) {
    let mut blips = Vec::new();
    let mut references: std::collections::BTreeMap<
        usize,
        Vec<crate::convert::escher::DrawingReference>,
    > = std::collections::BTreeMap::new();
    let mut worksheet = None;
    let mut records = RecordReader::new(stream);
    while let Some(record) = records.next() {
        match record.typ {
            REC_BOF if bof_substream(&record.data) == Some(BOF_WORKSHEET) => {
                let next = worksheet.map_or(0, |index: usize| index + 1);
                worksheet = Some(next);
            }
            REC_MSODRAWING_GROUP => {
                blips.extend(crate::convert::escher::collect_blips(&record.data));
            }
            REC_MSODRAWING => {
                if let Some(index) = worksheet {
                    references
                        .entry(index)
                        .or_default()
                        .extend(crate::convert::escher::drawing_references(&record.data));
                }
            }
            _ => {}
        }
    }

    let mut blocks = Vec::new();
    let mut resources = std::collections::BTreeMap::new();
    for (sheet_index, references) in references {
        let Some(sheet) = sheets.get(sheet_index) else {
            continue;
        };
        let row_heights: std::collections::BTreeMap<usize, f64> = sheet
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.height.map(|height| (index, height)))
            .collect();
        for reference in references {
            let Some(bytes) = reference
                .picture_id
                .checked_sub(1)
                .and_then(|id| blips.get(id as usize))
            else {
                continue;
            };
            let Some(resource) =
                crate::convert::office_import::intern_media_bytes(bytes, &mut resources)
            else {
                continue;
            };
            let (x, y, width, height) = crate::convert::escher::anchor_extent(
                &reference.anchor,
                &sheet.col_widths,
                &row_heights,
            );
            blocks.push(Block {
                frame: Some(crate::model::Rect::new(x, y, width, height)),
                kind: BlockKind::Image(crate::model::ImageRef {
                    resource,
                    size_pt: Some((width, height)),
                    ..Default::default()
                }),
                ..Block::default()
            });
        }
    }
    (blocks, resources)
}

/// The plot type a chart substream declares through its plot-type record
/// (Bar/Line/Pie/Area/Scatter/Radar…). The renderable kinds map one-to-one to
/// the shared chart engine's [`crate::convert::chart::ChartKind`]; every other
/// declared type is carried explicitly so it is never *silently* drawn as a
/// column chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyPlotKind {
    /// Vertical columns: a `Bar` record with `fTranspose = 0`, or no plot-type
    /// record at all (the de-facto default of the minimal fixtures and of the
    /// pre-detection behaviour, kept for compatibility).
    Column,
    /// Horizontal bars: a `Bar` record with `fTranspose = 1`.
    Bar,
    /// Line chart (0x1018).
    Line,
    /// Pie chart (0x1019).
    Pie,
    /// Area chart (0x101A).
    Area,
    /// Scatter chart (0x101B).
    Scatter,
    /// Radar chart (0x1036).
    Radar,
    /// Filled radar (0x1038, the BIFF `RadarArea` record).
    RadarArea,
    /// Surface chart (0x1037, the BIFF `Surf` record): `filled` is the
    /// record's `fFillSurface` bit (filled surface vs wireframe).
    Surface { filled: bool },
    /// A declared plot type the engine cannot render from cells: a
    /// combination of plot groups, or an unreadable (truncated) plot-type
    /// record. The `&'static str` is the lowercase type label used in the
    /// explicit signal paragraph.
    Unsupported(&'static str),
}

/// Classify a plot-type record (`typ`/`data` of a Bar/Line/Pie/… record).
/// Returns `None` for records that carry no plot-type information.
fn plot_kind_from_record(typ: u16, data: &[u8]) -> Option<LegacyPlotKind> {
    Some(match typ {
        REC_CHART_BAR => {
            // Bar record: pcOverlap (2), pcGap (2), then flags — bit 0 is
            // `fTranspose` (0 = vertical columns, 1 = horizontal bars). A
            // record too short to carry the flags is corrupt: report it as
            // unknown rather than guessing columns.
            let Some(options) = bar_options_from_record(data) else {
                return Some(LegacyPlotKind::Unsupported("unknown"));
            };
            if options.transpose {
                LegacyPlotKind::Bar
            } else {
                LegacyPlotKind::Column
            }
        }
        REC_CHART_LINE => LegacyPlotKind::Line,
        REC_CHART_PIE => LegacyPlotKind::Pie,
        REC_CHART_AREA => LegacyPlotKind::Area,
        REC_CHART_SCATTER => LegacyPlotKind::Scatter,
        REC_CHART_RADAR => LegacyPlotKind::Radar,
        REC_CHART_SURF => {
            // Surf record `grbit` (u16@0): bit 0 = `fFillSurface` (1 = filled
            // surface, 0 = wireframe). A truncated record reads as wireframe.
            let filled = u16_at(data, 0).is_some_and(|grbit| grbit & 0x0001 != 0);
            LegacyPlotKind::Surface { filled }
        }
        REC_CHART_RADARAREA => LegacyPlotKind::RadarArea,
        _ => return None,
    })
}

#[derive(Default)]
struct LegacyChartSeries {
    name: String,
    categories: Vec<String>,
    values: Vec<f64>,
    /// Explicit X values (scatter/bubble *horizontal* values, `AI` id = 1 on a
    /// scatter group); empty ⇒ the renderer's index-1..n fallback.
    x_values: Vec<f64>,
    /// Bubble size values (`AI` id = 3); only meaningful on a scatter group
    /// (a scatter group with a size link IS a bubble chart — there is no
    /// dedicated Bubble record in BIFF).
    sizes: Vec<f64>,
    /// Whether the series declared a size link (id = 3) at all — structural
    /// bubble detection, independent of whether the sizes resolve.
    has_size_link: bool,
}

/// Which sheet a chart formula range points at.
#[derive(Clone, Copy)]
enum ChartSheetRef {
    /// A 2D (sheet-less) token: the chart's implicit sheet, resolved to the
    /// workbook's first data worksheet (the pre-3D behaviour).
    Implicit,
    /// A 3D token (`tRef3d`/`tArea3d`) resolved through EXTERNSHEET: `Some(i)`
    /// is a data-sheet index; `None` means an external link or an
    /// unresolvable reference — no cells, never a silent fallback.
    Explicit(Option<usize>),
}

#[derive(Clone, Copy)]
struct ChartCellRange {
    sheet: ChartSheetRef,
    row_first: usize,
    row_last: usize,
    col_first: usize,
    col_last: usize,
}

/// Parse a chart `AI` formula's first token into a cell range. `extern_data`
/// maps an `ixti` (3D-token sheet reference) to a data-sheet index.
fn chart_cell_range(data: &[u8], extern_data: &[Option<usize>]) -> Option<ChartCellRange> {
    let formula_len = u16_at(data, 6)? as usize;
    let formula = data.get(8..8usize.checked_add(formula_len)?)?;
    let token = *formula.first()?;
    let explicit =
        |ixti: u16| ChartSheetRef::Explicit(extern_data.get(ixti as usize).copied().flatten());
    let (sheet, row_first, row_last, col_first, col_last) = match token {
        0x25 => (
            ChartSheetRef::Implicit,
            u16_at(formula, 1)?,
            u16_at(formula, 3)?,
            u16_at(formula, 5)? & 0x3FFF,
            u16_at(formula, 7)? & 0x3FFF,
        ),
        0x3B => (
            explicit(u16_at(formula, 1)?),
            u16_at(formula, 3)?,
            u16_at(formula, 5)?,
            u16_at(formula, 7)? & 0x3FFF,
            u16_at(formula, 9)? & 0x3FFF,
        ),
        0x24 => {
            let row = u16_at(formula, 1)?;
            let col = u16_at(formula, 3)? & 0x3FFF;
            (ChartSheetRef::Implicit, row, row, col, col)
        }
        0x3A => {
            let row = u16_at(formula, 3)?;
            let col = u16_at(formula, 5)? & 0x3FFF;
            (explicit(u16_at(formula, 1)?), row, row, col, col)
        }
        _ => return None,
    };
    let point_count = row_last.abs_diff(row_first) as usize + 1;
    let column_count = col_last.abs_diff(col_first) as usize + 1;
    if point_count.saturating_mul(column_count) > 65_536 {
        return None;
    }
    Some(ChartCellRange {
        sheet,
        row_first: row_first as usize,
        row_last: row_last as usize,
        col_first: col_first as usize,
        col_last: col_last as usize,
    })
}

fn chart_cell_text(cell: &SheetCell) -> String {
    match &cell.value {
        CellValue::Empty => String::new(),
        CellValue::Text(text) => text.clone(),
        CellValue::Bool(value) => value.to_string(),
        CellValue::Number(number) if number.fract() == 0.0 => format!("{number:.0}"),
        CellValue::Number(number) => number.to_string(),
    }
}

fn chart_range_cells(sheet: &Sheet, range: ChartCellRange) -> Vec<Option<&SheetCell>> {
    let mut cells = Vec::new();
    for row_index in range.row_first..=range.row_last {
        for col_index in range.col_first..=range.col_last {
            cells.push(
                sheet
                    .rows
                    .get(row_index)
                    .and_then(|row| row.cells.get(col_index)),
            );
        }
    }
    cells
}

/// Resolve a range's target sheet and fetch its cells: the implicit (first
/// data) sheet for 2D tokens, the EXTERNSHEET-pointed sheet for 3D tokens.
/// An unresolvable 3D reference (external workbook, deleted or out-of-range
/// sheet) yields no cells — the series is then dropped downstream rather than
/// silently read from the wrong sheet.
fn chart_cells_for<'s>(sheets: &'s [Sheet], range: &ChartCellRange) -> Vec<Option<&'s SheetCell>> {
    let sheet = match range.sheet {
        ChartSheetRef::Implicit => sheets.first(),
        ChartSheetRef::Explicit(index) => index.and_then(|i| sheets.get(i)),
    };
    match sheet {
        Some(sheet) => chart_range_cells(sheet, *range),
        None => Vec::new(),
    }
}

fn chart_text(data: &[u8]) -> Option<String> {
    let count = *data.get(2)? as usize;
    let wide = data.get(3)? & 1 != 0;
    let payload = data.get(4..)?;
    let text = if wide {
        let units: Vec<u16> = payload
            .get(..count.checked_mul(2)?)?
            .chunks_exact(2)
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(payload.get(..count)?).into_owned()
    };
    (!text.is_empty()).then_some(text)
}

fn finish_legacy_chart(
    texts: &[String],
    series: Vec<LegacyChartSeries>,
    kind: LegacyPlotKind,
    view3d: Option<crate::convert::chart_3d::View3D>,
    bar: Option<LegacyBarOptions>,
    bar3d_shape: Option<crate::convert::chart_3d::Bar3DShape>,
) -> Vec<Block> {
    let categories = series
        .iter()
        .map(|series| series.categories.clone())
        .max_by_key(Vec::len)
        .unwrap_or_default();
    let title = texts.last().cloned().unwrap_or_default();
    // A Bar/Column group whose substream carries a `3D` record is a 3D bar
    // chart: the group's shape comes from the FIRST `Chart3DBarShape`
    // record (`box` when absent or invalid), the direction from the Bar
    // record's `fTranspose`, and its `fStacked`/`f100`/`pcGap`/`pcOverlap`
    // transpose onto the OOXML grouping/gap/overlap. Without a `3D` record
    // the historical 2D path below is untouched (the shape record is only
    // meaningful in 3D).
    if matches!(kind, LegacyPlotKind::Column | LegacyPlotKind::Bar) {
        if let Some(view) = view3d {
            let options = bar.unwrap_or_default();
            let grouping = legacy_bar3d_grouping(options);
            return crate::convert::chart::bar3d_chart_from_cells(
                title,
                categories,
                series
                    .into_iter()
                    .filter(|series| !series.values.is_empty())
                    .map(|series| (series.name, series.values))
                    .collect(),
                Some(view),
                bar3d_shape.unwrap_or_default(),
                if matches!(kind, LegacyPlotKind::Bar) {
                    crate::convert::chart_3d::Bar3DDir::Bar
                } else {
                    crate::convert::chart_3d::Bar3DDir::Col
                },
                grouping,
                options.gap_width_pct,
                options.overlap_pct,
            );
        }
    }
    // A surface group (BIFF `Surf` record): each series is one depth row of
    // the Z mesh; `fFillSurface` and the `3D` record's camera map onto the
    // shared OOXML surface renderer.
    if let LegacyPlotKind::Surface { filled } = kind {
        return crate::convert::chart::surface_chart_from_cells(
            title,
            categories,
            series
                .into_iter()
                .filter(|series| !series.values.is_empty())
                .map(|series| (series.name, series.values))
                .collect(),
            filled,
            view3d,
        );
    }
    // A scatter group whose series carry a bubble-size link (BRAI id = 3) is a
    // bubble chart — BIFF has no dedicated Bubble record. It renders natively
    // when at least one size resolves; with every size unreadable, drawing a
    // plain scatter would silently drop a known dimension, so the chart goes
    // to the explicit fallback with its data preserved.
    if kind == LegacyPlotKind::Scatter && series.iter().any(|s| s.has_size_link) {
        let any_valid_size = series
            .iter()
            .any(|s| s.sizes.iter().any(|v| v.is_finite() && *v > 0.0));
        if !any_valid_size {
            return explicit_chart_fallback(
                "bubble",
                title,
                categories,
                series
                    .into_iter()
                    .filter(|series| !series.values.is_empty())
                    .map(|series| (series.name, series.values))
                    .collect(),
            );
        }
        return crate::convert::chart::chart_from_cells_xyz(
            crate::convert::chart::ChartKind::Bubble,
            title,
            categories,
            series
                .into_iter()
                .filter(|series| !series.values.is_empty())
                .map(|series| crate::convert::chart::CellSeries {
                    name: series.name,
                    values: series.values,
                    x_values: series.x_values,
                    sizes: series.sizes,
                })
                .collect(),
        );
    }
    let series: Vec<(String, Vec<f64>, Vec<f64>)> = series
        .into_iter()
        .filter(|series| !series.values.is_empty())
        .map(|series| (series.name, series.values, series.x_values))
        .collect();
    match chart_kind_of(kind) {
        // Columns keep their historical constructor and rendering path exactly.
        Some(crate::convert::chart::ChartKind::Column) => {
            crate::convert::chart::column_chart_from_cells(
                title,
                categories,
                series
                    .into_iter()
                    .map(|(name, values, _)| (name, values))
                    .collect(),
            )
        }
        Some(engine_kind) => {
            crate::convert::chart::chart_from_cells_xy(engine_kind, title, categories, series)
        }
        None => {
            let LegacyPlotKind::Unsupported(label) = kind else {
                unreachable!("only Unsupported kinds map to None")
            };
            explicit_chart_fallback(
                label,
                title,
                categories,
                series
                    .into_iter()
                    .map(|(name, values, _)| (name, values))
                    .collect(),
            )
        }
    }
}

/// Map a renderable BIFF plot kind to the shared engine's kind; `None` for the
/// kinds that stay on the explicit fallback (combination, truncated). Surface
/// never reaches this map: it carries extra state (`fFillSurface`) and is
/// handled before the generic match in [`finish_legacy_chart`].
fn chart_kind_of(kind: LegacyPlotKind) -> Option<crate::convert::chart::ChartKind> {
    use crate::convert::chart::ChartKind as K;
    Some(match kind {
        LegacyPlotKind::Column => K::Column,
        LegacyPlotKind::Bar => K::Bar,
        LegacyPlotKind::Line => K::Line,
        LegacyPlotKind::Pie => K::Pie,
        LegacyPlotKind::Area => K::Area,
        LegacyPlotKind::Scatter => K::Scatter,
        LegacyPlotKind::Radar => K::Radar,
        LegacyPlotKind::RadarArea => K::RadarArea,
        LegacyPlotKind::Surface { .. } | LegacyPlotKind::Unsupported(_) => return None,
    })
}

/// A single-run paragraph block (fallback title/signal text).
fn chart_text_paragraph(text: String, bold: bool) -> Block {
    Block {
        kind: BlockKind::Paragraph(crate::model::Paragraph {
            style: crate::model::ParagraphStyle::default(),
            style_ref: None,
            runs: vec![crate::model::Inline::Run(crate::model::InlineRun {
                text,
                style: CharStyle {
                    bold,
                    ..CharStyle::default()
                },
                source_index: None,
                width_pt: None,
            })],
        }),
        ..Block::default()
    }
}

/// Format a chart value the way the data table does (integers without a
/// trailing `.0`).
fn format_chart_number(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{number:.0}")
    } else {
        number.to_string()
    }
}

/// The series data of an unrenderable chart as a model table: a header row of
/// series names, then one row per category with the formatted values.
fn chart_data_table_block(categories: Vec<String>, series: Vec<(String, Vec<f64>)>) -> Block {
    let cell = |text: String, bold: bool| crate::model::Cell {
        blocks: vec![chart_text_paragraph(text, bold)],
        ..crate::model::Cell::default()
    };
    let mut rows = vec![crate::model::Row {
        cells: std::iter::once(cell(String::new(), true))
            .chain(series.iter().map(|(name, _)| cell(name.clone(), true)))
            .collect(),
        ..crate::model::Row::default()
    }];
    let cat_count = series
        .iter()
        .map(|(_, values)| values.len())
        .max()
        .unwrap_or(0);
    for i in 0..cat_count {
        let mut cells = vec![cell(categories.get(i).cloned().unwrap_or_default(), false)];
        for (_, values) in &series {
            cells.push(cell(
                values
                    .get(i)
                    .map(|v| format_chart_number(*v))
                    .unwrap_or_default(),
                false,
            ));
        }
        rows.push(crate::model::Row {
            cells,
            ..crate::model::Row::default()
        });
    }
    let cols = series.len() + 1;
    Block {
        kind: BlockKind::Table(crate::model::Table {
            rows,
            col_widths: vec![0.0; cols],
            border: crate::model::BorderStyle::default(),
        }),
        ..Block::default()
    }
}

/// The blocks for a chart whose declared plot type the shared engine cannot
/// render from cells: the chart's cached title (when any), an explicit signal
/// naming the type, and the series data as a table — the numbers survive
/// without the chart pretending to be a column chart.
fn explicit_chart_fallback(
    label: &str,
    title: String,
    categories: Vec<String>,
    series: Vec<(String, Vec<f64>)>,
) -> Vec<Block> {
    let mut blocks = Vec::new();
    if !title.is_empty() {
        blocks.push(chart_text_paragraph(title, true));
    }
    let mut label = label.to_string();
    if let Some(first) = label.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    blocks.push(chart_text_paragraph(
        format!(
            "{label} chart: this BIFF plot type is not rendered by the current chart \
             engine; the series data is preserved as a table."
        ),
        false,
    ));
    if !series.is_empty() {
        blocks.push(chart_data_table_block(categories, series));
    }
    blocks
}

/// One chart series' data links before they are resolved against the parsed
/// data sheets: a chart stores *ranges*, not values. The links stay raw
/// (`id`, range) because their roles depend on the chart group's plot kind,
/// which the record order does not guarantee: on scatter/bubble groups an
/// `AI` id of 1/2/3 means horizontal values (X) / vertical values (Y) /
/// bubble sizes, while everywhere else 1/2 mean values / categories (MS-XLS,
/// record `BRAI`).
#[derive(Default)]
struct RawChartSeries {
    links: Vec<(u8, ChartCellRange)>,
}

/// The group options carried by a `Bar` record (0x1017) beyond the plot
/// direction: pcOverlap (i16@0), pcGap (u16@2), flags (u16@4) — bit 0
/// `fTranspose`, bit 1 `fStacked`, bit 2 `f100`. Only read for the 3D path;
/// the 2D rendering keeps its historical behaviour exactly.
#[derive(Debug, Clone, Copy, Default)]
struct LegacyBarOptions {
    /// `pcGap` → the engine's `gap_width_pct`.
    gap_width_pct: Option<f64>,
    /// `pcOverlap` → the engine's `overlap_pct`, applied by the 3D renderer.
    overlap_pct: Option<f64>,
    /// `fTranspose` (bit 0): horizontal bars.
    transpose: bool,
    /// `fStacked` (bit 1) → `Grouping::Stacked`.
    stacked: bool,
    /// `f100` (bit 2) → `Grouping::PercentStacked`, SUBORDINATED to
    /// `fStacked` (MS-XLS): alone it does not stack — see
    /// [`legacy_bar3d_grouping`].
    percent: bool,
}

/// Parse a `Bar` record body into its group options; `None` when the record
/// is too short to carry the flags (corrupt — see [`plot_kind_from_record`]).
fn bar_options_from_record(data: &[u8]) -> Option<LegacyBarOptions> {
    let flags = u16_at(data, 4)?;
    Some(LegacyBarOptions {
        gap_width_pct: u16_at(data, 2).map(f64::from),
        overlap_pct: u16_at(data, 0).map(|v| f64::from(v as i16)),
        transpose: flags & 0x0001 != 0,
        stacked: flags & 0x0002 != 0,
        percent: flags & 0x0004 != 0,
    })
}

/// The bar-grouping a `Bar` record's flags declare for the 3D path:
/// `fStacked` (bit 1) ⇒ stacked, and `f100` (bit 2) — SUBORDINATED to
/// `fStacked` per MS-XLS — makes it percent-stacked. `f100` alone (without
/// `fStacked`) does NOT stack: the group stays clustered.
fn legacy_bar3d_grouping(options: LegacyBarOptions) -> crate::convert::chart::Grouping {
    if options.percent && options.stacked {
        crate::convert::chart::Grouping::PercentStacked
    } else if options.stacked {
        crate::convert::chart::Grouping::Stacked
    } else {
        crate::convert::chart::Grouping::Clustered
    }
}

/// Parse a `Chart3DBarShape` record (0x105F) into the engine's
/// [`Bar3DShape`](crate::convert::chart_3d::Bar3DShape). MS-XLS: the body is
/// exactly 2 bytes — `riser` (0 = rectangle, 1 = ellipse) then `taper`
/// (0 = prism, 1 = point at each point's maximum, 2 = point at the group
/// maximum truncated at the value). Documented tolerance: any other length
/// or an out-of-table value invalidates the record — it is ignored and the
/// group falls back to `box`. The record only applies to Bar/Column groups
/// whose substream also carries a `3D` record; everywhere else it is
/// ignored. The record is a CHART-GROUP record (it sits in the group's DAT
/// sequence), not a per-series override: several occurrences in one
/// substream mean several chart groups or a pathological file, so honouring
/// the FIRST occurrence is safe.
fn bar3d_shape_from_record(data: &[u8]) -> Option<crate::convert::chart_3d::Bar3DShape> {
    use crate::convert::chart_3d::Bar3DShape as S;
    let [riser, taper] = <[u8; 2]>::try_from(data).ok()?;
    Some(match (riser, taper) {
        (0, 0) => S::Box,
        (1, 0) => S::Cylinder,
        (0, 1) => S::Pyramid,
        (1, 1) => S::Cone,
        (0, 2) => S::PyramidToMax,
        (1, 2) => S::ConeToMax,
        _ => return None,
    })
}

/// Parse the BIFF `3D` record (0x103A) into the shared 3D camera: anRot
/// (u16@0, degrees 0..360) → `rot_y`, anElev (i16@2, −90..90) → `rot_x`,
/// pcDist (u16@4) → `perspective` (same 0..100 percent convention — an
/// approximation, documented: the two formats store related but not identical
/// values), pcHeight/pcDepth (u16@6/8) → `h_percent`/`depth_percent` when
/// non-zero, and grbit (u16@12) bit 0 = `fRightAngAxes` → `r_ang_ax`.
fn parse_3d_record(data: &[u8]) -> Option<crate::convert::chart_3d::View3D> {
    let rot = u16_at(data, 0)?;
    let elev = u16_at(data, 2)? as i16;
    let dist = u16_at(data, 4)?;
    let height = u16_at(data, 6).unwrap_or(0);
    let depth = u16_at(data, 8).unwrap_or(0);
    let grbit = u16_at(data, 12).unwrap_or(0);
    Some(crate::convert::chart_3d::View3D {
        rot_x: f64::from(elev),
        rot_y: f64::from(rot),
        h_percent: if height > 0 { f64::from(height) } else { 100.0 },
        depth_percent: if depth > 0 { f64::from(depth) } else { 100.0 },
        r_ang_ax: grbit & 0x0001 != 0,
        perspective: f64::from(dist),
    })
}

/// Everything read from one chart substream: the cached texts, the raw
/// series references, the declared plot kind, the `3D` record's camera when
/// present, and the Bar-group options for the 3D bar path.
struct ChartSubstreamRead {
    texts: Vec<String>,
    series: Vec<RawChartSeries>,
    kind: LegacyPlotKind,
    view3d: Option<crate::convert::chart_3d::View3D>,
    /// The (first) `Bar` record's group options — only consumed by the 3D
    /// bar path; the 2D path is unchanged.
    bar: Option<LegacyBarOptions>,
    /// The FIRST `Chart3DBarShape` record's shape (a chart-group
    /// record: later occurrences belong to other groups or a pathological
    /// file and are ignored — first-wins is safe). `None` ⇒ the `box`
    /// default.
    bar3d_shape: Option<crate::convert::chart_3d::Bar3DShape>,
}

/// Read one chart substream (the records after its `BOF` — already consumed —
/// up to its `EOF`) into a [`ChartSubstreamRead`]: text items, raw series
/// references, the declared plot type, the optional `3D` camera and the
/// Bar-group options. A stray `BOF` (corrupt nesting) ends the substream too.
/// `extern_data` maps an `ixti` (3D-token sheet reference) to a data-sheet
/// index. Two different plot-type records make a combination chart, reported
/// as such rather than guessed.
fn read_chart_substream(
    rr: &mut RecordReader,
    extern_data: &[Option<usize>],
) -> ChartSubstreamRead {
    let mut texts = Vec::new();
    let mut series: Vec<RawChartSeries> = Vec::new();
    let mut current: Option<RawChartSeries> = None;
    let mut plot: Option<LegacyPlotKind> = None;
    let mut view3d = None;
    let mut bar = None;
    let mut bar3d_shape = None;
    let mut bar3d_shape_seen = false;
    while let Some(record) = rr.next() {
        match record.typ {
            REC_EOF | REC_BOF => break,
            REC_CHART_SERIES => {
                if let Some(current) = current.take() {
                    series.push(current);
                }
            }
            REC_CHART_3D => {
                view3d = parse_3d_record(&record.data);
            }
            REC_CHART_3DBARSHAPE => {
                // A chart-group record: only the first occurrence counts —
                // later ones belong to other groups or a pathological file.
                // An invalid first record invalidates the shape entirely
                // (the group falls back to `box`).
                if !bar3d_shape_seen {
                    bar3d_shape_seen = true;
                    bar3d_shape = bar3d_shape_from_record(&record.data);
                }
            }
            REC_CHART_AI => {
                let current = current.get_or_insert_with(RawChartSeries::default);
                let Some(range) = chart_cell_range(&record.data, extern_data) else {
                    continue;
                };
                // The link id (BRAI `id` byte); roles are assigned later, once
                // the chart group's plot kind is final.
                if let Some(id) = record.data.first().copied() {
                    current.links.push((id, range));
                }
            }
            REC_CHART_TEXT => {
                if let Some(text) = chart_text(&record.data) {
                    texts.push(text);
                }
            }
            typ => {
                if typ == REC_CHART_BAR && bar.is_none() {
                    bar = bar_options_from_record(&record.data);
                }
                if let Some(kind) = plot_kind_from_record(typ, &record.data) {
                    plot = Some(match (plot, kind) {
                        (None, kind) => kind,
                        (Some(previous), kind) if previous == kind => previous,
                        (Some(_), _) => LegacyPlotKind::Unsupported("combination"),
                    });
                }
            }
        }
    }
    if let Some(current) = current.take() {
        series.push(current);
    }
    ChartSubstreamRead {
        texts,
        series,
        kind: plot.unwrap_or(LegacyPlotKind::Column),
        view3d,
        bar,
        bar3d_shape,
    }
}

/// Resolve raw series references against the parsed data sheets, assigning
/// each link its role per the chart group's plot `kind` (MS-XLS `BRAI`: on
/// scatter/bubble groups id 1/2/3 = horizontal values / vertical values /
/// bubble sizes; elsewhere id 1/2 = values / categories). A series whose
/// values reference is unresolvable keeps no values and is dropped by
/// [`finish_legacy_chart`] — better an absent series than invented numbers.
fn resolve_chart_series(
    raw: Vec<RawChartSeries>,
    sheets: &[Sheet],
    kind: LegacyPlotKind,
) -> Vec<LegacyChartSeries> {
    let scatter_group = kind == LegacyPlotKind::Scatter;
    let numbers = |sheets: &[Sheet], range: &ChartCellRange| -> Vec<f64> {
        chart_cells_for(sheets, range)
            .into_iter()
            .map(|cell| match cell.map(|cell| &cell.value) {
                Some(CellValue::Number(number)) => *number,
                _ => 0.0,
            })
            .collect()
    };
    raw.into_iter()
        .map(|raw| {
            let mut series = LegacyChartSeries::default();
            for (id, range) in &raw.links {
                match (id, scatter_group) {
                    (0, _) => {
                        series.name = chart_cells_for(sheets, range)
                            .first()
                            .and_then(|cell| cell.map(chart_cell_text))
                            .unwrap_or_default();
                    }
                    (1, true) => series.x_values = numbers(sheets, range),
                    (1, false) => series.values = numbers(sheets, range),
                    (2, true) => series.values = numbers(sheets, range),
                    (2, false) => {
                        series.categories = chart_cells_for(sheets, range)
                            .into_iter()
                            .map(|cell| cell.map(chart_cell_text).unwrap_or_default())
                            .collect();
                    }
                    (3, true) => {
                        series.has_size_link = true;
                        series.sizes = numbers(sheets, range);
                    }
                    // A size link is only meaningful on a scatter/bubble group.
                    (3, false) => {}
                    _ => {}
                }
            }
            series
        })
        .collect()
}

/// Emit the chart blocks of every chart substream embedded in a worksheet
/// (i.e. not declared as a standalone chart sheet — those are parsed by
/// [`parse_chart_sheet`] and skipped here via `skip_offsets`, so no chart is
/// emitted twice).
fn legacy_chart_blocks(
    stream: &[u8],
    sheets: &[Sheet],
    extern_data: &[Option<usize>],
    skip_offsets: &std::collections::BTreeSet<usize>,
) -> Vec<Block> {
    let mut out = Vec::new();
    let mut records = RecordReader::new(stream);
    loop {
        let start = records.pos;
        let Some(record) = records.next() else { break };
        if record.typ == REC_BOF
            && bof_substream(&record.data) == Some(BOF_CHART)
            && !skip_offsets.contains(&start)
        {
            let read = read_chart_substream(&mut records, extern_data);
            out.extend(finish_legacy_chart(
                &read.texts,
                resolve_chart_series(read.series, sheets, read.kind),
                read.kind,
                read.view3d,
                read.bar,
                read.bar3d_shape,
            ));
        }
    }
    out
}

/// The bold, centred paragraph carrying a chart sheet's name at the top of its
/// page (the model's `Page` has no name field, so the name is a visible block).
fn chart_sheet_heading(name: &str) -> Block {
    Block {
        kind: BlockKind::Paragraph(crate::model::Paragraph {
            style: crate::model::ParagraphStyle {
                align: Align::Center,
                ..crate::model::ParagraphStyle::default()
            },
            style_ref: None,
            runs: vec![crate::model::Inline::Run(crate::model::InlineRun {
                text: name.to_string(),
                style: CharStyle {
                    bold: true,
                    ..CharStyle::default()
                },
                source_index: None,
                width_pt: None,
            })],
        }),
        ..Block::default()
    }
}

/// Parse a standalone chart sheet: the chart substream at the BOUNDSHEET's
/// offset becomes the blocks of its own page — a heading carrying the sheet's
/// name, then the rendered chart (empty when the substream is unreadable).
fn parse_chart_sheet(
    stream: &[u8],
    bs: &BoundSheet,
    sheets: &[Sheet],
    extern_data: &[Option<usize>],
) -> Vec<Block> {
    let mut blocks = vec![chart_sheet_heading(&bs.name)];
    let mut rr = RecordReader::new(stream);
    rr.pos = bs.bof_offset;
    match rr.next() {
        // Classification already established this is a chart sheet; re-verify.
        Some(r) if r.typ == REC_BOF && bof_substream(&r.data) == Some(BOF_CHART) => {}
        _ => return blocks,
    }
    let read = read_chart_substream(&mut rr, extern_data);
    blocks.extend(finish_legacy_chart(
        &read.texts,
        resolve_chart_series(read.series, sheets, read.kind),
        read.kind,
        read.view3d,
        read.bar,
        read.bar3d_shape,
    ));
    blocks
}

/// The `dt` (substream type) field of a `BOF` record body — at offset 2 in
/// BIFF8 — identifying the substream as globals / worksheet / chart / etc.
/// `None` when the record is too short to carry one.
fn bof_substream(d: &[u8]) -> Option<u16> {
    u16_at(d, 2)
}

/// The substream kind a BOUNDSHEET's offset actually points at (the `dt` of the
/// `BOF` record found there), so a chart sheet (`BOF_CHART`) is recognised
/// instead of being parsed as an empty worksheet. `None` when the offset does
/// not land on a `BOF` record (invalid/truncated — the caller falls back to
/// the lenient worksheet path, which yields a named empty sheet).
fn bound_sheet_substream(stream: &[u8], bs: &BoundSheet) -> Option<u16> {
    let mut rr = RecordReader::new(stream);
    rr.pos = bs.bof_offset;
    let record = rr.next()?;
    (record.typ == REC_BOF).then_some(())?;
    bof_substream(&record.data)
}

/// Read the first (globals) substream and collect the workbook-level tables.
/// Stops at the globals `EOF`; returns `None` if the stream doesn't open with a
/// `BOF`.
fn parse_globals(stream: &[u8]) -> Option<Globals> {
    let mut rr = RecordReader::new(stream);
    let first = rr.next()?;
    // The workbook stream must open with a globals `BOF`. A few real producers
    // omit the substream type, so accept a missing `dt`, but reject a `BOF` that
    // explicitly declares a non-globals substream (e.g. a stray worksheet).
    if first.typ != REC_BOF || bof_substream(&first.data).is_some_and(|dt| dt != BOF_GLOBALS) {
        return None;
    }
    // BIFF8 writes version 0x0600 in the globals BOF (BIFF5/7: 0x0500); a
    // missing version keeps the BIFF8 assumption the rest of this reader makes.
    let mut g = Globals {
        biff8: u16_at(&first.data, 0).is_none_or(|vers| vers >= 0x0600),
        ..Globals::default()
    };
    while let Some(rec) = rr.next() {
        match rec.typ {
            REC_EOF => break,
            REC_SST => g.sst = parse_sst(&rec.data, &seg_breaks(&rec)),
            REC_FONT => {
                g.fonts.push(parse_font(&rec.data));
                // BIFF has no font index 4 (it is reserved); the standard fix is
                // to duplicate after index 3 so later XF font_idx values line up.
                if g.fonts.len() == 4 {
                    let dup = g.fonts[3].clone();
                    g.fonts.push(dup);
                }
            }
            REC_XF => g.xfs.push(parse_xf(&rec.data, g.biff8)),
            REC_FORMAT => {
                if let Some((id, code)) = parse_format(&rec.data, &seg_breaks(&rec), g.biff8) {
                    g.formats.insert(id, code);
                }
            }
            REC_BOUNDSHEET => {
                if let Some(bs) = parse_boundsheet(&rec.data) {
                    g.bound_sheets.push(bs);
                }
            }
            REC_PALETTE => g.palette = parse_palette(&rec.data),
            REC_SUPBOOK => g.supbooks_internal.push(parse_supbook(&rec.data)),
            REC_EXTERNSHEET => g.extern_sheets = parse_externsheet(&rec.data, &g.supbooks_internal),
            REC_NAME => {
                if let Some(name) = parse_name_record(&rec.data) {
                    g.names_raw.push(name);
                }
            }
            _ => {} // charts, drawings, etc.: skipped
        }
    }
    Some(g)
}

/// Absolute offsets where each CONTINUE-joined segment begins inside a record's
/// concatenated `data`. Empty for un-split records.
fn seg_breaks(rec: &Record) -> Vec<usize> {
    if rec.segments.is_empty() {
        return Vec::new();
    }
    let mut breaks = Vec::with_capacity(rec.segments.len().saturating_sub(1));
    let mut acc = 0usize;
    for (i, seg) in rec.segments.iter().enumerate() {
        if i > 0 {
            breaks.push(acc);
        }
        acc += seg;
    }
    breaks
}

/// A cell parsed from a worksheet substream, before it is placed into the grid.
struct ParsedCell {
    row: usize,
    col: usize,
    /// XF index for this cell (used to resolve style + number format).
    xf: u16,
    value: CellValue,
}

/// Parse one worksheet substream (from its `BOF` to the matching `EOF`) into a
/// fully-styled [`Sheet`].
fn parse_worksheet(stream: &[u8], bs: &BoundSheet, g: &Globals) -> Sheet {
    let mut sheet = Sheet {
        name: bs.name.clone(),
        ..Sheet::default()
    };

    // Seek to this sheet's BOF; a corrupt offset yields an empty (named) sheet.
    if bs.bof_offset >= stream.len() {
        return sheet;
    }
    let mut rr = RecordReader::new(stream);
    rr.pos = bs.bof_offset;
    match rr.next() {
        // A worksheet substream BOF (accept a missing/loose `dt`); a BOF that
        // explicitly declares a different substream isn't a worksheet.
        Some(r)
            if r.typ == REC_BOF && bof_substream(&r.data).is_none_or(|dt| dt == BOF_WORKSHEET) => {}
        _ => return sheet,
    }

    let mut cells: Vec<ParsedCell> = Vec::new();
    let mut col_w: std::collections::BTreeMap<usize, f64> = std::collections::BTreeMap::new();
    let mut row_h: std::collections::BTreeMap<usize, f64> = std::collections::BTreeMap::new();
    // A FORMULA whose cached result is a string is followed by a STRING record;
    // remember which cell is awaiting it.
    let mut pending_string: Option<(usize, usize, u16)> = None;

    while let Some(rec) = rr.next() {
        match rec.typ {
            REC_EOF => break,
            REC_LABELSST => {
                if let Some((row, col, xf, sst_idx)) = parse_labelsst(&rec.data) {
                    let text = g.sst.get(sst_idx).cloned().unwrap_or_default();
                    cells.push(ParsedCell {
                        row,
                        col,
                        xf,
                        value: CellValue::Text(text),
                    });
                }
            }
            REC_LABEL => {
                if let Some(pc) = parse_label(&rec.data) {
                    cells.push(pc);
                }
            }
            REC_NUMBER => {
                if let Some((row, col, xf, n)) = parse_number(&rec.data) {
                    cells.push(ParsedCell {
                        row,
                        col,
                        xf,
                        value: CellValue::Number(n),
                    });
                }
            }
            REC_RK => {
                if let Some((row, col, xf, n)) = parse_rk(&rec.data) {
                    cells.push(ParsedCell {
                        row,
                        col,
                        xf,
                        value: CellValue::Number(n),
                    });
                }
            }
            REC_MULRK => parse_mulrk(&rec.data, &mut cells),
            REC_BLANK => {
                if let Some((row, col, xf)) = parse_blank(&rec.data) {
                    cells.push(ParsedCell {
                        row,
                        col,
                        xf,
                        value: CellValue::Empty,
                    });
                }
            }
            REC_MULBLANK => parse_mulblank(&rec.data, &mut cells),
            REC_BOOLERR => {
                if let Some((row, col, xf, value)) = parse_boolerr(&rec.data) {
                    cells.push(ParsedCell {
                        row,
                        col,
                        xf,
                        value,
                    });
                }
            }
            REC_FORMULA => {
                if let Some((row, col, xf, value, awaits_string)) = parse_formula(&rec.data) {
                    if awaits_string {
                        pending_string = Some((row, col, xf));
                    } else {
                        cells.push(ParsedCell {
                            row,
                            col,
                            xf,
                            value,
                        });
                    }
                }
            }
            REC_STRING => {
                if let Some((row, col, xf)) = pending_string.take() {
                    let text = parse_string_record(&rec.data, &seg_breaks(&rec));
                    cells.push(ParsedCell {
                        row,
                        col,
                        xf,
                        value: CellValue::Text(text),
                    });
                }
            }
            REC_MERGEDCELLS => parse_mergedcells(&rec.data, &mut sheet.merges),
            REC_COLINFO => parse_colinfo(&rec.data, &mut col_w),
            REC_ROW => {
                if let Some((row, Some(h))) = parse_row(&rec.data) {
                    row_h.insert(row, h);
                }
            }
            REC_INDEX => {} // row-block index: not needed (we stream records)
            _ => {}         // drawings/charts/conditional formats/etc.: skipped
        }
    }

    sheet.rows = build_rows(&cells, &row_h, g);
    sheet.col_widths = finalize_col_widths(&col_w);
    sheet
}

// ── Cell-record parsers (each returns row/col/xf + value) ────────────────────

fn parse_labelsst(d: &[u8]) -> Option<(usize, usize, u16, usize)> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    let sst_idx = u32_at(d, 6)? as usize;
    Some((row, col, xf, sst_idx))
}

fn parse_label(d: &[u8]) -> Option<ParsedCell> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    // Legacy LABEL holds an inline BIFF8 string (16-bit count at offset 6).
    let nchars = u16_at(d, 6)? as usize;
    let wide = u8_at(d, 8)? & 0x01 != 0;
    let text = read_short_string(d.get(9..)?, nchars, wide);
    Some(ParsedCell {
        row,
        col,
        xf,
        value: CellValue::Text(text),
    })
}

fn parse_number(d: &[u8]) -> Option<(usize, usize, u16, f64)> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    let n = f64_at(d, 6)?;
    Some((row, col, xf, n))
}

fn parse_rk(d: &[u8]) -> Option<(usize, usize, u16, f64)> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    let rk = u32_at(d, 6)?;
    Some((row, col, xf, decode_rk(rk)))
}

/// `MULRK`: row, first col, then `n` `(xf, rk)` 6-byte cells, then a last-col
/// `u16`. The cell count is derived from the body length.
fn parse_mulrk(d: &[u8], out: &mut Vec<ParsedCell>) {
    let (row, first_col) = match (u16_at(d, 0), u16_at(d, 2)) {
        (Some(r), Some(c)) => (r as usize, c as usize),
        _ => return,
    };
    if d.len() < 6 {
        return;
    }
    // Trailing 2 bytes are last_col; the middle is 6 bytes per cell.
    let body = &d[4..d.len() - 2];
    let n = body.len() / 6;
    for i in 0..n {
        let base = i * 6;
        let (xf, rk) = match (u16_at(body, base), u32_at(body, base + 2)) {
            (Some(x), Some(r)) => (x, r),
            _ => break,
        };
        out.push(ParsedCell {
            row,
            col: first_col + i,
            xf,
            value: CellValue::Number(decode_rk(rk)),
        });
    }
}

fn parse_blank(d: &[u8]) -> Option<(usize, usize, u16)> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    Some((row, col, xf))
}

/// `MULBLANK`: row, first col, then `n` XF `u16`s, then last-col `u16`.
fn parse_mulblank(d: &[u8], out: &mut Vec<ParsedCell>) {
    let (row, first_col) = match (u16_at(d, 0), u16_at(d, 2)) {
        (Some(r), Some(c)) => (r as usize, c as usize),
        _ => return,
    };
    if d.len() < 6 {
        return;
    }
    let body = &d[4..d.len() - 2];
    let n = body.len() / 2;
    for i in 0..n {
        let xf = match u16_at(body, i * 2) {
            Some(v) => v,
            None => break,
        };
        out.push(ParsedCell {
            row,
            col: first_col + i,
            xf,
            value: CellValue::Empty,
        });
    }
}

/// `BOOLERR`: row, col, xf, value byte, then a flag (`0` ⇒ boolean, `1` ⇒ error).
/// Errors surface as [`CellValue::Empty`] (no error type in the model).
fn parse_boolerr(d: &[u8]) -> Option<(usize, usize, u16, CellValue)> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    let val = u8_at(d, 6)?;
    let is_err = u8_at(d, 7)? != 0;
    let value = if is_err {
        CellValue::Empty
    } else {
        CellValue::Bool(val != 0)
    };
    Some((row, col, xf, value))
}

/// `FORMULA`: row, col, xf, then an 8-byte cached result. When the trailing two
/// bytes are `0xFFFF`, the leading bytes encode the result *type*; a result type
/// of `0` means a following `STRING` record carries the text. Returns
/// `(row, col, xf, value, awaits_string)`.
fn parse_formula(d: &[u8]) -> Option<(usize, usize, u16, CellValue, bool)> {
    let row = u16_at(d, 0)? as usize;
    let col = u16_at(d, 2)? as usize;
    let xf = u16_at(d, 4)?;
    let result = d.get(6..14)?;
    // Special-value marker: result[6..8] == 0xFFFF ⇒ not a plain double.
    if u16_at(result, 6) == Some(0xFFFF) {
        return match result[0] {
            0x00 => Some((row, col, xf, CellValue::Empty, true)), // string follows
            0x01 => Some((row, col, xf, CellValue::Bool(result[2] != 0), false)),
            _ => Some((row, col, xf, CellValue::Empty, false)), // 0x02 error, 0x03 blank
        };
    }
    // Otherwise the 8 bytes are an IEEE-754 number.
    let n = f64_at(result, 0)?;
    Some((row, col, xf, CellValue::Number(n), false))
}

/// `STRING` (cached formula text): a BIFF8 string body that may span CONTINUE.
fn parse_string_record(d: &[u8], breaks: &[usize]) -> String {
    let mut cur = SstCursor::new(d, breaks);
    // BIFF8 STRING uses a u16 char count (BIFF5 used u8).
    cur.read_string().unwrap_or_default()
}

/// `MERGEDCELLS`: count `u16`, then `count` `(r0, r1, c0, c1)` quads (each `u16`).
fn parse_mergedcells(d: &[u8], out: &mut Vec<MergeRange>) {
    let count = match u16_at(d, 0) {
        Some(c) => c as usize,
        None => return,
    };
    let mut o = 2usize;
    for _ in 0..count {
        match (
            u16_at(d, o),
            u16_at(d, o + 2),
            u16_at(d, o + 4),
            u16_at(d, o + 6),
        ) {
            (Some(r0), Some(r1), Some(c0), Some(c1)) => {
                out.push(MergeRange {
                    r0: r0 as usize,
                    c0: c0 as usize,
                    r1: r1 as usize,
                    c1: c1 as usize,
                });
            }
            _ => break,
        }
        o += 8;
    }
}

/// `COLINFO`: first col, last col, width (1/256 char), … . Width converts to
/// points exactly as the XLSX importer does: `chars * 7.0`, and BIFF8 chars are
/// `width / 256`. So `points = width / 256 * 7`.
fn parse_colinfo(d: &[u8], col_w: &mut std::collections::BTreeMap<usize, f64>) {
    let (first, last, width) = match (u16_at(d, 0), u16_at(d, 2), u16_at(d, 4)) {
        (Some(f), Some(l), Some(w)) => (f as usize, l as usize, w as f64),
        _ => return,
    };
    // Guard a corrupt `last < first` or an absurd span.
    if last < first || last - first > 1 << 16 {
        return;
    }
    let pts = width / 256.0 * 7.0;
    for c in first..=last {
        col_w.insert(c, pts);
    }
}

/// `ROW`: row index, first/last col, then height in twips (low 15 bits; bit 15
/// is the "default height" flag). Returns `(row, Some(points))` when a custom
/// height is explicitly set (option-flags bit 6).
fn parse_row(d: &[u8]) -> Option<(usize, Option<f64>)> {
    let row = u16_at(d, 0)? as usize;
    let twips = (u16_at(d, 6)? & 0x7FFF) as f64;
    let flags = u16_at(d, 12).unwrap_or(0);
    let custom = flags & 0x40 != 0;
    if custom && twips > 0.0 {
        Some((row, Some(twips / 20.0)))
    } else {
        Some((row, None))
    }
}

// ── Grid assembly + styling ──────────────────────────────────────────────────

/// Lay the parsed cells out as a rectangular grid of [`SheetRow`]s, padding gaps
/// with default cells (mirroring `xlsx_sheet_model`). Applies per-row heights
/// and resolves each cell's XF into a [`SheetCell`] style + number format.
fn build_rows(
    cells: &[ParsedCell],
    row_h: &std::collections::BTreeMap<usize, f64>,
    g: &Globals,
) -> Vec<SheetRow> {
    let last_row = match (cells.iter().map(|c| c.row).max(), row_h.keys().last()) {
        (Some(c), Some(r)) => c.max(*r),
        (Some(c), None) => c,
        (None, Some(r)) => *r,
        (None, None) => return Vec::new(),
    };

    // Per-row map of col → cell, so later records overwrite earlier duplicates.
    let mut grid: Vec<std::collections::BTreeMap<usize, &ParsedCell>> =
        vec![std::collections::BTreeMap::new(); last_row + 1];
    for c in cells {
        if c.row < grid.len() {
            grid[c.row].insert(c.col, c);
        }
    }

    let mut rows = Vec::with_capacity(last_row + 1);
    for (r, row_map) in grid.iter().enumerate() {
        let cells_vec = match row_map.keys().last().copied() {
            Some(max_col) => {
                let mut v = Vec::with_capacity(max_col + 1);
                for col in 0..=max_col {
                    match row_map.get(&col) {
                        Some(pc) => v.push(materialize_cell(pc, g)),
                        None => v.push(SheetCell::default()),
                    }
                }
                v
            }
            None => Vec::new(),
        };
        rows.push(SheetRow {
            cells: cells_vec,
            height: row_h.get(&r).copied(),
        });
    }
    rows
}

/// Resolve a [`ParsedCell`]'s XF index into a fully-styled [`SheetCell`].
fn materialize_cell(pc: &ParsedCell, g: &Globals) -> SheetCell {
    let mut cell = SheetCell {
        value: pc.value.clone(),
        ..SheetCell::default()
    };

    let Some(xf) = g.xfs.get(pc.xf as usize) else {
        return cell; // unknown XF ⇒ plain cell (still valid)
    };

    // Font → CharStyle.
    if let Some(font) = g.fonts.get(xf.font_idx as usize) {
        cell.style = char_style_from_font(font, &g.palette);
    }

    cell.number_format = effective_fmt_idx(g, pc.xf).and_then(|idx| resolve_format(idx, g));
    cell.align = halign_to_model(xf.halign);
    cell.vertical_align = valign_to_model(xf.valign);
    cell.wrap = xf.wrap;

    if let Some(idx) = xf.fill_idx {
        cell.fill = resolve_color(idx, &g.palette);
    }

    // Border (a single uniform style; BIFF8 per-edge styles collapse to one
    // model border, matching the XLSX importer's single `BorderStyle`).
    if xf.has_border {
        cell.border = Some(BorderStyle {
            width: 1.0,
            color: [0.0, 0.0, 0.0],
        });
    }

    cell
}

/// Build a [`CharStyle`] from a FONT record, resolving its palette colour and
/// classifying its family via the shared [`parse_base_font`] helper so the
/// generic fallback matches the rest of the engine.
fn char_style_from_font(font: &FontRec, palette: &[[f64; 3]]) -> CharStyle {
    let family = if font.name.is_empty() {
        "Calibri".to_string()
    } else {
        font.name.clone()
    };
    let generic = parse_base_font(&family).generic;
    CharStyle {
        family,
        generic,
        size_pt: font.height_twips as f64 / 20.0,
        bold: font.bold,
        italic: font.italic,
        underline: font.underline,
        strike: font.strike,
        color: resolve_color(font.color_idx, palette),
        background: None,
        vertical_align: crate::model::VAlign::Baseline,
        ..Default::default()
    }
}

/// The format id that actually applies to a cell styled by XF `xf_idx`: the
/// XF's own `ifmt` when it is a style XF or its `fAtrNum` used-flag is set;
/// otherwise (MS-XLS XF inheritance) the `ifmt` of the nearest ancestor that
/// owns its format. The parent walk is cycle-guarded; when no ancestor owns a
/// format — broken producers that zero the used-attributes byte entirely —
/// the cell XF's own `ifmt` is used rather than dropping the format.
fn effective_fmt_idx(g: &Globals, xf_idx: u16) -> Option<u16> {
    let mut idx = xf_idx as usize;
    let mut hops = 0usize;
    loop {
        let xf = g.xfs.get(idx)?;
        if xf.is_style || xf.fmt_used {
            return Some(xf.fmt_idx);
        }
        let parent = xf.parent_xf as usize;
        if parent == idx || parent == XF_PARENT_NONE as usize || hops >= g.xfs.len() {
            break;
        }
        idx = parent;
        hops += 1;
    }
    g.xfs.get(xf_idx as usize).map(|xf| xf.fmt_idx)
}

/// Resolve a format id to its code string: a FORMAT-record override first, then
/// a built-in. `None` ⇒ "General" (no explicit code), matching the XLSX path.
fn resolve_format(fmt_idx: u16, g: &Globals) -> Option<String> {
    if let Some(code) = g.formats.get(&fmt_idx) {
        return Some(code.clone());
    }
    builtin_format(fmt_idx).map(str::to_string)
}

/// Map a BIFF horizontal-alignment code to the model's [`Align`]. Codes: 0
/// general, 1 left, 2 centre, 3 right, 4 fill, 5 justify, 6 centre-across.
/// `0` (general) ⇒ `None` (the suite's default), matching XLSX.
fn halign_to_model(code: u8) -> Option<Align> {
    match code {
        1 => Some(Align::Left),
        2 | 6 => Some(Align::Center),
        3 => Some(Align::Right),
        5 => Some(Align::Justify),
        _ => None,
    }
}

/// Map a BIFF vertical-alignment code to the model's [`CellVAlign`]. Codes: 0
/// top, 1 centre, 2 bottom, 3 justify. `2` (bottom, the spreadsheet default) ⇒
/// `None`, matching the XLSX importer's "default = bottom" convention.
fn valign_to_model(code: u8) -> Option<CellVAlign> {
    match code {
        0 => Some(CellVAlign::Top),
        1 => Some(CellVAlign::Middle),
        _ => None, // 2 = bottom (implicit default), 3 = justify ⇒ default
    }
}

/// Finalise per-column widths into a dense vec, trimming trailing zeros exactly
/// as `xlsx_sheet_model` does.
fn finalize_col_widths(col_w: &std::collections::BTreeMap<usize, f64>) -> Vec<f64> {
    let mut widths: Vec<f64> = match col_w.keys().last().copied() {
        Some(highest) => {
            let mut v = vec![0.0; highest + 1];
            for (c, w) in col_w {
                if *c < v.len() {
                    v[*c] = *w;
                }
            }
            v
        }
        None => Vec::new(),
    };
    while matches!(widths.last(), Some(w) if *w == 0.0) {
        widths.pop();
    }
    widths
}

/// Wrap the parsed sheets in a single-page, single-block [`Document`], using the
/// same A4-landscape "tabular" geometry as the XLSX importer (`flow_document` +
/// `page_geometry(PageGeom::tabular_default())`). Each standalone chart sheet
/// follows on its own page, in bound-sheet order.
fn build_document(
    sheets: Vec<Sheet>,
    images: Vec<Block>,
    resources: std::collections::BTreeMap<u64, crate::model::ImageResource>,
    chart_pages: Vec<Vec<Block>>,
) -> Document {
    // A4 landscape, 0.5in (36 pt) uniform margins — the XLSX/ODS tabular default.
    const A4_W: f64 = 595.276;
    const A4_H: f64 = 841.890;
    const MARGIN: f64 = 36.0;
    let geometry = PageGeometry {
        width: A4_H,
        height: A4_W,
        margins: Margins {
            top: MARGIN,
            right: MARGIN,
            bottom: MARGIN,
            left: MARGIN,
        },
        ..PageGeometry::default()
    };
    let block = Block {
        kind: BlockKind::Sheet(SheetBlock { sheets }),
        ..Block::default()
    };
    let mut blocks = vec![block];
    blocks.extend(images);
    let mut pages = vec![Page {
        blocks,
        absolute: false,
    }];
    pages.extend(chart_pages.into_iter().map(|blocks| Page {
        blocks,
        absolute: false,
    }));
    Document {
        sections: vec![Section {
            geometry,
            pages,
            ..Default::default()
        }],
        resources: crate::model::ResourceTable {
            images: resources,
            ..Default::default()
        },
        ..Document::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::style::Generic;

    // ── A minimal in-memory CFB builder, mirroring cfb.rs's test helper ──
    //
    // Lays out a v3 (512-byte sector) compound file holding a single regular
    // (≥ 4096-byte) stream named by the caller. That is enough to round-trip a
    // hand-built `Workbook` BIFF8 stream through `Cfb::open` + `read_stream`.

    const SIGNATURE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    const FREESECT: u32 = 0xFFFF_FFFF;
    const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
    const FATSECT: u32 = 0xFFFF_FFFD;
    const NOSTREAM: u32 = 0xFFFF_FFFF;
    const OBJ_STREAM: u8 = 2;
    const OBJ_ROOT: u8 = 5;
    const HEADER_DIFAT_OFFSET: usize = 76;
    const HEADER_DIFAT_COUNT: usize = 109;

    fn put_u16(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u32(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    fn dir_entry(
        dir: &mut [u8],
        i: usize,
        name: &str,
        obj_type: u8,
        left: u32,
        right: u32,
        child: u32,
        start: u32,
        size: u64,
    ) {
        let base = i * 128;
        let mut nlen = 0usize;
        for (k, ch) in name.encode_utf16().enumerate() {
            put_u16(dir, base + k * 2, ch);
            nlen = (k + 1) * 2;
        }
        nlen += 2;
        put_u16(dir, base + 64, nlen as u16);
        dir[base + 66] = obj_type;
        dir[base + 67] = 1;
        put_u32(dir, base + 68, left);
        put_u32(dir, base + 72, right);
        put_u32(dir, base + 76, child);
        put_u32(dir, base + 116, start);
        put_u32(dir, base + 120, (size & 0xFFFF_FFFF) as u32);
        put_u32(dir, base + 124, (size >> 32) as u32);
    }

    /// Build a CFB whose single stream `name` carries `payload`, zero-padded to a
    /// whole number of 512-byte sectors and ≥ the 4096-byte mini-stream cutoff so
    /// it lives in the regular FAT (the simplest path). The padded length is the
    /// recorded size; BIFF parsing stops at the substream `EOF` records, so the
    /// trailing zero padding is never reached.
    fn build_cfb(name: &str, payload: &[u8]) -> Vec<u8> {
        let min_len = payload.len().max(4096);
        let nsectors = min_len.div_ceil(512);
        let padded_len = nsectors * 512;
        let mut data = payload.to_vec();
        data.resize(padded_len, 0);

        // Layout: sector 0 FAT, 1 directory, then `nsectors` of stream payload.
        let stream_first = 2u32;
        let total = 2 + nsectors;
        let mut sectors = vec![[0u8; 512]; total];

        // FAT (sector 0).
        {
            let fat = &mut sectors[0];
            put_u32(fat, 0, FATSECT); // sector 0 is the FAT
            put_u32(fat, 4, ENDOFCHAIN); // sector 1 directory
            for k in 0..nsectors {
                let sec = stream_first + k as u32;
                let next = if k + 1 < nsectors {
                    sec + 1
                } else {
                    ENDOFCHAIN
                };
                put_u32(fat, sec as usize * 4, next);
            }
            for sec in total..(512 / 4) {
                put_u32(fat, sec * 4, FREESECT);
            }
        }

        // Directory (sector 1): Root (no mini stream) + the stream.
        {
            let dir = &mut sectors[1];
            dir_entry(
                dir,
                0,
                "Root Entry",
                OBJ_ROOT,
                NOSTREAM,
                NOSTREAM,
                1,
                ENDOFCHAIN,
                0,
            );
            dir_entry(
                dir,
                1,
                name,
                OBJ_STREAM,
                NOSTREAM,
                NOSTREAM,
                NOSTREAM,
                stream_first,
                padded_len as u64,
            );
        }

        // Stream payload (sectors 2..).
        for k in 0..nsectors {
            sectors[stream_first as usize + k].copy_from_slice(&data[k * 512..(k + 1) * 512]);
        }

        // Assemble + header.
        let mut bytes = vec![0u8; 512 + total * 512];
        for (i, sec) in sectors.iter().enumerate() {
            bytes[512 + i * 512..512 + (i + 1) * 512].copy_from_slice(sec);
        }
        bytes[0..8].copy_from_slice(&SIGNATURE);
        put_u16(&mut bytes, 24, 0x0003); // major version 3
        put_u16(&mut bytes, 26, 0x003E);
        put_u16(&mut bytes, 28, 0xFFFE); // byte order
        put_u16(&mut bytes, 30, 0x0009); // 512-byte sectors
        put_u16(&mut bytes, 32, 0x0006); // 64-byte mini sectors
        put_u32(&mut bytes, 44, 1); // num FAT sectors
        put_u32(&mut bytes, 48, 1); // dir start sector
        put_u32(&mut bytes, 56, 4096); // mini cutoff
        put_u32(&mut bytes, 60, ENDOFCHAIN); // mini-FAT start (none)
        put_u32(&mut bytes, 64, 0); // num mini-FAT
        put_u32(&mut bytes, 68, ENDOFCHAIN); // DIFAT start
        put_u32(&mut bytes, 72, 0); // num DIFAT
        put_u32(&mut bytes, HEADER_DIFAT_OFFSET, 0); // DIFAT[0] = FAT sector 0
        for k in 1..HEADER_DIFAT_COUNT {
            put_u32(&mut bytes, HEADER_DIFAT_OFFSET + k * 4, FREESECT);
        }
        bytes
    }

    // ── A minimal BIFF8 record-stream builder ──

    struct Biff {
        buf: Vec<u8>,
    }

    impl Biff {
        fn new() -> Self {
            Biff { buf: Vec::new() }
        }

        /// Append a record (type, length, data). Returns the byte offset of the
        /// record header (so a BOUNDSHEET can be patched to point at a BOF).
        fn rec(&mut self, typ: u16, data: &[u8]) -> usize {
            let off = self.buf.len();
            self.buf.extend_from_slice(&typ.to_le_bytes());
            self.buf
                .extend_from_slice(&(data.len() as u16).to_le_bytes());
            self.buf.extend_from_slice(data);
            off
        }

        fn bof(&mut self, dt: u16) -> usize {
            // BOF: version (u16), dt (u16), then 12 reserved bytes.
            let mut d = vec![0u8; 16];
            put_u16(&mut d, 0, 0x0600); // BIFF8
            put_u16(&mut d, 2, dt);
            self.rec(REC_BOF, &d)
        }

        fn eof(&mut self) {
            self.rec(REC_EOF, &[]);
        }

        /// Patch a previously-written BOUNDSHEET record (header at `bs_off`) so
        /// its BOF-offset field points at the current write position.
        fn patch_boundsheet_bof(&mut self, bs_off: usize) {
            let here = self.buf.len() as u32;
            let field = bs_off + 4; // skip the 4-byte record header
            self.buf[field..field + 4].copy_from_slice(&here.to_le_bytes());
        }
    }

    /// Encode a minimal BIFF8 SST holding one compressed string `s`.
    fn sst_one(s: &str) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&1u32.to_le_bytes()); // total count
        d.extend_from_slice(&1u32.to_le_bytes()); // unique count
        let bytes = s.as_bytes();
        d.extend_from_slice(&(bytes.len() as u16).to_le_bytes()); // char count
        d.push(0x00); // grbit: compressed, no rich/ext
        d.extend_from_slice(bytes);
        d
    }

    /// Encode a BOUNDSHEET pointing at `bof_offset`, named `name`, visible.
    fn boundsheet(bof_offset: u32, name: &str) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&bof_offset.to_le_bytes()); // BOF position
        d.push(0x00); // visible
        d.push(0x00); // sheet type (worksheet)
        d.push(name.len() as u8); // char count
        d.push(0x00); // compressed
        d.extend_from_slice(name.as_bytes());
        d
    }

    fn cell_header(row: u16, col: u16, xf: u16) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&row.to_le_bytes());
        d.extend_from_slice(&col.to_le_bytes());
        d.extend_from_slice(&xf.to_le_bytes());
        d
    }

    fn first_sheet(doc: &Document) -> &Sheet {
        match &doc.sections[0].pages[0].blocks[0].kind {
            BlockKind::Sheet(s) => &s.sheets[0],
            other => panic!("expected sheet block, got {other:?}"),
        }
    }

    /// Build a complete `.xls`: globals (SST["Hi"] + one BOUNDSHEET) then a
    /// worksheet substream with a LABELSST at A1 and a NUMBER at B1.
    fn build_minimal_xls() -> Vec<u8> {
        let mut b = Biff::new();
        // Globals substream.
        b.bof(BOF_GLOBALS);
        b.rec(REC_SST, &sst_one("Hi"));
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Sheet1"));
        b.eof();

        // Worksheet substream: patch the BOUNDSHEET to point here, then write it.
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        // A1 (row 0, col 0) → SST index 0 ("Hi").
        let mut labelsst = cell_header(0, 0, 0);
        labelsst.extend_from_slice(&0u32.to_le_bytes());
        b.rec(REC_LABELSST, &labelsst);
        // B1 (row 0, col 1) = 42.0.
        let mut number = cell_header(0, 1, 0);
        number.extend_from_slice(&42.0f64.to_le_bytes());
        b.rec(REC_NUMBER, &number);
        b.eof();

        build_cfb("Workbook", &b.buf)
    }

    /// Build globals (one BOUNDSHEET, no SST) + a worksheet whose body is
    /// produced by `sheet_body`, wiring the BOUNDSHEET offset automatically.
    fn build_xls_with(name: &str, sheet_body: impl FnOnce(&mut Biff)) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, name));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        sheet_body(&mut b);
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    #[test]
    fn minimal_xls_label_and_number() {
        let xls = build_minimal_xls();
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.name, "Sheet1");
        assert_eq!(sheet.rows[0].cells[0].value, CellValue::Text("Hi".into()));
        assert_eq!(sheet.rows[0].cells[1].value, CellValue::Number(42.0));
    }

    #[test]
    fn rk_integer_cell_decodes() {
        // RK with the integer flag (bit 1) set: value 100 ⇒ (100 << 2) | 0x02.
        let xls = build_xls_with("S", |b| {
            let mut rk = cell_header(2, 3, 0);
            let encoded: u32 = (100u32 << 2) | 0x02; // integer 100
            rk.extend_from_slice(&encoded.to_le_bytes());
            b.rec(REC_RK, &rk);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.rows[2].cells[3].value, CellValue::Number(100.0));
    }

    #[test]
    fn rk_div100_cell_decodes() {
        // RK integer with div-by-100: 1234 → 12.34.
        let xls = build_xls_with("S", |b| {
            let mut rk = cell_header(0, 0, 0);
            let encoded: u32 = (1234u32 << 2) | 0x02 | 0x01; // int + /100
            rk.extend_from_slice(&encoded.to_le_bytes());
            b.rec(REC_RK, &rk);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.rows[0].cells[0].value, CellValue::Number(12.34));
    }

    #[test]
    fn mergedcells_produces_range() {
        // One merge: rows 0..=1, cols 0..=2 ⇒ stored as (r0,r1,c0,c1)=(0,1,0,2).
        let xls = build_xls_with("S", |b| {
            let mut mc = Vec::new();
            mc.extend_from_slice(&1u16.to_le_bytes()); // count
            for v in [0u16, 1, 0, 2] {
                mc.extend_from_slice(&v.to_le_bytes());
            }
            b.rec(REC_MERGEDCELLS, &mc);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.merges.len(), 1);
        let m = sheet.merges[0];
        assert_eq!((m.r0, m.c0, m.r1, m.c1), (0, 0, 1, 2));
    }

    #[test]
    fn colinfo_width_converts_to_points() {
        // COLINFO width 256 (1/256ths) = 1 char = 7 pt.
        let xls = build_xls_with("S", |b| {
            let mut ci = Vec::new();
            ci.extend_from_slice(&0u16.to_le_bytes()); // first col 0
            ci.extend_from_slice(&0u16.to_le_bytes()); // last col 0
            ci.extend_from_slice(&256u16.to_le_bytes()); // width = 256/256 char
            ci.extend_from_slice(&0u16.to_le_bytes()); // xf
            ci.extend_from_slice(&0u16.to_le_bytes()); // options
            b.rec(REC_COLINFO, &ci);
            // A cell so the sheet isn't empty.
            let mut num = cell_header(0, 0, 0);
            num.extend_from_slice(&1.0f64.to_le_bytes());
            b.rec(REC_NUMBER, &num);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.col_widths, vec![7.0]);
    }

    #[test]
    fn formula_with_cached_string() {
        let xls = build_xls_with("S", |b| {
            // FORMULA at A1 whose cached result is a string (result bytes:
            // [0x00, _, _, _, _, _, 0xFF, 0xFF]).
            let mut f = cell_header(0, 0, 0);
            f.extend_from_slice(&[0x00, 0, 0, 0, 0, 0, 0xFF, 0xFF]); // 8-byte result
            f.extend_from_slice(&0u16.to_le_bytes()); // grbit
            f.extend_from_slice(&[0, 0, 0, 0]); // chn
            f.extend_from_slice(&0u16.to_le_bytes()); // formula token length
            b.rec(REC_FORMULA, &f);
            // The STRING record with the cached text.
            let mut s = Vec::new();
            s.extend_from_slice(&2u16.to_le_bytes()); // 2 chars
            s.push(0x00); // compressed
            s.extend_from_slice(b"Ok");
            b.rec(REC_STRING, &s);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.rows[0].cells[0].value, CellValue::Text("Ok".into()));
    }

    #[test]
    fn formula_with_cached_number() {
        let xls = build_xls_with("S", |b| {
            let mut f = cell_header(1, 1, 0);
            f.extend_from_slice(&7.5f64.to_le_bytes()); // plain IEEE-754 result
            f.extend_from_slice(&0u16.to_le_bytes()); // grbit
            f.extend_from_slice(&[0, 0, 0, 0]); // chn
            f.extend_from_slice(&0u16.to_le_bytes()); // token length
            b.rec(REC_FORMULA, &f);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.rows[1].cells[1].value, CellValue::Number(7.5));
    }

    #[test]
    fn mulrk_run_decodes() {
        // MULRK at row 0, cols 1..=2 with two integer RKs (10, 20).
        let xls = build_xls_with("S", |b| {
            let mut m = Vec::new();
            m.extend_from_slice(&0u16.to_le_bytes()); // row
            m.extend_from_slice(&1u16.to_le_bytes()); // first col
            for v in [10u32, 20] {
                m.extend_from_slice(&0u16.to_le_bytes()); // xf
                m.extend_from_slice(&((v << 2) | 0x02).to_le_bytes()); // int RK
            }
            m.extend_from_slice(&2u16.to_le_bytes()); // last col
            b.rec(REC_MULRK, &m);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.rows[0].cells[1].value, CellValue::Number(10.0));
        assert_eq!(sheet.rows[0].cells[2].value, CellValue::Number(20.0));
    }

    #[test]
    fn boolerr_boolean_cell() {
        let xls = build_xls_with("S", |b| {
            let mut be = cell_header(0, 0, 0);
            be.push(0x01); // value = TRUE
            be.push(0x00); // fBoolErr = 0 ⇒ boolean
            b.rec(REC_BOOLERR, &be);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        assert_eq!(sheet.rows[0].cells[0].value, CellValue::Bool(true));
    }

    #[test]
    fn xf_font_bold_maps_to_style() {
        // Globals carry a bold FONT and an XF referencing it; a NUMBER cell uses
        // that XF and must come out bold.
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        // FONT: height 240 twips (12 pt), weight 700 (bold), name "Arial".
        let mut font = Vec::new();
        font.extend_from_slice(&240u16.to_le_bytes()); // height
        font.extend_from_slice(&0u16.to_le_bytes()); // grbit
        font.extend_from_slice(&0x7FFFu16.to_le_bytes()); // colour = auto
        font.extend_from_slice(&0x02BCu16.to_le_bytes()); // weight 700
        font.extend_from_slice(&0u16.to_le_bytes()); // escapement
        font.push(0); // underline
        font.push(0); // family
        font.push(0); // charset
        font.push(0); // reserved
        font.push(b"Arial".len() as u8); // name char count
        font.push(0x00); // compressed
        font.extend_from_slice(b"Arial");
        b.rec(REC_FONT, &font);
        // XF #0 referencing font 0, fmt 0, no alignment.
        let mut xf = vec![0u8; 20];
        put_u16(&mut xf, 0, 0); // font idx
        put_u16(&mut xf, 2, 0); // fmt idx
        b.rec(REC_XF, &xf);
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "S"));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        let mut num = cell_header(0, 0, 0); // uses XF 0
        num.extend_from_slice(&3.0f64.to_le_bytes());
        b.rec(REC_NUMBER, &num);
        b.eof();
        let xls = build_cfb("Workbook", &b.buf);

        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        let cell = &sheet.rows[0].cells[0];
        assert!(cell.style.bold, "cell should be bold from its XF font");
        assert_eq!(cell.style.size_pt, 12.0);
        assert_eq!(cell.style.family, "Arial");
        assert_eq!(cell.style.generic, Generic::Sans);
    }

    #[test]
    fn book_stream_biff5_name_fallback() {
        // A workbook stored under the legacy "Book" name must still open.
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Sheet1"));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        let mut num = cell_header(0, 0, 0);
        num.extend_from_slice(&5.0f64.to_le_bytes());
        b.rec(REC_NUMBER, &num);
        b.eof();
        let xls = build_cfb("Book", &b.buf);
        let doc = xls_to_model(&xls).expect("Book stream → model");
        assert_eq!(
            first_sheet(&doc).rows[0].cells[0].value,
            CellValue::Number(5.0)
        );
    }

    #[test]
    fn biff_chart_resolves_cell_ranges_and_title() {
        let mut workbook = Biff::new();
        workbook.bof(BOF_GLOBALS);
        let sheet = workbook.rec(REC_BOUNDSHEET, &boundsheet(0, "S"));
        workbook.eof();
        workbook.patch_boundsheet_bof(sheet);
        workbook.bof(BOF_WORKSHEET);
        let values: [(u16, u16, f64); 4] = [(1, 0, 1.0), (2, 0, 2.0), (1, 1, 10.0), (2, 1, 20.0)];
        for (row, col, value) in values {
            let mut number = cell_header(row, col, 0);
            number.extend_from_slice(&value.to_le_bytes());
            workbook.rec(REC_NUMBER, &number);
        }
        workbook.eof();
        workbook.bof(BOF_CHART);
        for (kind, first_col) in [(1u8, 1u16), (2, 0)] {
            let mut ai = vec![kind, 2, 0, 0, 0, 0];
            ai.extend_from_slice(&9u16.to_le_bytes());
            ai.push(0x25);
            for value in [1u16, 2, first_col, first_col] {
                ai.extend_from_slice(&value.to_le_bytes());
            }
            workbook.rec(REC_CHART_AI, &ai);
        }
        let mut title = vec![0, 0, 6, 1];
        for unit in "Ventes".encode_utf16() {
            title.extend_from_slice(&unit.to_le_bytes());
        }
        workbook.rec(REC_CHART_TEXT, &title);
        workbook.eof();
        let doc = xls_to_model(&build_cfb("Workbook", &workbook.buf)).expect("chart workbook");
        let json = doc.to_json();
        assert!(json.contains("Ventes"), "chart title recovered: {json}");
        assert!(
            json.contains("10") && json.contains("20"),
            "chart values recovered"
        );
    }

    type XlsPart<'a> = (&'a str, &'a dyn Fn(&mut Biff));

    /// Build a workbook from ordered substreams: `globals` writes the global
    /// records (SUPBOOK, EXTERNSHEET, SST…), then each `(name, body)` part gets
    /// a BOUNDSHEET whose offset is patched to its substream automatically.
    fn build_xls_parts(globals: impl FnOnce(&mut Biff), parts: &[XlsPart<'_>]) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        globals(&mut b);
        let mut patches = Vec::with_capacity(parts.len());
        for (name, _) in parts {
            patches.push(b.rec(REC_BOUNDSHEET, &boundsheet(0, name)));
        }
        b.eof();
        for (patch, (_, body)) in patches.into_iter().zip(parts.iter()) {
            b.patch_boundsheet_bof(patch);
            body(&mut b);
        }
        build_cfb("Workbook", &b.buf)
    }

    /// A NUMBER cell record body at (row, col) with the default XF.
    fn number_cell(row: u16, col: u16, value: f64) -> Vec<u8> {
        let mut num = cell_header(row, col, 0);
        num.extend_from_slice(&value.to_le_bytes());
        num
    }

    /// An internal (self-referential) SUPBOOK record body for `ctab` sheets.
    fn supbook_internal(ctab: u16) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&ctab.to_le_bytes());
        d.extend_from_slice(&0x0401u16.to_le_bytes());
        d
    }

    /// An EXTERNSHEET record body: one XTI per entry of `tabs`, each pointing
    /// at SUPBOOK 0 with iTabFirst = iTabLast = the given bound-sheet index.
    fn externsheet_to_tabs(tabs: &[u16]) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&(tabs.len() as u16).to_le_bytes());
        for tab in tabs {
            d.extend_from_slice(&0u16.to_le_bytes()); // iSupBook
            d.extend_from_slice(&tab.to_le_bytes()); // iTabFirst
            d.extend_from_slice(&tab.to_le_bytes()); // iTabLast
        }
        d
    }

    /// A chart AI record body linking `kind` (0 name, 1 values, 2 categories)
    /// to a `tArea3d` (0x3B) range over rows r0..=r1 of a single column `col`,
    /// on the sheet that EXTERNSHEET entry `ixti` resolves to.
    fn chart_ai_area3d(kind: u8, ixti: u16, r0: u16, r1: u16, col: u16) -> Vec<u8> {
        let mut ai = vec![kind, 2, 0, 0, 0, 0];
        ai.extend_from_slice(&11u16.to_le_bytes()); // formula byte length
        ai.push(0x3B); // tArea3d
        ai.extend_from_slice(&ixti.to_le_bytes());
        for v in [r0, r1, col, col] {
            ai.extend_from_slice(&v.to_le_bytes());
        }
        ai
    }

    /// A chart TEXT record body holding `text` (UTF-16LE).
    fn chart_text_record(text: &str) -> Vec<u8> {
        let mut d = vec![0, 0, text.len() as u8, 1];
        for unit in text.encode_utf16() {
            d.extend_from_slice(&unit.to_le_bytes());
        }
        d
    }

    /// A chart AI record body linking `kind` to a 2D `tArea` (0x25) range over
    /// rows r0..=r1 of a single column `col` (implicit sheet, like the
    /// pre-existing chart test).
    fn chart_ai_area2d(kind: u8, r0: u16, r1: u16, col: u16) -> Vec<u8> {
        let mut ai = vec![kind, 2, 0, 0, 0, 0];
        ai.extend_from_slice(&9u16.to_le_bytes()); // formula byte length
        ai.push(0x25); // tArea
        for v in [r0, r1, col, col] {
            ai.extend_from_slice(&v.to_le_bytes());
        }
        ai
    }

    /// A `Bar` (0x1017) record body: pcOverlap, pcGap, then flags whose bit 0
    /// is `fTranspose` (0 = vertical columns, 1 = horizontal bars).
    fn bar_record(ftranspose: u16) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&0i16.to_le_bytes()); // pcOverlap
        d.extend_from_slice(&0u16.to_le_bytes()); // pcGap
        d.extend_from_slice(&ftranspose.to_le_bytes());
        d
    }

    /// Workbook with one "Data" worksheet (A1:A3 = 10/20/30, B1:B3 = 1/2/3)
    /// and an embedded (undeclared) chart substream holding `chart_records`
    /// followed by values/categories AI records and a title.
    fn embedded_chart_workbook(chart_records: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(bs);
        b.bof(BOF_WORKSHEET);
        for (row, value) in [(0u16, 10.0f64), (1, 20.0), (2, 30.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 0, value));
        }
        for (row, value) in [(0u16, 1.0f64), (1, 2.0), (2, 3.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 1, value));
        }
        b.eof();
        b.bof(BOF_CHART);
        for (typ, data) in chart_records {
            b.rec(*typ, data);
        }
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 2, 0)); // values: A1:A3
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 2, 1)); // categories: B1:B3
        b.rec(REC_CHART_TEXT, &chart_text_record("T"));
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// A chart workbook with TWO series (values A1:A3 = 10/20/30 and B1:B3 =
    /// 40/50/60, shared categories C1:C3 = 1/2/3) — the minimum real surface
    /// mesh (2 depth rows × 3 columns).
    fn embedded_surface_workbook(chart_records: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(bs);
        b.bof(BOF_WORKSHEET);
        for (row, value) in [(0u16, 10.0f64), (1, 20.0), (2, 30.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 0, value));
        }
        for (row, value) in [(0u16, 40.0f64), (1, 50.0), (2, 60.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 1, value));
        }
        for (row, value) in [(0u16, 1.0f64), (1, 2.0), (2, 3.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 2, value));
        }
        b.eof();
        b.bof(BOF_CHART);
        for (typ, data) in chart_records {
            b.rec(*typ, data);
        }
        b.rec(REC_CHART_SERIES, &[]);
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 2, 0)); // s1 values A1:A3
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 2, 2)); // s1 cats C1:C3
        b.rec(REC_CHART_SERIES, &[]);
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 2, 1)); // s2 values B1:B3
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 2, 2)); // s2 cats C1:C3
        b.rec(REC_CHART_TEXT, &chart_text_record("T"));
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// Concatenate every paragraph's text in `blocks` (the explicit chart
    /// signal, when present, is found here).
    fn blocks_paragraph_text(blocks: &[Block]) -> String {
        let mut out = String::new();
        for b in blocks {
            if let BlockKind::Paragraph(p) = &b.kind {
                out.push_str(&paragraph_text(p));
                out.push('\n');
            }
        }
        out
    }

    /// Every `Shape` in `blocks` (the vector chart rendering).
    fn shapes_of(blocks: &[Block]) -> Vec<&crate::model::Shape> {
        blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BlockKind::Shape(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    /// The (width, height) span of a shape's segment endpoints (canvas Y-up).
    fn shape_extent(s: &crate::model::Shape) -> Option<(f64, f64)> {
        use crate::content::vector::PathSeg;
        let (mut xmin, mut ymin) = (f64::INFINITY, f64::INFINITY);
        let (mut xmax, mut ymax) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for seg in &s.segments {
            let (x, y) = match seg {
                PathSeg::Move(x, y) | PathSeg::Line(x, y) => (*x, *y),
                PathSeg::Cubic(_, _, _, _, x, y) => (*x, *y),
                PathSeg::Close => continue,
            };
            xmin = xmin.min(x);
            xmax = xmax.max(x);
            ymin = ymin.min(y);
            ymax = ymax.max(y);
        }
        (xmax >= xmin).then_some((xmax - xmin, ymax - ymin))
    }

    #[test]
    fn plot_kind_mapping_covers_biff_plot_records() {
        // Bar with fTranspose=0 ⇒ columns; fTranspose=1 ⇒ horizontal bars;
        // Line/Pie/Area/Scatter/Radar/RadarArea map to their renderable kinds;
        // Surface and a truncated record stay explicitly unsupported;
        // non-plot records yield None.
        assert_eq!(
            plot_kind_from_record(REC_CHART_BAR, &bar_record(0)),
            Some(LegacyPlotKind::Column)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_BAR, &bar_record(1)),
            Some(LegacyPlotKind::Bar)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_LINE, &[]),
            Some(LegacyPlotKind::Line)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_PIE, &[]),
            Some(LegacyPlotKind::Pie)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_AREA, &[]),
            Some(LegacyPlotKind::Area)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_SCATTER, &[]),
            Some(LegacyPlotKind::Scatter)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_RADAR, &[]),
            Some(LegacyPlotKind::Radar)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_SURF, &[]),
            Some(LegacyPlotKind::Surface { filled: false })
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_SURF, &[1, 0]),
            Some(LegacyPlotKind::Surface { filled: true }),
            "fFillSurface = bit 0 of the Surf grbit"
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_RADARAREA, &[]),
            Some(LegacyPlotKind::RadarArea)
        );
        assert_eq!(
            plot_kind_from_record(REC_CHART_BAR, &[0, 0]),
            Some(LegacyPlotKind::Unsupported("unknown"))
        );
        assert_eq!(plot_kind_from_record(REC_CHART_AI, &[]), None);
    }

    #[test]
    fn column_chart_without_plot_record_still_renders() {
        // No plot-type record at all: the historical default (columns) holds.
        let doc = xls_to_model(&embedded_chart_workbook(&[])).expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Shape(_))),
            "vector bars rendered"
        );
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data table present"
        );
    }

    #[test]
    fn bar_record_with_ftranspose_zero_renders_columns() {
        // Bar record, fTranspose=0 ⇒ genuine column chart: rendered as before.
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_BAR, bar_record(0))]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Shape(_))),
            "columns still rendered"
        );
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data table present"
        );
    }

    #[test]
    fn column_geometry_is_vertical_bars() {
        // The default/column rendering: filled rectangles taller than wide.
        let doc = xls_to_model(&embedded_chart_workbook(&[])).expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let bars: Vec<(f64, f64)> = shapes_of(blocks)
            .iter()
            .filter(|s| s.fill.is_some())
            .filter_map(|s| shape_extent(s))
            .collect();
        assert!(
            bars.iter().any(|(w, h)| h > w),
            "vertical bars are taller than wide: {bars:?}"
        );
    }

    #[test]
    fn bar_chart_ftranspose_renders_horizontal_bars() {
        // Bar record, fTranspose=1 ⇒ genuine horizontal-bar rendering (wide
        // rectangles), not the fallback and not vertical columns.
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_BAR, bar_record(1))]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(
            !blocks_paragraph_text(blocks).contains("not rendered"),
            "rendered, no fallback signal"
        );
        let bars: Vec<(f64, f64)> = shapes_of(blocks)
            .iter()
            .filter(|s| s.fill.is_some())
            .filter_map(|s| shape_extent(s))
            .collect();
        assert!(
            bars.iter().any(|(w, h)| *w > 2.0 * *h),
            "horizontal bars are wider than tall: {bars:?}"
        );
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data table still present"
        );
    }

    #[test]
    fn line_chart_sheet_renders_polyline() {
        // Chart sheet "C" declaring a Line plot, 3D-referencing S2: a real
        // polyline + point markers, with the multi-sheet resolution intact.
        let s1 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 111.0));
            b.rec(REC_NUMBER, &number_cell(0, 1, 1.0));
            b.eof();
        };
        let s2 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 222.0));
            b.rec(REC_NUMBER, &number_cell(0, 1, 1.0));
            b.eof();
        };
        let chart = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_LINE, &[]);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 0, 0, 0, 0)); // values S2!A1
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 0, 0, 0, 1)); // categories S2!B1
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(3));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[1]));
            },
            &[("S1", &s1), ("S2", &s2), ("C", &chart)],
        );
        let doc = xls_to_model(&xls).expect("line chart sheet");
        let chart_page = &doc.sections[0].pages[1];
        assert!(
            !blocks_paragraph_text(&chart_page.blocks).contains("not rendered"),
            "rendered, no fallback signal"
        );
        let shapes = shapes_of(&chart_page.blocks);
        // The polyline: unfilled, stroked, Move + Line segments (≥ 3 points is
        // not required here — a single point value still draws the marker).
        assert!(
            shapes
                .iter()
                .any(|s| s.fill.is_none() && s.stroke.is_some() && !s.segments.is_empty()),
            "a stroked polyline: {} shapes",
            shapes.len()
        );
        let table = chart_page
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Table(t) => Some(t),
                _ => None,
            })
            .expect("data table");
        let data = table_text(table);
        assert!(data.contains("222"), "values come from S2: {data}");
        assert!(!data.contains("111"), "S1 values must not leak in: {data}");
    }

    #[test]
    fn area_chart_renders_filled_region() {
        // Area: a filled, closed region (Move + 4 Lines + Close for 3 points)
        // under the polyline — distinct from a bar rectangle (5 segments).
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_AREA, Vec::new())]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let shapes = shapes_of(blocks);
        assert!(
            shapes.iter().any(|s| {
                s.fill.is_some()
                    && s.stroke.is_some()
                    && s.segments.len() == 6
                    && matches!(
                        s.segments.last(),
                        Some(crate::content::vector::PathSeg::Close)
                    )
            }),
            "filled closed area region: {} shapes",
            shapes.len()
        );
    }

    #[test]
    fn scatter_chart_renders_point_markers() {
        // Scatter: one 5×5 marker square per data point, no bars, no polyline.
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_SCATTER, Vec::new())]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let shapes = shapes_of(blocks);
        let markers = shapes
            .iter()
            .filter(|s| {
                s.fill.is_some()
                    && shape_extent(s)
                        .is_some_and(|(w, h)| (w - 5.0).abs() < 0.01 && (h - 5.0).abs() < 0.01)
            })
            .count();
        assert_eq!(markers, 3, "one marker per data point");
        assert!(
            !shapes
                .iter()
                .any(|s| s.fill.is_none() && s.segments.len() >= 3),
            "no polyline in a scatter chart"
        );
    }

    #[test]
    fn radar_chart_renders_spokes_and_polygon() {
        // Radar: spokes radiating from one common centre point (3 categories),
        // plus the series' filled closed polygon.
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_RADAR, Vec::new())]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let shapes = shapes_of(blocks);
        // Count how many 2-segment line shapes share their Move origin.
        let mut origins: Vec<(f64, f64)> = Vec::new();
        for s in &shapes {
            if s.segments.len() == 2 {
                if let crate::content::vector::PathSeg::Move(x, y) = s.segments[0] {
                    origins.push((x, y));
                }
            }
        }
        let spokes = origins.iter().any(|origin| {
            origins
                .iter()
                .filter(|o| (o.0 - origin.0).abs() < 0.01 && (o.1 - origin.1).abs() < 0.01)
                .count()
                >= 3
        });
        assert!(spokes, "≥3 spokes from a common centre: {origins:?}");
        assert!(
            shapes.iter().any(|s| {
                s.fill.is_none()
                    && s.stroke.is_some()
                    && s.segments.len() == 4
                    && matches!(
                        s.segments.last(),
                        Some(crate::content::vector::PathSeg::Close)
                    )
            }),
            "standard radar: closed series OUTLINE, no fill"
        );
        assert!(
            !shapes.iter().any(|s| {
                s.fill.is_some()
                    && s.segments.len() == 4
                    && matches!(
                        s.segments.last(),
                        Some(crate::content::vector::PathSeg::Close)
                    )
            }),
            "standard radar: NO filled series polygon"
        );
    }

    #[test]
    fn radar_area_chart_renders_filled_polygon() {
        // RadarArea (0x1038): same radar scaffold, but the series polygon is
        // FILLED (lightened series colour) and outlined.
        let doc = xls_to_model(&embedded_chart_workbook(&[(
            REC_CHART_RADARAREA,
            Vec::new(),
        )]))
        .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let shapes = shapes_of(blocks);
        // The series polygon: filled, closed (grid rings are unfilled).
        let polygon = shapes
            .iter()
            .find(|s| {
                s.fill.is_some()
                    && s.segments.len() == 4
                    && matches!(
                        s.segments.last(),
                        Some(crate::content::vector::PathSeg::Close)
                    )
            })
            .expect("series polygon");
        assert!(polygon.fill.is_some(), "RadarArea fills the series polygon");
        // Spokes still radiate from a common centre (3 categories).
        let mut origins: Vec<(f64, f64)> = Vec::new();
        for s in &shapes {
            if s.segments.len() == 2 {
                if let crate::content::vector::PathSeg::Move(x, y) = s.segments[0] {
                    origins.push((x, y));
                }
            }
        }
        let spokes = origins.iter().any(|origin| {
            origins
                .iter()
                .filter(|o| (o.0 - origin.0).abs() < 0.01 && (o.1 - origin.1).abs() < 0.01)
                .count()
                >= 3
        });
        assert!(spokes, "≥3 spokes from a common centre: {origins:?}");
        // The accessible data table is preserved.
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data table preserved"
        );
    }

    #[test]
    fn pie_chart_renders_arc_wedges() {
        // Pie: one filled wedge per value; wedges are drawn with cubic-Bézier
        // arc segments — unique among the renderers.
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_PIE, Vec::new())]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let wedges = shapes_of(blocks)
            .iter()
            .filter(|s| {
                s.fill.is_some()
                    && s.segments
                        .iter()
                        .any(|seg| matches!(seg, crate::content::vector::PathSeg::Cubic(..)))
            })
            .count();
        assert_eq!(wedges, 3, "one arc wedge per value");
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data table still present"
        );
    }

    #[test]
    fn surface_chart_keeps_explicit_fallback() {
        // Surface (0x1037) with a SINGLE series: a 1×n matrix has no mesh —
        // the explicit fallback (signal + data table) remains, never a fake
        // rendering. (A real ≥2×2 mesh renders natively, see below.)
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_SURF, Vec::new())]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(
            !blocks.iter().any(|b| matches!(b.kind, BlockKind::Shape(_))),
            "no fake rendering"
        );
        let text = blocks_paragraph_text(blocks);
        assert!(
            text.contains("Surface chart"),
            "signal names the type: {text}"
        );
        assert!(text.contains("not rendered"), "explicit signal: {text}");
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data preserved as a table"
        );
    }

    /// Large filled shapes (mesh quads — not legend/scale swatches, not the
    /// flat grey walls: the Z-band ramp colours are blue).
    fn filled_quads_of(blocks: &[Block]) -> Vec<&crate::model::Shape> {
        shapes_of(blocks)
            .into_iter()
            .filter(|s| {
                s.fill.is_some_and(|f| (f[2] - f[0]).abs() > 0.05)
                    && shape_extent(s).is_some_and(|(w, h)| w > 12.0 && h > 12.0)
            })
            .collect()
    }

    #[test]
    fn surface_native_filled_from_surf_record() {
        // A real 2×3 mesh with fFillSurface = 1 ⇒ native filled quads.
        let doc = xls_to_model(&embedded_surface_workbook(&[(REC_CHART_SURF, vec![1, 0])]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let text = blocks_paragraph_text(blocks);
        assert!(!text.contains("not rendered"), "rendered natively: {text}");
        // (2−1)·(3−1) = 2 mesh cells.
        assert_eq!(filled_quads_of(blocks).len(), 2, "two mesh quads");
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "data table preserved"
        );
    }

    #[test]
    fn surface_wireframe_when_fill_bit_clear() {
        // fFillSurface = 0 ⇒ wireframe: mesh strokes, no filled quads.
        let doc = xls_to_model(&embedded_surface_workbook(&[(REC_CHART_SURF, vec![0, 0])]))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(filled_quads_of(blocks).is_empty(), "wireframe: no fills");
        let wires = shapes_of(blocks)
            .iter()
            .filter(|s| s.fill.is_none() && s.stroke.is_some() && s.segments.len() == 5)
            .count();
        assert_eq!(wires, 2, "two wireframe cells");
    }

    #[test]
    fn record_3d_maps_to_view3d() {
        // MS-XLS `3D` record layout: anRot, anElev, pcDist, pcHeight, pcDepth,
        // pcGap, grbit(fRightAngAxes = bit 0).
        let mut d = Vec::new();
        d.extend(90u16.to_le_bytes()); // anRot
        d.extend((-10i16).to_le_bytes()); // anElev
        d.extend(50u16.to_le_bytes()); // pcDist
        d.extend(0u16.to_le_bytes()); // pcHeight (absent ⇒ default)
        d.extend(0u16.to_le_bytes()); // pcDepth
        d.extend(0u16.to_le_bytes()); // pcGap
        d.extend(1u16.to_le_bytes()); // grbit: fRightAngAxes
        let v = parse_3d_record(&d).expect("3D record parses");
        assert_eq!(v.rot_y, 90.0);
        assert_eq!(v.rot_x, -10.0);
        assert_eq!(v.perspective, 50.0);
        assert!(v.r_ang_ax);
        assert_eq!(v.h_percent, 100.0, "pcHeight 0 ⇒ default");
        assert_eq!(v.depth_percent, 100.0, "pcDepth 0 ⇒ default");
        assert!(parse_3d_record(&d[..4]).is_none(), "truncated ⇒ no view");
    }

    #[test]
    fn surface_3d_record_drives_the_view() {
        // A workbook with the `3D` record (top view, anElev = 90) still
        // renders natively — the camera is honoured, nothing panics.
        let mut d3 = Vec::new();
        d3.extend(0u16.to_le_bytes()); // anRot
        d3.extend(90i16.to_le_bytes()); // anElev = top view
        d3.extend(0u16.to_le_bytes()); // pcDist
        d3.extend([0; 8]); // pcHeight/pcDepth/pcGap/grbit
        let doc = xls_to_model(&embedded_surface_workbook(&[
            (REC_CHART_SURF, vec![1, 0]),
            (REC_CHART_3D, d3),
        ]))
        .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let text = blocks_paragraph_text(blocks);
        assert!(!text.contains("not rendered"), "rendered natively: {text}");
        assert!(
            !shapes_of(blocks).is_empty(),
            "mesh geometry present under the declared view"
        );
    }

    // ── 3D bar/column groups: Bar record + 3D record + Chart3DBarShape ──

    /// A realistic `3D` record body: anRot = 20°, anElev = 15°, pcDist = 30 —
    /// the same camera as the OOXML defaults.
    fn chart_3d_record() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend(20u16.to_le_bytes()); // anRot
        d.extend(15i16.to_le_bytes()); // anElev
        d.extend(30u16.to_le_bytes()); // pcDist
        d.extend([0; 8]); // pcHeight/pcDepth/pcGap/grbit
        d
    }

    /// An orthographic, axis-aligned `3D` record body (anRot = 0, anElev =
    /// 15°, pcDist = 0): with no rotation about the value axis, points at the
    /// same world height project to the same canvas y regardless of their
    /// category slot — what the stack-height comparisons need.
    fn chart_3d_record_ortho() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend(0u16.to_le_bytes()); // anRot
        d.extend(15i16.to_le_bytes()); // anElev
        d.extend(0u16.to_le_bytes()); // pcDist = orthographic
        d.extend([0; 8]); // pcHeight/pcDepth/pcGap/grbit
        d
    }

    /// A full `Bar` record body: pcOverlap (i16), pcGap (u16), then flags
    /// (bit 0 = fTranspose, bit 1 = fStacked, bit 2 = f100).
    fn bar_record_full(pc_overlap: i16, pc_gap: u16, flags: u16) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&pc_overlap.to_le_bytes());
        d.extend_from_slice(&pc_gap.to_le_bytes());
        d.extend_from_slice(&flags.to_le_bytes());
        d
    }

    /// Filled shapes carrying a series colour (chromatic — walls are flat
    /// greys) and large enough to be a data face (legend swatches are 8×8).
    fn bar3d_data_faces(blocks: &[Block]) -> Vec<&crate::model::Shape> {
        shapes_of(blocks)
            .into_iter()
            .filter(|s| {
                s.fill.is_some_and(|f| {
                    (f[0] - f[1]).abs() > 0.03
                        || (f[1] - f[2]).abs() > 0.03
                        || (f[0] - f[2]).abs() > 0.03
                }) && shape_extent(s).is_some_and(|(w, h)| w > 9.0 || h > 9.0)
            })
            .collect()
    }

    /// Every segment END point of `shapes` (curve control points excluded).
    fn face_points(shapes: &[&crate::model::Shape]) -> Vec<(f64, f64)> {
        use crate::content::vector::PathSeg;
        let mut pts = Vec::new();
        for s in shapes {
            for seg in &s.segments {
                match seg {
                    PathSeg::Move(x, y) | PathSeg::Line(x, y) | PathSeg::Cubic(.., x, y) => {
                        pts.push((*x, *y))
                    }
                    PathSeg::Close => {}
                }
            }
        }
        pts
    }

    /// The x-width of the point band within ±(18 % of the height + 2 pt) of
    /// an extreme — the silhouette width at that end (generous enough to
    /// capture both ellipse tangent points of a cone/cylinder section).
    fn band_x_width(pts: &[(f64, f64)], top: bool) -> f64 {
        let ymin = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let ymax = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        let band = (ymax - ymin) * 0.18 + 2.0;
        let edge = if top { ymax } else { ymin };
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(x, y) in pts {
            if (y - edge).abs() <= band {
                lo = lo.min(x);
                hi = hi.max(x);
            }
        }
        if lo > hi {
            0.0
        } else {
            hi - lo
        }
    }

    /// Silhouette top/bottom x-width ratio of the LEFT bar of a 2-category
    /// chart (the short bar, value 60 against the axis max 100): < 0.2 ⇒ the
    /// bar converges (cone/pyramid), > 0.85 ⇒ straight sides (box/cylinder),
    /// in between ⇒ a truncated point (`…ToMax` frustum). The silhouette is
    /// the left bar's FRONT face (box/pyramid) or lateral tube (cone/
    /// cylinder) — the one filled with the pure series colour, never the
    /// lightened caps or shaded side faces — measured in its own y-bands so
    /// the projection's slant does not pollute the widths.
    fn left_bar_taper_ratio(blocks: &[Block]) -> f64 {
        let faces = bar3d_data_faces(blocks);
        let pts = face_points(&faces);
        if pts.is_empty() {
            return 0.0;
        }
        let xmin = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let xmax = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        let mid = (xmin + xmax) / 2.0;
        let series0 = crate::convert::chart::series_color(0);
        let pure = |s: &&crate::model::Shape| {
            s.fill
                .is_some_and(|f| f.iter().zip(series0).all(|(a, b)| (a - b).abs() < 1e-9))
        };
        let centroid_x = |s: &crate::model::Shape| {
            let p = face_points(&[s]);
            (!p.is_empty()).then(|| p.iter().map(|q| q.0).sum::<f64>() / p.len() as f64)
        };
        // Prefer the pure-colour silhouette of the left bar; fall back to the
        // left faces' tallest shape if the renderer changed its colouring.
        let silhouette = faces
            .iter()
            .copied()
            .filter(|s| pure(s) && centroid_x(s).is_some_and(|cx| cx <= mid))
            .max_by(|a, b| {
                let ya = shape_extent(a).map(|e| e.1).unwrap_or(0.0);
                let yb = shape_extent(b).map(|e| e.1).unwrap_or(0.0);
                ya.total_cmp(&yb)
            })
            .or_else(|| {
                faces
                    .iter()
                    .copied()
                    .filter(|s| centroid_x(s).is_some_and(|cx| cx <= mid))
                    .max_by(|a, b| {
                        let ya = shape_extent(a).map(|e| e.1).unwrap_or(0.0);
                        let yb = shape_extent(b).map(|e| e.1).unwrap_or(0.0);
                        ya.total_cmp(&yb)
                    })
            });
        let Some(silhouette) = silhouette else {
            return 0.0;
        };
        let spts = face_points(&[silhouette]);
        band_x_width(&spts, true) / band_x_width(&spts, false).max(f64::MIN_POSITIVE)
    }

    /// Whether any data face is drawn with curved (cubic-Bézier) segments —
    /// the elliptical silhouettes of cylinders and cones.
    fn data_faces_have_curves(blocks: &[Block]) -> bool {
        bar3d_data_faces(blocks).iter().any(|s| {
            s.segments
                .iter()
                .any(|seg| matches!(seg, crate::content::vector::PathSeg::Cubic(..)))
        })
    }

    /// Single-series, two-category workbook: A1:A2 = 60/100 (a shorter bar —
    /// tall enough that its top band is measurable next to the depth tilt —
    /// and the axis-max bar, so a `…ToMax` truncation is visible on the
    /// short one), categories B1:B2 = 1/2, an embedded Bar-group chart with
    /// the given Bar record, a `3D` record, and an optional Chart3DBarShape.
    fn bar3d_taper_workbook(bar: Vec<u8>, shape: Option<Vec<u8>>) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(bs);
        b.bof(BOF_WORKSHEET);
        for (row, value) in [(0u16, 60.0f64), (1, 100.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 0, value));
        }
        for (row, value) in [(0u16, 1.0f64), (1, 2.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 1, value));
        }
        b.eof();
        b.bof(BOF_CHART);
        // Real record order (MS-XLS grammar): the group's DAT sequence is
        // DataFormat [Chart3DBarShape] [Bar], and the Chart3d record comes
        // AFTER the group and series records.
        if let Some(shape) = shape {
            b.rec(REC_CHART_3DBARSHAPE, &shape);
        }
        b.rec(REC_CHART_BAR, &bar);
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 1, 0)); // values: A1:A2
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 1, 1)); // categories: B1:B2
        b.rec(REC_CHART_TEXT, &chart_text_record("T"));
        b.rec(REC_CHART_3D, &chart_3d_record());
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// Two-series, two-category workbook for grouping tests: S1 = A1:A2,
    /// S2 = B1:B2, shared categories C1:C2, an embedded Bar-group chart with
    /// the given Bar record and a `3D` record (orthographic and axis-aligned
    /// when `ortho`, so stack heights compare exactly; the realistic
    /// rotated/perspective camera otherwise).
    fn bar3d_two_series_workbook(
        bar: Vec<u8>,
        s1: (f64, f64),
        s2: (f64, f64),
        ortho: bool,
    ) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(bs);
        b.bof(BOF_WORKSHEET);
        for (row, value) in [(0u16, s1.0), (1, s1.1)] {
            b.rec(REC_NUMBER, &number_cell(row, 0, value));
        }
        for (row, value) in [(0u16, s2.0), (1, s2.1)] {
            b.rec(REC_NUMBER, &number_cell(row, 1, value));
        }
        for (row, value) in [(0u16, 1.0f64), (1, 2.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 2, value));
        }
        b.eof();
        b.bof(BOF_CHART);
        // Real record order: Bar in the group's DAT sequence, Chart3d after
        // the group and series records.
        b.rec(REC_CHART_BAR, &bar);
        b.rec(REC_CHART_SERIES, &[]);
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 1, 0)); // s1 values A1:A2
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 1, 2)); // s1 cats C1:C2
        b.rec(REC_CHART_SERIES, &[]);
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 1, 1)); // s2 values B1:B2
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 1, 2)); // s2 cats C1:C2
        b.rec(REC_CHART_TEXT, &chart_text_record("T"));
        b.rec(
            REC_CHART_3D,
            &if ortho {
                chart_3d_record_ortho()
            } else {
                chart_3d_record()
            },
        );
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// Two-series workbook (S1 10/20, S2 10/40 — per-category sums 20 and
    /// 60, so a plain stacked chart has unequal stack tops while
    /// percent-stacked equalises them) under the orthographic camera.
    fn bar3d_grouping_workbook(bar: Vec<u8>) -> Vec<u8> {
        bar3d_two_series_workbook(bar, (10.0, 20.0), (10.0, 40.0), true)
    }

    /// Data faces of the SECOND series (orange fills: red channel well above
    /// blue), used to tell the two series apart in a rendering.
    fn series1_faces(blocks: &[Block]) -> Vec<&crate::model::Shape> {
        bar3d_data_faces(blocks)
            .into_iter()
            .filter(|s| s.fill.is_some_and(|f| f[0] > f[2] + 0.1))
            .collect()
    }

    /// Data faces of the FIRST series (blue fills: blue channel well above
    /// red).
    fn series0_faces(blocks: &[Block]) -> Vec<&crate::model::Shape> {
        bar3d_data_faces(blocks)
            .into_iter()
            .filter(|s| s.fill.is_some_and(|f| f[2] > f[0] + 0.1))
            .collect()
    }

    /// The lowest canvas y among the end points of `shapes`.
    fn points_ymin(shapes: &[&crate::model::Shape]) -> f64 {
        face_points(shapes)
            .into_iter()
            .map(|p| p.1)
            .fold(f64::INFINITY, f64::min)
    }

    #[test]
    fn chart3dbarshape_record_maps_all_six_shapes() {
        // MS-XLS `Chart3DBarShape` (0x105F): exactly 2 bytes — riser
        // (0 = rectangle, 1 = ellipse), taper (0 = prism, 1 = point at each
        // point's value, 2 = point at the group max truncated at the value).
        use crate::convert::chart_3d::Bar3DShape as S;
        let cases: [([u8; 2], S); 6] = [
            ([0, 0], S::Box),
            ([1, 0], S::Cylinder),
            ([0, 1], S::Pyramid),
            ([1, 1], S::Cone),
            ([0, 2], S::PyramidToMax),
            ([1, 2], S::ConeToMax),
        ];
        for (bytes, expected) in cases {
            assert_eq!(
                bar3d_shape_from_record(&bytes),
                Some(expected),
                "riser/taper {bytes:?}"
            );
        }
        // Documented tolerance: a record that is not exactly 2 bytes, or
        // carries an out-of-table riser/taper, is IGNORED (None ⇒ the group
        // falls back to `box`).
        assert_eq!(bar3d_shape_from_record(&[]), None, "empty record");
        assert_eq!(bar3d_shape_from_record(&[1]), None, "truncated record");
        assert_eq!(bar3d_shape_from_record(&[0, 0, 0]), None, "overlong record");
        assert_eq!(bar3d_shape_from_record(&[2, 0]), None, "riser out of table");
        assert_eq!(bar3d_shape_from_record(&[0, 3]), None, "taper out of table");
        assert_eq!(bar3d_shape_from_record(&[1, 9]), None, "taper out of table");
    }

    #[test]
    fn bar_record_exposes_gap_overlap_and_grouping_flags() {
        // Bar record (0x1017): pcOverlap i16@0, pcGap u16@2, flags u16@4 —
        // bit 0 fTranspose, bit 1 fStacked, bit 2 f100.
        let opts =
            bar_options_from_record(&bar_record_full(-30, 75, 0x0007)).expect("full Bar record");
        assert_eq!(opts.gap_width_pct, Some(75.0), "pcGap → gap width %");
        assert_eq!(opts.overlap_pct, Some(-30.0), "pcOverlap → overlap %");
        assert!(opts.transpose, "bit 0 = fTranspose");
        assert!(opts.stacked, "bit 1 = fStacked");
        assert!(opts.percent, "bit 2 = f100");
        let plain = bar_options_from_record(&bar_record_full(0, 150, 0)).expect("plain");
        assert!(!plain.transpose && !plain.stacked && !plain.percent);
        assert!(
            bar_options_from_record(&[0, 0]).is_none(),
            "truncated ⇒ None"
        );
    }

    #[test]
    fn bar_group_with_3d_record_renders_3d_box_bars_without_shape_record() {
        // Bar + 3D, NO Chart3DBarShape record ⇒ Bar3D with the default `box`
        // shape: native 3D geometry (depth faces — a 2D bar is a plain
        // rectangle with only 2 distinct x), straight edges, data table.
        let doc = xls_to_model(&bar3d_taper_workbook(bar_record(0), None)).expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let text = blocks_paragraph_text(blocks);
        assert!(!text.contains("not rendered"), "rendered natively: {text}");
        let faces = bar3d_data_faces(blocks);
        assert!(!faces.is_empty(), "3D bar faces present");
        assert!(
            !data_faces_have_curves(blocks),
            "box bars: straight edges only"
        );
        let has_depth = faces.iter().any(|s| {
            let mut xs: Vec<f64> = face_points(&[*s]).into_iter().map(|p| p.0).collect();
            xs.sort_by(f64::total_cmp);
            xs.dedup_by(|a, b| (*a - *b).abs() < 0.01);
            xs.len() >= 3
        });
        assert!(has_depth, "3D depth faces (not a flat 2D rectangle)");
        assert!(
            left_bar_taper_ratio(blocks) > 0.9,
            "box bars keep their width"
        );
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "accessible data table preserved"
        );
    }

    #[test]
    fn bar3d_each_shape_produces_its_geometry() {
        // Every Chart3DBarShape value with a 3D record renders natively with
        // its discriminating silhouette: cylinders/cones have curved
        // (elliptical) edges, boxes/pyramids straight ones; plain cone and
        // pyramid converge to a point at the value, the `…ToMax` variants
        // are truncated (a frustum) below the axis max, box and cylinder
        // keep their width.
        struct Case {
            record: [u8; 2],
            curved: bool,
            taper_min: f64,
            taper_max: f64,
            label: &'static str,
        }
        let cases = [
            Case {
                record: [0, 0],
                curved: false,
                taper_min: 0.9,
                taper_max: 2.0,
                label: "box",
            },
            Case {
                record: [1, 0],
                curved: true,
                taper_min: 0.9,
                taper_max: 2.0,
                label: "cylinder",
            },
            Case {
                record: [0, 1],
                curved: false,
                taper_min: 0.0,
                taper_max: 0.2,
                label: "pyramid",
            },
            Case {
                record: [1, 1],
                curved: true,
                taper_min: 0.0,
                taper_max: 0.2,
                label: "cone",
            },
            Case {
                record: [0, 2],
                curved: false,
                taper_min: 0.3,
                taper_max: 0.95,
                label: "pyramidToMax",
            },
            Case {
                record: [1, 2],
                curved: true,
                taper_min: 0.3,
                taper_max: 0.95,
                label: "coneToMax",
            },
        ];
        for case in cases {
            let label = case.label;
            let doc = xls_to_model(&bar3d_taper_workbook(
                bar_record(0),
                Some(case.record.to_vec()),
            ))
            .expect("chart workbook");
            let blocks = &doc.sections[0].pages[0].blocks;
            let text = blocks_paragraph_text(blocks);
            assert!(
                !text.contains("not rendered"),
                "{label}: rendered natively: {text}"
            );
            assert!(
                !bar3d_data_faces(blocks).is_empty(),
                "{label}: 3D bar faces present"
            );
            assert_eq!(
                data_faces_have_curves(blocks),
                case.curved,
                "{label}: curved silhouette"
            );
            let ratio = left_bar_taper_ratio(blocks);
            assert!(
                (case.taper_min..=case.taper_max).contains(&ratio),
                "{label}: short-bar taper ratio {ratio:.3} in [{}, {}]",
                case.taper_min,
                case.taper_max
            );
            assert!(
                blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
                "{label}: accessible data table preserved"
            );
            let finite = face_points(&bar3d_data_faces(blocks))
                .into_iter()
                .all(|(x, y)| x.is_finite() && y.is_finite());
            assert!(finite, "{label}: no NaN in the geometry");
        }
    }

    #[test]
    fn bar3d_shape_record_without_3d_record_keeps_the_2d_path() {
        // Chart3DBarShape but NO 3D record: the record is ignored — the
        // historical 2D column rendering, unchanged (each bar a single
        // axis-aligned rectangle, no curves, no depth faces).
        let doc = xls_to_model(&embedded_chart_workbook(&[
            (REC_CHART_BAR, bar_record(0)),
            (REC_CHART_3DBARSHAPE, vec![1, 1]), // cone — must have NO effect
        ]))
        .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let bars: Vec<(f64, f64)> = shapes_of(blocks)
            .iter()
            .filter(|s| s.fill.is_some())
            .filter_map(|s| shape_extent(s))
            .collect();
        assert!(
            bars.iter().any(|(w, h)| h > w),
            "2D vertical bars, exactly as before"
        );
        assert!(
            !data_faces_have_curves(blocks),
            "no 3D curved faces without a 3D record"
        );
    }

    #[test]
    fn bar3d_shape_record_has_no_effect_on_a_line_group() {
        // Chart3DBarShape only applies to Bar/Column groups: a Line group
        // with the record (even with a 3D record present) keeps its 2D
        // polyline rendering.
        let doc = xls_to_model(&embedded_chart_workbook(&[
            (REC_CHART_LINE, Vec::new()),
            (REC_CHART_3D, chart_3d_record()),
            (REC_CHART_3DBARSHAPE, vec![1, 1]),
        ]))
        .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks_paragraph_text(blocks).contains("not rendered"));
        let shapes = shapes_of(blocks);
        assert!(
            shapes
                .iter()
                .any(|s| s.fill.is_none() && s.stroke.is_some() && !s.segments.is_empty()),
            "the 2D polyline, unchanged"
        );
        assert!(
            bar3d_data_faces(blocks).is_empty(),
            "no 3D bar faces on a line chart"
        );
    }

    #[test]
    fn bar3d_transposed_group_renders_horizontal_3d_bars() {
        // fTranspose = 1 + 3D record ⇒ Bar3DDir::Bar: the bars run along X
        // (wide faces), natively rendered with a data table.
        let doc = xls_to_model(&bar3d_taper_workbook(bar_record(1), None)).expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let text = blocks_paragraph_text(blocks);
        assert!(!text.contains("not rendered"), "rendered natively: {text}");
        let horizontal = bar3d_data_faces(blocks)
            .iter()
            .filter_map(|s| shape_extent(s))
            .any(|(w, h)| w > 1.5 * h);
        assert!(horizontal, "horizontal 3D bars run along X");
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "accessible data table preserved"
        );
    }

    #[test]
    fn bar3d_stacked_flag_stacks_the_series() {
        // fStacked (bit 1) transposes to Grouping::Stacked: with S1 = 40/60
        // and S2 = 10/20, the SECOND series' (orange) segments sit ON TOP of
        // the first series' — the lowest orange point floats at the first
        // series' minimum value (40, i.e. half the axis max 80) above the
        // first series' (blue) baseline, while a clustered group's series
        // stand side by side: their baselines differ only by the small
        // depth-row tilt.
        let base_gap = |flags: u16| {
            let doc = xls_to_model(&bar3d_two_series_workbook(
                bar_record_full(0, 150, flags),
                (40.0, 60.0),
                (10.0, 20.0),
                false,
            ))
            .expect("chart workbook");
            let blocks = &doc.sections[0].pages[0].blocks;
            points_ymin(&series1_faces(blocks)) - points_ymin(&series0_faces(blocks))
        };
        assert!(
            base_gap(0x0000) < 25.0,
            "clustered: series 2 baseline ≈ series 1 baseline (depth tilt only)"
        );
        assert!(
            base_gap(0x0002) > 60.0,
            "stacked: series 2 floats on series 1's segments"
        );
    }

    #[test]
    fn bar3d_f100_requires_fstacked() {
        // MS-XLS subordinates f100 (bit 2) to fStacked (bit 1): f100 ALONE
        // does not stack — the grouping stays clustered; fStacked alone is a
        // plain stacked group; both together make percent-stacked.
        use crate::convert::chart::Grouping as G;
        let grouping_of = |flags: u16| {
            legacy_bar3d_grouping(bar_options_from_record(&bar_record_full(0, 150, flags)).unwrap())
        };
        assert_eq!(grouping_of(0x0000), G::Clustered);
        assert_eq!(grouping_of(0x0002), G::Stacked, "fStacked alone");
        assert_eq!(
            grouping_of(0x0004),
            G::Clustered,
            "f100 WITHOUT fStacked must NOT stack"
        );
        assert_eq!(grouping_of(0x0006), G::PercentStacked, "fStacked + f100");
    }

    #[test]
    fn bar3d_f100_flag_equalises_stack_heights() {
        // fStacked + f100 (bits 1|2) transposes to Grouping::PercentStacked:
        // with category sums 20 and 60, a plain stacked group has unequal
        // stack tops while percent-stacked normalises every stack to the
        // full height — the left and right stack tops align.
        let tops = |flags: u16| {
            let doc = xls_to_model(&bar3d_grouping_workbook(bar_record_full(0, 150, flags)))
                .expect("grouping workbook");
            let blocks = &doc.sections[0].pages[0].blocks;
            let pts = face_points(&bar3d_data_faces(blocks));
            let xmin = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
            let xmax = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            let mid = (xmin + xmax) / 2.0;
            let top = |side: fn(f64) -> bool| {
                pts.iter()
                    .filter(|p| side(p.0 - mid))
                    .map(|p| p.1)
                    .fold(f64::NEG_INFINITY, f64::max)
            };
            (top(|d| d < 0.0), top(|d| d >= 0.0))
        };
        let (pl, pr) = tops(0x0002); // plain stacked
        assert!(
            (pr - pl).abs() > 20.0,
            "plain stacked: unequal stack tops {pl:.1} / {pr:.1}"
        );
        let (nl, nr) = tops(0x0006); // fStacked + f100
        assert!(
            (nr - nl).abs() < 5.0,
            "percent-stacked: equalised stack tops {nl:.1} / {nr:.1}"
        );
    }

    #[test]
    fn bar3d_pcgap_sets_the_gap_width() {
        // pcGap transposes to `gap_width_pct`: pcGap 0 ⇒ bars span the whole
        // category slot; pcGap 400 ⇒ narrow bars. Single series, 3
        // categories ⇒ slot ≈ 140 pt.
        let width = |pc_gap: u16| {
            let doc = xls_to_model(&embedded_chart_workbook(&[
                (REC_CHART_BAR, bar_record_full(0, pc_gap, 0)),
                (REC_CHART_3D, chart_3d_record()),
            ]))
            .expect("chart workbook");
            bar3d_data_faces(&doc.sections[0].pages[0].blocks)
                .into_iter()
                .filter_map(|s| shape_extent(s).map(|(w, _)| w))
                .fold(0.0_f64, f64::max)
        };
        let (w0, w400) = (width(0), width(400));
        assert!(w0 > 90.0, "pcGap 0: slot-wide bars ({w0:.1} pt)");
        assert!(w400 < 60.0, "pcGap 400: narrow bars ({w400:.1} pt)");
        assert!(w0 > w400 + 40.0, "pcGap is discriminating: {w0} vs {w400}");
    }

    #[test]
    fn bar3d_only_the_first_shape_record_is_used() {
        // Chart3DBarShape is a chart-GROUP record: a second occurrence in
        // the same substream belongs to another group (or a pathological
        // file), so honouring the FIRST is safe — cone first ⇒ curved
        // geometry, the trailing box is ignored.
        let doc = xls_to_model(&bar3d_taper_workbook(bar_record(0), Some(vec![1, 1])));
        let first_only = {
            // Same chart with a SECOND, contradictory shape record (another
            // group's, or a pathological file): the builder writes one
            // record; write the second by hand here, in the real DAT order
            // (shape records before Bar, Chart3d after the group records).
            let mut b = Biff::new();
            b.bof(BOF_GLOBALS);
            let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
            b.eof();
            b.patch_boundsheet_bof(bs);
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 10.0f64), (1, 100.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value));
            }
            for (row, value) in [(0u16, 1.0f64), (1, 2.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 1, value));
            }
            b.eof();
            b.bof(BOF_CHART);
            b.rec(REC_CHART_3DBARSHAPE, &[1, 1]); // cone — FIRST: the group default
            b.rec(REC_CHART_3DBARSHAPE, &[0, 0]); // box — another group's: ignored
            b.rec(REC_CHART_BAR, &bar_record(0));
            b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 1, 0));
            b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 1, 1));
            b.rec(REC_CHART_TEXT, &chart_text_record("T"));
            b.rec(REC_CHART_3D, &chart_3d_record());
            b.eof();
            xls_to_model(&build_cfb("Workbook", &b.buf))
        };
        let blocks = &first_only.expect("chart workbook").sections[0].pages[0].blocks;
        assert!(
            data_faces_have_curves(blocks),
            "the FIRST record (cone) wins over the trailing box"
        );
        drop(doc);
    }

    #[test]
    fn bar3d_invalid_shape_record_falls_back_to_box() {
        // An out-of-table riser (or a truncated record) invalidates the
        // Chart3DBarShape record (documented tolerance): the group still
        // renders natively in 3D, as the default box — never a parse failure,
        // never a curved silhouette.
        for bad in [vec![2, 0], vec![1], Vec::new()] {
            let doc = xls_to_model(&bar3d_taper_workbook(bar_record(0), Some(bad.clone())))
                .expect("chart workbook");
            let blocks = &doc.sections[0].pages[0].blocks;
            assert!(
                !blocks_paragraph_text(blocks).contains("not rendered"),
                "shape {bad:?}: still rendered natively"
            );
            assert!(
                !bar3d_data_faces(blocks).is_empty(),
                "shape {bad:?}: 3D faces present"
            );
            assert!(
                !data_faces_have_curves(blocks),
                "shape {bad:?}: invalid ⇒ box ⇒ straight edges"
            );
        }
    }

    #[test]
    fn bar3d_real_grammar_order_renders_natively() {
        // The MS-XLS grammar orders the group records as DAT = DataFormat
        // [Chart3DBarShape] [Bar], with the Chart3d record AFTER the group
        // and series records — i.e. the shape is read BEFORE the plot type
        // is known and the 3D camera AFTER everything. The gates are
        // deferred (shape stored, then applied only if a Bar/Column group
        // AND a 3D record end up present), so this real order renders the
        // full 3D cone geometry exactly like the canonical one.
        let doc = xls_to_model(&bar3d_taper_workbook(bar_record(0), Some(vec![1, 1])))
            .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let text = blocks_paragraph_text(blocks);
        assert!(!text.contains("not rendered"), "rendered natively: {text}");
        assert!(
            data_faces_have_curves(blocks),
            "cone geometry with shape BEFORE Bar and Chart3d AFTER the group"
        );
        let ratio = left_bar_taper_ratio(blocks);
        assert!(ratio < 0.2, "the cone converges (apex): ratio {ratio:.3}");
        assert!(
            blocks.iter().any(|b| matches!(b.kind, BlockKind::Table(_))),
            "accessible data table preserved"
        );
    }

    #[test]
    fn combination_chart_keeps_explicit_fallback() {
        // Bar + Line plot groups in one chart: a combination chart — reported
        // as such, never guessed into one type.
        let doc = xls_to_model(&embedded_chart_workbook(&[
            (REC_CHART_BAR, bar_record(0)),
            (REC_CHART_LINE, Vec::new()),
        ]))
        .expect("chart workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(!blocks.iter().any(|b| matches!(b.kind, BlockKind::Shape(_))));
        let text = blocks_paragraph_text(blocks);
        assert!(
            text.contains("Combination chart"),
            "signal names the type: {text}"
        );
        assert!(text.contains("not rendered"), "explicit signal: {text}");
    }

    /// Workbook with one "Data" worksheet (A1:A3 = X values 1/2/10 —
    /// deliberately non-linear, B1:B3 = Y values 10/20/30) and an embedded
    /// scatter chart, following the MS-XLS BRAI id semantics on scatter
    /// groups: id = 1 is the *horizontal* values link, id = 2 the *vertical*
    /// values link. `with_x` writes the id=1 link; without it the chart falls
    /// back to index X positions.
    fn scatter_workbook(with_x: bool) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(bs);
        b.bof(BOF_WORKSHEET);
        for (row, value) in [(0u16, 1.0f64), (1, 2.0), (2, 10.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 0, value)); // X (horizontal)
        }
        for (row, value) in [(0u16, 10.0f64), (1, 20.0), (2, 30.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 1, value)); // Y (vertical)
        }
        b.eof();
        b.bof(BOF_CHART);
        b.rec(REC_CHART_SCATTER, &[]);
        if with_x {
            b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 2, 0)); // horizontal: A1:A3
        }
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 2, 1)); // vertical: B1:B3
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// X-centres of the scatter markers (the 5×5 squares), sorted ascending.
    fn scatter_marker_xs(blocks: &[Block]) -> Vec<f64> {
        let mut xs: Vec<f64> = shapes_of(blocks)
            .iter()
            .filter(|s| s.fill.is_some())
            .filter_map(|s| {
                let (w, h) = shape_extent(s)?;
                if (w - 5.0).abs() > 0.01 || (h - 5.0).abs() > 0.01 {
                    return None;
                }
                match s.segments.first() {
                    Some(crate::content::vector::PathSeg::Move(x, _)) => Some(*x + 2.5),
                    _ => None,
                }
            })
            .collect();
        xs.sort_by(f64::total_cmp);
        xs
    }

    #[test]
    fn scatter_chart_uses_real_x_values_from_cells() {
        // The AI record with rt = 3 carries the X series (BIFF encodes scatter
        // xVal exactly like values/categories). X = 1, 2, 10 over [1, 10]:
        // markers must sit at x0, x0 + w/9 and x0 + w — NOT evenly spaced.
        let doc = xls_to_model(&scatter_workbook(true)).expect("scatter workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let xs = scatter_marker_xs(blocks);
        assert_eq!(xs.len(), 3, "one marker per point: {xs:?}");
        let (x0, w) = (46.0, 422.0);
        assert!((xs[0] - x0).abs() < 0.5, "x=1 at plot left: {xs:?}");
        assert!(
            (xs[1] - (x0 + w / 9.0)).abs() < 0.5,
            "x=2 at 1/9 of the width (non-linear X): {xs:?}"
        );
        assert!((xs[2] - (x0 + w)).abs() < 0.5, "x=10 at plot right: {xs:?}");
    }

    #[test]
    fn scatter_chart_without_x_values_keeps_index_spacing() {
        // No AI rt=3 record: the historical fallback — points at indices 1..=n,
        // evenly spaced at category-slot centres.
        let doc = xls_to_model(&scatter_workbook(false)).expect("scatter workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let xs = scatter_marker_xs(blocks);
        assert_eq!(xs.len(), 3, "one marker per point: {xs:?}");
        let slot = 422.0 / 3.0;
        for (i, x) in xs.iter().enumerate() {
            assert!(
                (*x - (46.0 + slot * (i as f64 + 0.5))).abs() < 0.5,
                "index fallback: slot-centred markers: {xs:?}"
            );
        }
    }

    #[test]
    fn scatter_chart_x_values_resolve_across_sheets() {
        // Y (id = 2) on S1, X (id = 1) on S2 (ixti 1 → bound sheet 1): the
        // horizontal-values reference follows EXTERNSHEET like every other.
        // X = 2, 8 over [2, 8].
        let s1 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 10.0f64), (1, 20.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value));
            }
            b.eof();
        };
        let s2 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 2.0f64), (1, 8.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value));
            }
            b.eof();
        };
        let chart = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_SCATTER, &[]);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 1, 0, 1, 0)); // horizontal: S2!A1:A2
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 0, 0, 1, 0)); // vertical: S1!A1:A2
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(3));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[0, 1]));
            },
            &[("S1", &s1), ("S2", &s2), ("C", &chart)],
        );
        let doc = xls_to_model(&xls).expect("multi-sheet scatter");
        let chart_page = &doc.sections[0].pages[1];
        let xs = scatter_marker_xs(&chart_page.blocks);
        assert_eq!(xs.len(), 2, "one marker per point: {xs:?}");
        assert!((xs[0] - 46.0).abs() < 0.5, "x=2 at plot left: {xs:?}");
        assert!((xs[1] - 468.0).abs() < 0.5, "x=8 at plot right: {xs:?}");
    }

    /// Workbook ("Data": A1:A3 = X 1/2/3, B1:B3 = Y 10/20/30, C1:C3 = `sizes`)
    /// with an embedded chart: a Scatter group whose series carries a size
    /// link (id = 3) — i.e. a BIFF bubble chart (no dedicated Bubble record).
    fn bubble_workbook_with_sizes(sizes: &[f64]) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        let bs = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(bs);
        b.bof(BOF_WORKSHEET);
        for (row, value) in [(0u16, 1.0f64), (1, 2.0), (2, 3.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 0, value));
        }
        for (row, value) in [(0u16, 10.0f64), (1, 20.0), (2, 30.0)] {
            b.rec(REC_NUMBER, &number_cell(row, 1, value));
        }
        for (row, &value) in sizes.iter().enumerate() {
            b.rec(REC_NUMBER, &number_cell(row as u16, 2, value));
        }
        b.eof();
        b.bof(BOF_CHART);
        b.rec(REC_CHART_SCATTER, &[]);
        b.rec(REC_CHART_AI, &chart_ai_area2d(1, 0, 2, 0)); // horizontal: A1:A3
        b.rec(REC_CHART_AI, &chart_ai_area2d(2, 0, 2, 1)); // vertical: B1:B3
        b.rec(REC_CHART_AI, &chart_ai_area2d(3, 0, 2, 2)); // bubble sizes: C1:C3
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// The bubbles of a chart rendering: `(cx, cy, radius)` of every filled
    /// circle (cubic-arc) shape, sorted by ascending centre X.
    fn bubble_circles(blocks: &[Block]) -> Vec<(f64, f64, f64)> {
        let mut out: Vec<(f64, f64, f64)> = shapes_of(blocks)
            .iter()
            .filter(|s| {
                s.fill.is_some()
                    && s.segments
                        .iter()
                        .any(|seg| matches!(seg, crate::content::vector::PathSeg::Cubic(..)))
            })
            .filter_map(|s| {
                let (w, _) = shape_extent(s)?;
                let r = w / 2.0;
                match s.segments.first() {
                    Some(crate::content::vector::PathSeg::Move(x, y)) => Some((x - r, *y, r)),
                    _ => None,
                }
            })
            .collect();
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }

    #[test]
    fn bubble_chart_renders_area_proportional_bubbles() {
        // Sizes 5/50/95: Excel's default "size represents area" policy ⇒ radii
        // follow √(size/max): r50/r95 = √(50/95) ≈ 0.7255, r5/r95 ≈ 0.2294.
        // Centres sit at the scatter positions of X = 1, 2, 3.
        let doc =
            xls_to_model(&bubble_workbook_with_sizes(&[5.0, 50.0, 95.0])).expect("bubble workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(
            !blocks_paragraph_text(blocks).contains("not rendered"),
            "rendered, no fallback signal"
        );
        let circles = bubble_circles(blocks);
        assert_eq!(circles.len(), 3, "one bubble per point: {circles:?}");
        let radii: Vec<f64> = circles.iter().map(|c| c.2).collect();
        let r_max = radii[2];
        assert!(
            r_max > 0.0 && (radii[0] / r_max - (5.0f64 / 95.0).sqrt()).abs() < 0.01,
            "smallest bubble ∝ √(5/95): {radii:?}"
        );
        assert!(
            (radii[1] / r_max - (50.0f64 / 95.0).sqrt()).abs() < 0.01,
            "middle bubble ∝ √(50/95): {radii:?}"
        );
        // Centres at the scatter positions of X = 1, 2, 3 over [1, 3].
        let expected_x = [46.0, 257.0, 468.0];
        for (circle, ex) in circles.iter().zip(expected_x) {
            assert!((circle.0 - ex).abs() < 0.5, "bubble at its X: {circles:?}");
        }
        // The accessible data table carries X, Y and the sizes.
        let table = blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Table(t) => Some(t),
                _ => None,
            })
            .expect("bubble data table");
        let data = table_text(table);
        assert!(data.contains("Size"), "size column: {data}");
        assert!(data.contains("95"), "sizes preserved: {data}");
        assert!(data.contains("30"), "Y preserved: {data}");
    }

    #[test]
    fn bubble_chart_renders_sizes_from_another_sheet() {
        // Sizes on S2 via ixti 1: the size link resolves through EXTERNSHEET
        // like every other reference. Sizes 5/95 ⇒ ratio √(5/95).
        let s1 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 1.0f64), (1, 2.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value)); // X
            }
            for (row, value) in [(0u16, 10.0f64), (1, 20.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 1, value)); // Y
            }
            b.eof();
        };
        let s2 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 5.0f64), (1, 95.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value)); // sizes
            }
            b.eof();
        };
        let chart = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_SCATTER, &[]);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 0, 0, 1, 0)); // horizontal: S1!A1:A2
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 0, 0, 1, 1)); // vertical: S1!B1:B2
            b.rec(REC_CHART_AI, &chart_ai_area3d(3, 1, 0, 1, 0)); // sizes: S2!A1:A2
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(3));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[0, 1]));
            },
            &[("S1", &s1), ("S2", &s2), ("C", &chart)],
        );
        let doc = xls_to_model(&xls).expect("multi-sheet bubble");
        let chart_page = &doc.sections[0].pages[1];
        let circles = bubble_circles(&chart_page.blocks);
        assert_eq!(circles.len(), 2, "one bubble per point: {circles:?}");
        let ratio = circles[0].2 / circles[1].2;
        assert!(
            (ratio - (5.0f64 / 95.0).sqrt()).abs() < 0.01,
            "smallest/largest = √(5/95): {circles:?}"
        );
        assert!(
            (circles[0].0 - 46.0).abs() < 0.5,
            "x=1 at plot left: {circles:?}"
        );
        assert!(
            (circles[1].0 - 468.0).abs() < 0.5,
            "x=2 at plot right: {circles:?}"
        );
    }

    #[test]
    fn bubble_chart_skips_invalid_sizes_without_fake_bubbles() {
        // Sizes −5 / NaN / 90: non-positive and non-finite sizes draw no bubble
        // (never an invented one); the single valid point gets the max radius.
        let doc = xls_to_model(&bubble_workbook_with_sizes(&[-5.0, f64::NAN, 90.0]))
            .expect("bubble workbook");
        let blocks = &doc.sections[0].pages[0].blocks;
        let circles = bubble_circles(blocks);
        assert_eq!(circles.len(), 1, "invalid sizes skipped: {circles:?}");
        assert!(circles[0].2 > 0.0, "the valid bubble keeps its radius");
    }

    #[test]
    fn bubble_chart_with_unresolvable_sizes_keeps_explicit_fallback() {
        // The size link points nowhere resolvable (ixti 7): the chart is a
        // bubble structurally, but its sizes are unreadable — rendering plain
        // scatter would silently drop a known dimension ⇒ explicit fallback.
        let data_sheet = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 1.0f64), (1, 2.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value));
            }
            for (row, value) in [(0u16, 10.0f64), (1, 20.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 1, value));
            }
            b.eof();
        };
        let chart = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_SCATTER, &[]);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 0, 0, 1, 0));
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 0, 0, 1, 1));
            b.rec(REC_CHART_AI, &chart_ai_area3d(3, 7, 0, 1, 0)); // sizes: nowhere
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(2));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[0]));
            },
            &[("Data", &data_sheet), ("B", &chart)],
        );
        let doc = xls_to_model(&xls).expect("safe parse");
        let chart_page = &doc.sections[0].pages[1];
        assert!(
            !chart_page
                .blocks
                .iter()
                .any(|b| matches!(b.kind, BlockKind::Shape(_))),
            "no fake rendering without sizes"
        );
        let text = blocks_paragraph_text(&chart_page.blocks);
        assert!(
            text.contains("Bubble chart"),
            "signal names the type: {text}"
        );
        assert!(text.contains("not rendered"), "explicit signal: {text}");
    }

    #[test]
    fn truncated_plot_record_is_safe_and_not_faked() {
        // A 2-byte `Bar` record (truncated before the flags): safe, and the
        // chart is signalled as unknown rather than silently drawn as columns.
        let doc = xls_to_model(&embedded_chart_workbook(&[(REC_CHART_BAR, vec![0, 0])]))
            .expect("safe parse");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert!(
            !blocks.iter().any(|b| matches!(b.kind, BlockKind::Shape(_))),
            "truncated type record ≠ columns"
        );
        let text = blocks_paragraph_text(blocks);
        assert!(text.contains("Unknown chart"), "explicit signal: {text}");
    }

    /// The names of every sheet in the first page's SheetBlock, in order.
    fn sheet_names(doc: &Document) -> Vec<String> {
        match &doc.sections[0].pages[0].blocks[0].kind {
            BlockKind::Sheet(s) => s.sheets.iter().map(|sheet| sheet.name.clone()).collect(),
            other => panic!("expected sheet block, got {other:?}"),
        }
    }

    /// Collect the text of a paragraph's runs.
    fn paragraph_text(p: &crate::model::Paragraph) -> String {
        p.runs
            .iter()
            .filter_map(|r| match r {
                crate::model::Inline::Run(run) => Some(run.text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Flatten every paragraph-run text inside a model Table (e.g. a chart's
    /// data table), cells separated by spaces.
    fn table_text(table: &crate::model::Table) -> String {
        let mut out = String::new();
        for row in &table.rows {
            for cell in &row.cells {
                for block in &cell.blocks {
                    if let BlockKind::Paragraph(p) = &block.kind {
                        out.push_str(&paragraph_text(p));
                        out.push(' ');
                    }
                }
            }
        }
        out
    }

    #[test]
    fn standalone_chart_sheet_gets_a_named_page() {
        // "Data" worksheet + "Graph1" standalone chart sheet whose series are
        // 3D-referenced (tArea3d through EXTERNSHEET) to the Data sheet.
        let data_sheet = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            for (row, value) in [(0u16, 10.0f64), (1, 20.0), (2, 30.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 0, value));
            }
            for (row, value) in [(0u16, 1.0f64), (1, 2.0), (2, 3.0)] {
                b.rec(REC_NUMBER, &number_cell(row, 1, value));
            }
            b.eof();
        };
        let chart_sheet = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 0, 0, 2, 0)); // values: Data!A1:A3
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 0, 0, 2, 1)); // categories: Data!B1:B3
            b.rec(REC_CHART_TEXT, &chart_text_record("Ventes"));
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(2));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[0]));
            },
            &[("Data", &data_sheet), ("Graph1", &chart_sheet)],
        );
        let doc = xls_to_model(&xls).expect("chart-sheet workbook");
        // The chart sheet must NOT appear as an empty worksheet…
        assert_eq!(sheet_names(&doc), vec!["Data".to_string()]);
        // …but as its own page, named and carrying the chart (exactly once).
        assert_eq!(
            doc.sections[0].pages.len(),
            2,
            "chart sheet on its own page"
        );
        let json = doc.to_json();
        assert!(json.contains("Graph1"), "chart sheet name visible: {json}");
        assert_eq!(
            json.matches("Ventes").count(),
            1,
            "chart emitted exactly once: {json}"
        );
    }

    #[test]
    fn chart_sheet_3d_reference_reads_the_pointed_sheet() {
        // Two data sheets; the chart's ixti 0 resolves (EXTERNSHEET) to the
        // SECOND sheet. The chart's data table must carry S2's value, not S1's.
        let s1 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 111.0));
            b.rec(REC_NUMBER, &number_cell(0, 1, 1.0));
            b.eof();
        };
        let s2 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 222.0));
            b.rec(REC_NUMBER, &number_cell(0, 1, 1.0));
            b.eof();
        };
        let chart = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 0, 0, 0, 0)); // values S2!A1
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 0, 0, 0, 1)); // categories S2!B1
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(3));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[1]));
            },
            &[("S1", &s1), ("S2", &s2), ("C", &chart)],
        );
        let doc = xls_to_model(&xls).expect("multi-sheet chart workbook");
        assert_eq!(sheet_names(&doc), vec!["S1".to_string(), "S2".to_string()]);
        assert_eq!(doc.sections[0].pages.len(), 2);
        let chart_page = &doc.sections[0].pages[1];
        let table = chart_page
            .blocks
            .iter()
            .find_map(|blk| match &blk.kind {
                BlockKind::Table(t) => Some(t),
                _ => None,
            })
            .expect("chart data table");
        let text = table_text(table);
        assert!(text.contains("222"), "values come from S2: {text}");
        assert!(!text.contains("111"), "S1 values must not leak in: {text}");
    }

    #[test]
    fn chart_sheet_with_unresolvable_reference_is_safe_and_empty() {
        // ixti 7 has no EXTERNSHEET entry: the series resolves to nothing (no
        // silent fallback to the first sheet) and the page keeps just its name.
        let data = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 42.0));
            b.eof();
        };
        let chart = |b: &mut Biff| {
            b.bof(BOF_CHART);
            b.rec(REC_CHART_AI, &chart_ai_area3d(1, 7, 0, 0, 0));
            b.rec(REC_CHART_AI, &chart_ai_area3d(2, 7, 0, 0, 1));
            b.eof();
        };
        let xls = build_xls_parts(
            |b| {
                b.rec(REC_SUPBOOK, &supbook_internal(2));
                b.rec(REC_EXTERNSHEET, &externsheet_to_tabs(&[0]));
            },
            &[("Data", &data), ("C", &chart)],
        );
        let doc = xls_to_model(&xls).expect("safe parse");
        assert_eq!(doc.sections[0].pages.len(), 2);
        let chart_page = &doc.sections[0].pages[1];
        let heading = chart_page.blocks.first().expect("heading block");
        let BlockKind::Paragraph(p) = &heading.kind else {
            panic!("first block is the name heading");
        };
        assert_eq!(paragraph_text(p), "C");
        assert!(
            chart_page
                .blocks
                .iter()
                .all(|blk| !matches!(blk.kind, BlockKind::Table(_))),
            "no data table without resolvable data"
        );
    }

    #[test]
    fn invalid_bound_sheet_offsets_are_safe() {
        // A BOUNDSHEET offset past the stream end, one pointing at the globals
        // BOF, and a valid one: every entry degrades to a named empty sheet and
        // the valid one parses — never a panic.
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        b.rec(REC_BOUNDSHEET, &boundsheet(0xFFFF_FF00, "Loin"));
        b.rec(REC_BOUNDSHEET, &boundsheet(0, "Zero"));
        let ok = b.rec(REC_BOUNDSHEET, &boundsheet(0, "Data"));
        b.eof();
        b.patch_boundsheet_bof(ok);
        b.bof(BOF_WORKSHEET);
        b.rec(REC_NUMBER, &number_cell(0, 0, 1.0));
        b.eof();
        let doc = xls_to_model(&build_cfb("Workbook", &b.buf)).expect("safe parse");
        let BlockKind::Sheet(block) = &doc.sections[0].pages[0].blocks[0].kind else {
            panic!("expected sheet block");
        };
        let names: Vec<String> = block.sheets.iter().map(|s| s.name.clone()).collect();
        assert_eq!(
            names,
            vec!["Loin".to_string(), "Zero".to_string(), "Data".to_string()]
        );
        assert!(block.sheets[0].rows.is_empty(), "past-the-end ⇒ empty");
        assert!(block.sheets[1].rows.is_empty(), "globals BOF ⇒ empty");
        assert_eq!(
            block.sheets[2].rows[0].cells[0].value,
            CellValue::Number(1.0)
        );
    }

    #[test]
    fn plain_worksheets_are_unchanged_by_chart_sheet_support() {
        // Two ordinary worksheets, no chart: same model as before (one page,
        // two named sheets, values in place).
        let s1 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 11.0));
            b.eof();
        };
        let s2 = |b: &mut Biff| {
            b.bof(BOF_WORKSHEET);
            b.rec(REC_NUMBER, &number_cell(0, 0, 22.0));
            b.eof();
        };
        let xls = build_xls_parts(|_| {}, &[("S1", &s1), ("S2", &s2)]);
        let doc = xls_to_model(&xls).expect("two worksheets");
        assert_eq!(sheet_names(&doc), vec!["S1".to_string(), "S2".to_string()]);
        assert_eq!(doc.sections[0].pages.len(), 1, "no chart page");
        let BlockKind::Sheet(block) = &doc.sections[0].pages[0].blocks[0].kind else {
            panic!("expected sheet block");
        };
        assert_eq!(
            block.sheets[0].rows[0].cells[0].value,
            CellValue::Number(11.0)
        );
        assert_eq!(
            block.sheets[1].rows[0].cells[0].value,
            CellValue::Number(22.0)
        );
    }

    #[test]
    fn builtin_formats_5_to_8_match_ms_xls() {
        // MS-XLS built-in number formats: ids 5–8 are the thousands-separated
        // numeric formats (no currency symbol invented); 6 and 8 add the red
        // negative section.
        assert_eq!(builtin_format(5), Some("#,##0"));
        assert_eq!(builtin_format(6), Some("#,##0;[Red]-#,##0"));
        assert_eq!(builtin_format(7), Some("#,##0.00"));
        assert_eq!(builtin_format(8), Some("#,##0.00;[Red]-#,##0.00"));
    }

    #[test]
    fn xf_builtin_format_ids_5_to_8_reach_the_cells() {
        // Four XFs referencing built-in format ids 5–8; four NUMBER cells using
        // them must carry the resolved code (no FORMAT record override).
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        for fmt in [5u16, 6, 7, 8] {
            let mut xf = vec![0u8; 20];
            put_u16(&mut xf, 0, 0); // font idx
            put_u16(&mut xf, 2, fmt); // fmt idx
            b.rec(REC_XF, &xf);
        }
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "S"));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        for col in 0u16..4 {
            let mut num = cell_header(0, col, col); // cell at column `col` uses XF `col`
            num.extend_from_slice(&1.0f64.to_le_bytes());
            b.rec(REC_NUMBER, &num);
        }
        b.eof();
        let xls = build_cfb("Workbook", &b.buf);

        let doc = xls_to_model(&xls).expect("xls → model");
        let sheet = first_sheet(&doc);
        let codes: Vec<Option<String>> = sheet.rows[0]
            .cells
            .iter()
            .map(|c| c.number_format.clone())
            .collect();
        assert_eq!(
            codes,
            vec![
                Some("#,##0".to_string()),
                Some("#,##0;[Red]-#,##0".to_string()),
                Some("#,##0.00".to_string()),
                Some("#,##0.00;[Red]-#,##0.00".to_string()),
            ]
        );
    }

    // ── Number formats: full built-in table, custom FORMAT, XF fAtrNum ──

    /// Encode a 20-byte BIFF8 XF record body: font/format indexes at 0/2, the
    /// type+parent word at 4 (bit 2 = style XF, bits 4–15 = parent index) and
    /// the used-attributes byte at 9 (bit 2 = the number format applies).
    fn xf_record(font_idx: u16, fmt_idx: u16, type_parent: u16, used_attrs: u8) -> Vec<u8> {
        let mut xf = vec![0u8; 20];
        put_u16(&mut xf, 0, font_idx);
        put_u16(&mut xf, 2, fmt_idx);
        put_u16(&mut xf, 4, type_parent);
        xf[9] = used_attrs;
        xf
    }

    /// Encode a BIFF8 FORMAT record body (`ifmt` + unicode format string).
    /// `wide` selects the UTF-16 (uncompressed) form.
    fn format_record(id: u16, code: &str, wide: bool) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&id.to_le_bytes());
        d.extend_from_slice(&(code.chars().count() as u16).to_le_bytes());
        if wide {
            d.push(0x01);
            for u in code.encode_utf16() {
                d.extend_from_slice(&u.to_le_bytes());
            }
        } else {
            d.push(0x00);
            // BIFF8 "compressed" unicode = the low byte of each UTF-16 unit.
            for u in code.encode_utf16() {
                assert!(u <= 0xFF, "compressed fixture chars must fit one byte");
                d.push(u as u8);
            }
        }
        d
    }

    /// Build a one-sheet workbook whose globals carry `xfs` (XF record bodies,
    /// in order) plus whatever `extra_globals` adds, and whose sheet has one
    /// NUMBER cell per XF (cell at column i uses XF i, value 1.0).
    fn xls_with_xfs(xfs: &[Vec<u8>], extra_globals: impl FnOnce(&mut Biff)) -> Vec<u8> {
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        for xf in xfs {
            b.rec(REC_XF, xf);
        }
        extra_globals(&mut b);
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "S"));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        for col in 0..xfs.len() as u16 {
            let mut num = cell_header(0, col, col); // cell at column `col` uses XF `col`
            num.extend_from_slice(&1.0f64.to_le_bytes());
            b.rec(REC_NUMBER, &num);
        }
        b.eof();
        build_cfb("Workbook", &b.buf)
    }

    /// The `number_format` of every cell of the first row, in order.
    fn cell_codes(doc: &Document) -> Vec<Option<String>> {
        first_sheet(doc).rows[0]
            .cells
            .iter()
            .map(|c| c.number_format.clone())
            .collect()
    }

    #[test]
    fn builtin_format_table_covers_all_locale_independent_ids() {
        // The complete locale-independent BIFF8 built-in table (MS-XLS FORMAT
        // built-ins / ECMA-376 §18.8.30), family by family.
        let table: &[(u16, &str)] = &[
            // Plain numbers.
            (1, "0"),
            (2, "0.00"),
            (3, "#,##0"),
            (4, "#,##0.00"),
            // Thousands separators with a (red) negative section.
            (5, "#,##0"),
            (6, "#,##0;[Red]-#,##0"),
            (7, "#,##0.00"),
            (8, "#,##0.00;[Red]-#,##0.00"),
            // Percentages.
            (9, "0%"),
            (10, "0.00%"),
            // Scientific.
            (11, "0.00E+00"),
            (48, "##0.0E+0"),
            // Fractions.
            (12, "# ?/?"),
            (13, "# ??/??"),
            // Dates.
            (14, "m/d/yyyy"),
            (15, "d-mmm-yy"),
            (16, "d-mmm"),
            (17, "mmm-yy"),
            (22, "m/d/yyyy h:mm"),
            // Times.
            (18, "h:mm AM/PM"),
            (19, "h:mm:ss AM/PM"),
            (20, "h:mm"),
            (21, "h:mm:ss"),
            (45, "mm:ss"),
            (46, "[h]:mm:ss"),
            (47, "mmss.0"),
            // Text placeholder.
            (49, "@"),
            // Parenthesised-negative and accounting layouts (no currency
            // symbol — those would be locale-dependent).
            (37, "#,##0_);(#,##0)"),
            (38, "#,##0_);[Red](#,##0)"),
            (39, "#,##0.00_);(#,##0.00)"),
            (40, "#,##0.00_);[Red](#,##0.00)"),
            (41, "_(* #,##0_);_(* (#,##0);_(* \"-\"_);_(@_)"),
            (43, "_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)"),
        ];
        for (id, code) in table {
            assert_eq!(builtin_format(*id), Some(*code), "id {id}");
        }
    }

    #[test]
    fn builtin_format_skips_locale_dependent_and_unknown_ids() {
        // 0 = General (no code), 23–36 / 50–58 = locale-dependent (system
        // date/time and East-Asian variants), 42/44 = accounting with the
        // locale currency symbol, 164+ = custom ids needing a FORMAT record:
        // none of these may be invented.
        for id in [0u16, 42, 44, 164, 0xFFFF] {
            assert_eq!(builtin_format(id), None, "id {id}");
        }
        for id in 23u16..=36 {
            assert_eq!(builtin_format(id), None, "locale id {id}");
        }
        for id in 50u16..=58 {
            assert_eq!(builtin_format(id), None, "east-asian id {id}");
        }
    }

    #[test]
    fn builtin_format_ids_of_every_family_reach_the_cells() {
        // One XF per format family (used-attributes byte 0xFC: every group
        // applies, like real Excel cell XFs); the codes must land on the cells.
        let fmts = [1u16, 9, 11, 12, 14, 18, 45, 48, 49, 41, 43];
        let xfs: Vec<Vec<u8>> = fmts.iter().map(|&f| xf_record(0, f, 0, 0xFC)).collect();
        let doc = xls_to_model(&xls_with_xfs(&xfs, |_| {})).expect("xls → model");
        let owned = cell_codes(&doc);
        let codes: Vec<Option<&str>> = owned.iter().map(|c| c.as_deref()).collect();
        assert_eq!(
            codes,
            vec![
                Some("0"),
                Some("0%"),
                Some("0.00E+00"),
                Some("# ?/?"),
                Some("m/d/yyyy"),
                Some("h:mm AM/PM"),
                Some("mm:ss"),
                Some("##0.0E+0"),
                Some("@"),
                Some("_(* #,##0_);_(* (#,##0);_(* \"-\"_);_(@_)"),
                Some("_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)"),
            ]
        );
    }

    #[test]
    fn custom_format_record_round_trips_the_exact_string() {
        // A FORMAT record for custom id 164: the cell must carry the code
        // byte-for-byte (escapes, literals and all) so a re-export round-trips.
        let code = "#,##0.00\" £\";[Red]\\-#,##0.00\" £\"";
        let xfs = vec![xf_record(0, 164, 0, 0xFC)];
        let xls = xls_with_xfs(&xfs, |b| {
            b.rec(REC_FORMAT, &format_record(164, code, false));
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        assert_eq!(cell_codes(&doc), vec![Some(code.to_string())]);
    }

    #[test]
    fn custom_format_record_overrides_a_builtin_id() {
        // A FORMAT record for built-in id 5 wins over the built-in code.
        let xfs = vec![xf_record(0, 5, 0, 0xFC)];
        let xls = xls_with_xfs(&xfs, |b| {
            b.rec(REC_FORMAT, &format_record(5, "0.000", false));
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        assert_eq!(cell_codes(&doc), vec![Some("0.000".to_string())]);
    }

    #[test]
    fn wide_format_record_decodes_utf16_exactly() {
        // grbit 0x01 ⇒ 16-bit characters; a non-ASCII literal must survive.
        let xfs = vec![xf_record(0, 165, 0, 0xFC)];
        let xls = xls_with_xfs(&xfs, |b| {
            b.rec(REC_FORMAT, &format_record(165, "0.0\" €\"", true));
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        assert_eq!(cell_codes(&doc), vec![Some("0.0\" €\"".to_string())]);
    }

    #[test]
    fn format_record_split_across_continue_reassembles_with_fresh_grbit() {
        // The string's character data straddles a CONTINUE boundary: the first
        // segment holds the compressed head, the CONTINUE opens with a fresh
        // grbit (0x01) and the wide tail. The reassembled code must be exact.
        let head = "0.00";
        let tail = "€".repeat(10);
        let mut first = Vec::new();
        first.extend_from_slice(&164u16.to_le_bytes()); // ifmt
        let total_chars = head.chars().count() + tail.chars().count();
        first.extend_from_slice(&(total_chars as u16).to_le_bytes());
        first.push(0x00); // compressed head
        first.extend_from_slice(head.as_bytes());
        let mut cont = vec![0x01u8]; // fresh grbit: wide tail
        for u in tail.encode_utf16() {
            cont.extend_from_slice(&u.to_le_bytes());
        }

        let xfs = vec![xf_record(0, 164, 0, 0xFC)];
        let xls = xls_with_xfs(&xfs, |b| {
            b.rec(REC_FORMAT, &first);
            b.rec(REC_CONTINUE, &cont);
        });
        let doc = xls_to_model(&xls).expect("xls → model");
        let expected = format!("{head}{tail}");
        assert_eq!(cell_codes(&doc), vec![Some(expected)]);
    }

    #[test]
    fn xf_fatnum_flag_clear_inherits_the_parent_style_format() {
        // XF0: a style XF (bit 2 set, parent 0xFFF) carrying date format 14.
        // XF1: a cell XF with fAtrNum CLEAR (byte 9 = 0x00) and ifmt 0 →
        // inherits the parent style's format. XF2: fAtrNum SET (0x04) with
        // ifmt 9 → its own format wins over the parent's.
        let xfs = vec![
            xf_record(0, 14, 0x0004 | (0x0FFF << 4), 0x00),
            xf_record(0, 0, 0, 0x00),
            xf_record(0, 9, 0, 0x04),
        ];
        let doc = xls_to_model(&xls_with_xfs(&xfs, |_| {})).expect("xls → model");
        assert_eq!(
            cell_codes(&doc),
            vec![
                Some("m/d/yyyy".to_string()),
                Some("m/d/yyyy".to_string()),
                Some("0%".to_string()),
            ]
        );
    }

    #[test]
    fn xf_fatnum_clear_with_parent_general_resolves_to_general() {
        // A cell XF with fAtrNum clear whose parent style has no format
        // resolves to General (None) even when its own ifmt is set — the flag
        // says the ifmt is not the cell's.
        let xfs = vec![
            xf_record(0, 0, 0x0004 | (0x0FFF << 4), 0x00), // style, General
            xf_record(0, 14, 0, 0x00),                     // cell, fAtrNum clear
        ];
        let doc = xls_to_model(&xls_with_xfs(&xfs, |_| {})).expect("xls → model");
        assert_eq!(cell_codes(&doc), vec![None, None]);
    }

    #[test]
    fn xf_fatnum_clear_without_owning_parent_keeps_own_format() {
        // Defensive: producers that zero the used-attributes byte entirely
        // (parent chain owns nothing — XF0 is itself a plain cell XF). The
        // cell's own ifmt is used rather than dropping the format.
        let xfs = vec![
            xf_record(0, 0, 0, 0x00), // plain cell XF, no flags at all
            xf_record(0, 9, 0, 0x00), // parent 0, fAtrNum clear, ifmt 9
        ];
        let doc = xls_to_model(&xls_with_xfs(&xfs, |_| {})).expect("xls → model");
        assert_eq!(cell_codes(&doc), vec![None, Some("0%".to_string())]);
    }

    #[test]
    fn xf_parent_cycle_is_safe() {
        // Two cell XFs parenting each other, both with fAtrNum clear: the walk
        // must terminate (no hang) and fall back to each XF's own ifmt.
        let xfs = vec![
            xf_record(0, 9, 1 << 4, 0x00),  // parent = XF1
            xf_record(0, 11, 0 << 4, 0x00), // parent = XF0
        ];
        let doc = xls_to_model(&xls_with_xfs(&xfs, |_| {})).expect("xls → model");
        assert_eq!(
            cell_codes(&doc),
            vec![Some("0%".to_string()), Some("0.00E+00".to_string())]
        );
    }

    #[test]
    fn biff5_format_record_and_xf_flag_parse() {
        // A BIFF5 ("Book") workbook: the FORMAT record body is a byte string
        // (1-byte count, no grbit) and the XF's fAtrNum lives in bit 10 of the
        // alignment word at offset 6. XF0 = style XF (fmt 9); XF1 = cell XF,
        // flag clear → inherits "0%"; XF2 = cell XF, flag set → its own
        // custom format.
        let mut b = Biff::new();
        // Globals BOF with version 0x0500 (BIFF5/7).
        let mut bof = vec![0u8; 16];
        put_u16(&mut bof, 0, 0x0500);
        put_u16(&mut bof, 2, BOF_GLOBALS);
        b.rec(REC_BOF, &bof);
        // XF0: style XF, fmt 9 (16-byte BIFF5 body; offsets 0/2/4/6 matter).
        let mut xf0 = vec![0u8; 16];
        put_u16(&mut xf0, 2, 9);
        put_u16(&mut xf0, 4, 0x0004 | (0x0FFF << 4));
        b.rec(REC_XF, &xf0);
        // XF1: cell XF, parent 0, fAtrNum clear (bits 10–15 of u16@6 = 0).
        let xf1 = vec![0u8; 16];
        b.rec(REC_XF, &xf1);
        // XF2: cell XF, parent 0, fAtrNum set (bit 10), fmt 164.
        let mut xf2 = vec![0u8; 16];
        put_u16(&mut xf2, 2, 164);
        put_u16(&mut xf2, 6, 0x0400);
        b.rec(REC_XF, &xf2);
        // FORMAT, BIFF5 byte-string layout: ifmt, 1-byte count, bytes.
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&164u16.to_le_bytes());
        fmt.push(7u8);
        fmt.extend_from_slice(b"#,##0.0");
        b.rec(REC_FORMAT, &fmt);
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "S"));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        for col in 0u16..3 {
            let mut num = cell_header(0, col, col);
            num.extend_from_slice(&1.0f64.to_le_bytes());
            b.rec(REC_NUMBER, &num);
        }
        b.eof();

        let doc = xls_to_model(&build_cfb("Book", &b.buf)).expect("biff5 → model");
        assert_eq!(
            cell_codes(&doc),
            vec![
                Some("0%".to_string()),
                Some("0%".to_string()),
                Some("#,##0.0".to_string()),
            ]
        );
    }

    #[test]
    fn truncated_format_and_xf_records_are_safe() {
        // A FORMAT record with only the id (no string at all) is skipped; a
        // FORMAT with an absurd char count degrades to a partial code; a
        // 3-byte XF yields a plain cell. No panic anywhere.
        let mut b = Biff::new();
        b.bof(BOF_GLOBALS);
        // Id-only FORMAT (2 bytes): unparseable → ignored.
        b.rec(REC_FORMAT, &164u16.to_le_bytes());
        // FORMAT with cch 1000 but 3 bytes of data.
        let mut greedy = Vec::new();
        greedy.extend_from_slice(&165u16.to_le_bytes());
        greedy.extend_from_slice(&1000u16.to_le_bytes());
        greedy.push(0x00);
        greedy.extend_from_slice(b"0.0");
        b.rec(REC_FORMAT, &greedy);
        // XF0: truncated to 3 bytes (font idx + half the fmt idx) ⇒ General.
        b.rec(REC_XF, &[0u8, 0, 9]);
        // XF1: plain cell XF, fmt 165 (the greedy FORMAT).
        b.rec(REC_XF, &xf_record(0, 165, 0, 0xFC));
        let bs_off = b.rec(REC_BOUNDSHEET, &boundsheet(0, "S"));
        b.eof();
        b.patch_boundsheet_bof(bs_off);
        b.bof(BOF_WORKSHEET);
        for col in 0u16..2 {
            let mut num = cell_header(0, col, col);
            num.extend_from_slice(&1.0f64.to_le_bytes());
            b.rec(REC_NUMBER, &num);
        }
        b.eof();
        let doc = xls_to_model(&build_cfb("Workbook", &b.buf)).expect("safe parse");
        assert_eq!(
            cell_codes(&doc),
            vec![None, Some("0.0".to_string())],
            "truncated XF ⇒ General, partial FORMAT code kept"
        );
    }

    #[test]
    fn garbage_returns_none() {
        assert!(xls_to_model(b"not a compound file at all").is_none());
        assert!(xls_to_model(&[]).is_none());
        // A valid CFB but with no BIFF content in the Workbook stream.
        let junk = build_cfb("Workbook", &[0u8; 10]);
        assert!(xls_to_model(&junk).is_none());
    }

    #[test]
    fn decode_rk_all_four_encodings() {
        // int, no div: 5
        assert_eq!(decode_rk((5u32 << 2) | 0x02), 5.0);
        // int, div100: 250 → 2.5
        assert_eq!(decode_rk((250u32 << 2) | 0x02 | 0x01), 2.5);
        // float, no div: encode 1.5 as the top 30 bits of its f64 bits.
        let bits = (1.5f64.to_bits() >> 32) as u32 & 0xFFFF_FFFC;
        assert_eq!(decode_rk(bits), 1.5);
        // float, div100: 150.0 packed, /100 → 1.5
        let bits2 = ((150.0f64.to_bits() >> 32) as u32 & 0xFFFF_FFFC) | 0x01;
        assert_eq!(decode_rk(bits2), 1.5);
    }
}

#[cfg(test)]
mod max_row_regression {
    use super::*;

    /// Régression : une référence dont la ligne vaut 0xFFFF (dernière ligne d'un
    /// classeur 97-2003) faisait déborder `rw + 1` — panic en debug, piège WASM
    /// `unreachable` en release, donc conversion impossible.
    #[test]
    fn area_text_and_cell_text_handle_the_last_legacy_row() {
        let text = area_text(
            Some("Data"),
            (u16::MAX, 0, false, false),
            (u16::MAX, 0, false, false),
        );
        assert_eq!(text, "Data!$A$65536");

        let single = cell_text(Some("Data"), u16::MAX, 0, false, false);
        assert_eq!(single, "Data!$A$65536");
    }
}
