//! A from-scratch **legacy Word 97–2003 `.doc` ([MS-DOC]) reader**. Zero
//! dependencies — built on the in-house CFB container reader ([`crate::convert::cfb`]).
//!
//! A `.doc` is a Compound File (OLE2) whose payload is a set of binary streams.
//! The text is **not** a contiguous blob: Word stores it in *pieces* described by
//! a **piece table** (the `CLX`/`Plcfpcd`), each piece pointing at either an
//! 8-bit (CP1252) or a UTF-16LE run somewhere inside the `WordDocument` stream.
//! Reassembling those pieces in character-position (CP) order yields the full
//! logical text — the fragmentation-safe extraction every serious `.doc` reader
//! performs (a naive "read the largest stream as UTF-16" scrape mis-orders and
//! corrupts edited documents). Formatting (bold/italic/underline/size/colour and
//! paragraph alignment) lives in separate **bin tables** (`PlcfBteChpx`/
//! `PlcfBtePapx`) that index 512-byte **formatted-disk-page (FKP)** structures
//! mapping byte ranges to `CHPX`/`PAPX` property lists (`grpprl`s of `sprm`s).
//!
//! ## What this module reads
//!
//! - **Streams** (via [`cfb`](crate::convert::cfb)): `WordDocument` (main text +
//!   FKPs), the table stream — `0Table` *or* `1Table`, chosen by the FIB
//!   `fWhichTblStm` flag — and `Data`.
//! - **FIB** at offset 0 of `WordDocument`: `wIdent` magic (`0xA5EC`), `nFib`,
//!   the flag word carrying `fWhichTblStm`, `ccpText`, and the `fc/lcb` blob
//!   (`fcClx`/`lcbClx`, `fcPlcfBteChpx`, `fcPlcfBtePapx`, `fcStshf`).
//! - **Piece table** (`CLX` at `fcClx` in the table stream): leading `clxtPrc`
//!   (`0x01`) blocks are skipped; the `clxtPlcfpcd` (`0x02`) block holds the
//!   `Plcfpcd` (`n+1` CPs then `n` 8-byte `Pcd`s). Each piece is decoded as
//!   CP1252 (when `fc & 0x4000_0000`, text at `(fc & 0x3FFF_FFFF)/2`, one byte per
//!   char) or UTF-16LE (at `fc`).
//! - **Structure**: split on paragraph marks (`\r`); cell marks (`\u{07}`) close
//!   cells and PAPX row-end flags close rows, with column widths and cell shading
//!   recovered from table sprms. Main and textbox stories are read; for a
//!   fixed-layout document, FSPA rectangles position the textbox paragraphs.
//! - **Formatting**: `CHPX` → [`CharStyle`] per run (bold `sprmCFBold 0x0835`,
//!   italic `0x0836`, underline `sprmCKul 0x2A3E`, size `sprmCHps 0x4A43`
//!   half-points, colour `sprmCCv 0x6870` / `sprmCIco 0x2A42`); `PAPX` →
//!   paragraph alignment, table properties, and list membership.
//! - **Lists** (Word 97+ `LFO`/`LST` machinery): a paragraph's `sprmPIlfo`
//!   (`0x460B`) / `sprmPIlvl` (`0x260A`) mark it as a member of list `ilfo`
//!   at level `ilvl`. The `PlfLfo` (FibRgFcLcb97 pair 74) maps `ilfo` → `lsid`
//!   (and may override a level's start-at via `LFOLVL.fStartAt`); the `PlfLst`
//!   (pair 73) + its appended `LVL` array give each level's number format
//!   (`nfc`), number-text template (`xst`), and start-at. Ordered levels
//!   (arabic/roman/alpha) and bullet levels (`nfc 0x17`) become model
//!   [`List`](model::List) blocks; consecutive paragraphs sharing an `ilfo`
//!   fold into one list, each item keeping its `ilvl`. A paragraph without
//!   `sprmPIlfo` is never list-ified.
//!
//! ## Scope notes
//!
//! - **Images**: Escher BLIPs in the `Data` stream are interned and emitted at
//!   their `\u{01}` picture placeholders, bounded to the text width.
//! - **Field-result computation** — the field control characters
//!   (`\u{13}`/`\u{14}`/`\u{15}`) are stripped, keeping the cached *result* text
//!   that sits between them; no field code is evaluated.
//! - **Style sheet** (`fcStshf`) base styles — only the **direct** `sprm`s on
//!   each run/paragraph are applied; a paragraph that relies solely on its named
//!   style's defaults keeps the model defaults.
//! - **List subset** (the spec-proven path, no visual heuristics):
//!   static-text levels (`nfc 0xFF`, e.g. a literal "Example:" prefix) stay
//!   ordinary paragraphs; multi-placeholder number templates (`"1-a)"`) resolve
//!   the level's *own* number format only (no inherited-number text is
//!   generated); prefix/suffix are read from single-placeholder templates
//!   (`"%1."`, `"(%1)"`); exotic `nfc` schemes (ordinal, ideodigital, …)
//!   approximate to `Decimal`; `LFOLVL.fFormatting` full-level overrides and
//!   the pre-Word-97 `sprmPN` list format are not applied; a picture or a table
//!   interrupts a list; paragraphs inside table cells are not list-grouped.
//!
//! **Robustness.** This is untrusted input. Every offset/length read is
//! bounds-checked, every table walk is bounded, and any malformed/truncated
//! structure yields `None` or an empty result rather than a panic. The container
//! reader already enforces the same discipline; `#![forbid(unsafe_code)]` is in
//! force crate-wide.
//!
//! [MS-DOC]: https://learn.microsoft.com/openspecs/office_file_formats/ms-doc/

use crate::convert::cfb::Cfb;
use crate::convert::style::Generic;
use crate::model::{
    self, Block, BlockKind, Cell, CharStyle, Document, PageGeometry, Paragraph, ParagraphStyle,
    Row, Section, Table,
};

/// The `wIdent` magic at offset 0 of every `WordDocument` FIB (MS-DOC §2.5.1).
const WIDENT: u16 = 0xA5EC;

// ---- Word control characters in the decoded text stream (MS-DOC §2.4.1). ----

/// Inline picture placeholder (an embedded `\u{01}` standing in for a drawing).
const CH_PIC: char = '\u{01}';
/// Field-begin control character.
const CH_FIELD_BEGIN: char = '\u{13}';
/// Field-separator control character (cached result follows).
const CH_FIELD_SEP: char = '\u{14}';
/// Field-end control character.
const CH_FIELD_END: char = '\u{15}';
/// Cell mark — ends a table cell, and (when the row's last cell) the row.
const CH_CELL: char = '\u{07}';
/// Paragraph mark.
const CH_PARA: char = '\r';
/// Hard line break within a paragraph.
const CH_LINE: char = '\u{0B}';
/// Page / column break.
const CH_PAGE: char = '\u{0C}';
/// Section mark (treated like a paragraph mark for splitting).
const CH_SECTION: char = '\u{1E}'; // not used as a boundary; kept for clarity
/// Drawn-object anchor: its visible content lives in the textbox story.
const CH_DRAWN: char = '\u{08}';
/// Deepest field nesting the split automaton tracks (real documents nest a
/// handful of levels; anything deeper is corrupt and ignored).
const MAX_FIELD_DEPTH: usize = 32;

/// Parse `bytes` as a legacy Word `.doc` (MS-DOC) and lower it into the unified
/// [`Document`] model. Returns `None` if the bytes are not a Compound File, lack
/// a `WordDocument` stream, or carry an invalid FIB (`wIdent != 0xA5EC`). Never
/// panics on malformed input.
pub fn doc_to_model(bytes: &[u8]) -> Option<Document> {
    let cfb = Cfb::open(bytes)?;
    let word = cfb.read_stream("WordDocument")?;
    let fib = Fib::parse(&word)?;

    // The table stream is named `0Table` or `1Table`; the FIB flag picks which.
    let table_name = if fib.which_table_stream {
        "1Table"
    } else {
        "0Table"
    };
    // Fall back to the other name if the indicated one is absent (some producers
    // disagree with the flag); an absent table stream means no piece table, so we
    // degrade to a single UTF-16 piece over `ccpText` (handled in `build_text`).
    let table = cfb
        .read_stream(table_name)
        .or_else(|| {
            cfb.read_stream(if fib.which_table_stream {
                "0Table"
            } else {
                "1Table"
            })
        })
        .unwrap_or_default();

    // Reassemble the logical text from the piece table (CP-ordered), recording for
    // every decoded character its originating byte position in `WordDocument` so
    // the CHPX/PAPX bin tables (which key on those file offsets) can be applied.
    let doc_text = build_text(&word, &table, &fib);
    if doc_text.chars.is_empty() {
        // A valid FIB with no recoverable text still yields a (one empty page)
        // document so callers get a well-formed model rather than `None`.
        return Some(empty_document(fib.n_fib));
    }

    // Style-sheet base (`fcStshf`): the default-paragraph (`Normal`, istd 0)
    // character defaults, used as the base every run's direct sprms layer onto so
    // a run that only carries a delta (e.g. just bold) still inherits the document
    // default size/colour. Absent/garbled STSH ⇒ the model default.
    let base_style = parse_stshf_base_style(&table, &fib);
    // Character formatting: PlcfBteChpx → FKP pages → CHPX runs keyed by FC range.
    let chp_runs = parse_chpx_runs(&word, &table, &fib, &base_style);
    // Paragraph formatting: PlcfBtePapx → FKP pages → PAPX keyed by FC range.
    let pap_runs = parse_papx_runs(&word, &table, &fib);
    // List machinery: PlfLst (definitions) + PlfLfo (indirection/overrides).
    let list_tables = ListTables::parse(&table, &fib);

    let (images, resources) = legacy_doc_images(&cfb);
    if let Some(mut document) =
        fixed_textbox_document(&doc_text, &fib, &table, &chp_runs, &pap_runs, &base_style)
    {
        document.resources.images = resources;
        return Some(document);
    }
    let blocks = build_blocks(
        &doc_text,
        &chp_runs,
        &pap_runs,
        &base_style,
        &images,
        &list_tables,
    );
    let mut document = document_from_blocks(blocks, fib.n_fib);
    document.resources.images = resources;
    Some(document)
}

fn legacy_doc_images(
    cfb: &Cfb,
) -> (
    Vec<Block>,
    std::collections::BTreeMap<u64, model::ImageResource>,
) {
    let mut blocks = Vec::new();
    let mut resources = std::collections::BTreeMap::new();
    let Some(data) = cfb.read_stream("Data") else {
        return (blocks, resources);
    };
    for bytes in crate::convert::escher::collect_blips(&data) {
        let Some(resource) =
            crate::convert::office_import::intern_media_bytes(&bytes, &mut resources)
        else {
            continue;
        };
        let size_pt = crate::content::image::prepare_image(&bytes).map(|image| {
            let width = image.width as f64 * 0.75;
            let height = image.height as f64 * 0.75;
            let scale = (482.0 / width).min(1.0);
            (width * scale, height * scale)
        });
        blocks.push(Block {
            kind: BlockKind::Image(model::ImageRef {
                resource,
                size_pt,
                ..Default::default()
            }),
            ..Block::default()
        });
    }
    (blocks, resources)
}

// ===========================================================================
// FIB — File Information Block (MS-DOC §2.5.1)
// ===========================================================================

/// The subset of the FIB this reader needs. All offsets are into the
/// `WordDocument` stream; the `fc*`/`lcb*` pairs locate structures in the table
/// stream (except the FKP page indices, which are file offsets into
/// `WordDocument`).
#[derive(Debug, Default, Clone)]
struct Fib {
    /// `nFib` — the format version (Word 97 ≈ `0x00C1`, later `0x0101`/`0x010C`).
    n_fib: u16,
    /// `base.A` bit 9 (`fWhichTblStm`): `true` ⇒ the `1Table` stream, else `0Table`.
    which_table_stream: bool,
    /// `ccpText` — count of characters in the main document text.
    ccp_text: u32,
    /// `ccpTxbx` — characters in the textbox story following the main story.
    ccp_txbx: u32,
    /// Main-document FSPA PLC (`fcPlcspaMom`, pair 40).
    fc_plcspa_mom: u32,
    lcb_plcspa_mom: u32,
    /// Textbox-story CP boundaries (`fcPlcftxbxTxt`, pair 56).
    fc_plcftxbx_txt: u32,
    /// `(fcClx, lcbClx)` — the piece table / complex-file structure.
    fc_clx: u32,
    lcb_clx: u32,
    /// `(fcPlcfBteChpx, lcb)` — the CHPX bin table.
    fc_plcf_bte_chpx: u32,
    lcb_plcf_bte_chpx: u32,
    /// `(fcPlcfBtePapx, lcb)` — the PAPX bin table.
    fc_plcf_bte_papx: u32,
    lcb_plcf_bte_papx: u32,
    /// `(fcStshf, lcb)` — the style sheet (read for completeness; base styles are
    /// a deferred bonus, see the module docs).
    fc_stshf: u32,
    lcb_stshf: u32,
    /// `(fcPlfLst, lcb)` — the list definitions (`LSTF`s + appended `LVL`s).
    fc_plf_lst: u32,
    lcb_plf_lst: u32,
    /// `(fcPlfLfo, lcb)` — the list format overrides (`LFO`s + `LFOData`).
    fc_plf_lfo: u32,
    lcb_plf_lfo: u32,
}

impl Fib {
    /// Parse the FIB at offset 0 of the `WordDocument` stream. Returns `None` if
    /// `wIdent` is wrong or the header is too short to hold the fixed base.
    fn parse(w: &[u8]) -> Option<Fib> {
        if read_u16(w, 0)? != WIDENT {
            return None;
        }
        let n_fib = read_u16(w, 2)?;
        // `base.A` is the 16-bit flag word at offset 10 (after wIdent, nFib,
        // unused, lid, pnNext). `fWhichTblStm` is bit 9 (mask `0x0200`).
        let flags = read_u16(w, 10)?;
        let which_table_stream = flags & 0x0200 != 0;

        // The FibRgFcLcb blob layout is versioned. After the 32-byte fixed base
        // comes `csw` (u16) + `fibRgW` (csw shorts) + `cslw` (u16) + `fibRgLw`
        // (cslw longs) + `cbRgFcLcb` (u16) + the `fibRgFcLcbBlob`. Walk those
        // count-prefixed arrays so the blob's file offset is exact across
        // nFib 0x00C1 / 0x0101 / 0x010C rather than hard-coded.
        let mut off = 32usize;
        let csw = read_u16(w, off)? as usize;
        off = off.checked_add(2)?; // past csw
        off = off.checked_add(csw.checked_mul(2)?)?; // past fibRgW (csw u16s)

        // `FibRgLw97` starts with cbMac and two reserved longs; ccpText is index 3.
        let cslw = read_u16(w, off)? as usize;
        let fib_rg_lw_start = off.checked_add(2)?;
        let ccp_text = read_u32(w, fib_rg_lw_start.checked_add(12)?)?;
        let ccp_txbx = if cslw > 9 {
            read_u32(w, fib_rg_lw_start.checked_add(36)?).unwrap_or(0)
        } else {
            0
        };
        off = fib_rg_lw_start.checked_add(cslw.checked_mul(4)?)?; // past fibRgLw

        // `cbRgFcLcb` (count of 8-byte fc/lcb pairs) then the blob itself.
        let cb_rg_fc_lcb = read_u16(w, off)? as usize;
        let blob = off.checked_add(2)?; // start of fibRgFcLcbBlob

        // FibRgFcLcb97 field offsets (each an 8-byte fc/lcb pair) from the blob
        // start (MS-DOC §2.5.5). Indices below are the pair ordinals × 8.
        // fcStshf is pair 1, fcPlcfBteChpx pair 12, fcPlcfBtePapx pair 13,
        // fcClx pair 33, fcPlfLst pair 73, fcPlfLfo pair 74.
        //
        // A pair beyond `cbRgFcLcb` (older writers, or a minimal FIB header
        // whose count-prefixed arrays are all zero) does not exist — and a
        // pair whose bytes run past the stream is unreadable. Both mean the
        // same thing as a written `(0, 0)` pair: the structure is absent
        // (`lcb == 0` is every downstream parser's "not present" case). So a
        // missing pair degrades to `(0, 0)` rather than failing the FIB: a
        // valid FIB header alone still yields the empty one-page document, and
        // nothing ever reads text bytes as bogus offsets.
        let pair = |idx: usize| -> Option<(u32, u32)> {
            if idx >= cb_rg_fc_lcb {
                return None;
            }
            let base = blob.checked_add(idx.checked_mul(8)?)?;
            Some((read_u32(w, base)?, read_u32(w, base.checked_add(4)?)?))
        };
        let (fc_stshf, lcb_stshf) = pair(1).unwrap_or((0, 0));
        let (fc_plcf_bte_chpx, lcb_plcf_bte_chpx) = pair(12).unwrap_or((0, 0));
        let (fc_plcf_bte_papx, lcb_plcf_bte_papx) = pair(13).unwrap_or((0, 0));
        let (fc_clx, lcb_clx) = pair(33).unwrap_or((0, 0));
        let (fc_plcspa_mom, lcb_plcspa_mom) = pair(40).unwrap_or((0, 0));
        let (fc_plcftxbx_txt, _) = pair(56).unwrap_or((0, 0));
        // List tables are optional (Word 97+): absent ⇒ zeros ⇒ "no lists".
        let (fc_plf_lst, lcb_plf_lst) = pair(73).unwrap_or((0, 0));
        let (fc_plf_lfo, lcb_plf_lfo) = pair(74).unwrap_or((0, 0));

        Some(Fib {
            n_fib,
            which_table_stream,
            ccp_text,
            ccp_txbx,
            fc_plcspa_mom,
            lcb_plcspa_mom,
            fc_plcftxbx_txt,
            fc_clx,
            lcb_clx,
            fc_plcf_bte_chpx,
            lcb_plcf_bte_chpx,
            fc_plcf_bte_papx,
            lcb_plcf_bte_papx,
            fc_stshf,
            lcb_stshf,
            fc_plf_lst,
            lcb_plf_lst,
            fc_plf_lfo,
            lcb_plf_lfo,
        })
    }
}

// ===========================================================================
// Piece table (CLX / Plcfpcd) + logical-text reassembly (MS-DOC §2.8.35, §2.9.177)
// ===========================================================================

/// One text piece: the half-open character-position range it covers and where its
/// bytes live in `WordDocument` (decoded as CP1252 when `cp1252`, else UTF-16LE).
#[derive(Debug, Clone)]
struct Piece {
    /// First character position (inclusive) this piece covers.
    cp_start: u32,
    /// One past the last character position (exclusive).
    cp_end: u32,
    /// Byte offset of the piece's first character within `WordDocument`.
    fc: u32,
    /// `true` ⇒ 8-bit CP1252 (one byte/char); `false` ⇒ UTF-16LE (two bytes/char).
    cp1252: bool,
}

/// The reassembled logical document text plus, for each character, its byte offset
/// in `WordDocument` (the key the CHPX/PAPX bin tables index on).
#[derive(Debug, Default)]
struct DocText {
    /// Decoded characters in character-position order.
    chars: Vec<char>,
    /// `fc[i]` = byte offset of `chars[i]` in `WordDocument`.
    fc: Vec<u32>,
}

/// Decode the piece table from the `CLX` and reassemble the document text.
///
/// Falls back to a single UTF-16 piece spanning `ccpText` (anchored at the FIB
/// header end, offset `0x200`) when the CLX is absent/empty/malformed — the
/// simplest valid layout for a tiny Word file with no complex-file part.
fn build_text(word: &[u8], table: &[u8], fib: &Fib) -> DocText {
    // Textbox CPs follow the main story. Reading both is necessary for a DOC
    // whose main story carries only drawn-object anchors.
    let bound = fib.ccp_text.saturating_add(fib.ccp_txbx);
    let pieces = parse_piece_table(table, fib).unwrap_or_default();
    let pieces = if pieces.is_empty() {
        // Single UTF-16 piece across the whole text, starting just past the FIB.
        vec![Piece {
            cp_start: 0,
            cp_end: bound,
            fc: 0x200,
            cp1252: false,
        }]
    } else {
        pieces
    };

    let mut out = DocText::default();
    for p in &pieces {
        let count = (p.cp_end.saturating_sub(p.cp_start) as usize)
            .min(bound.saturating_sub(p.cp_start) as usize);
        if count == 0 {
            continue;
        }
        if p.cp1252 {
            // One byte per character; map each through CP1252.
            for i in 0..count {
                let byte_off = (p.fc as usize).saturating_add(i);
                let Some(&b) = word.get(byte_off) else { break };
                out.chars.push(cp1252_decode(b));
                out.fc.push(byte_off as u32);
            }
        } else {
            // Two bytes per character (UTF-16LE). Lone surrogates are dropped.
            for i in 0..count {
                let byte_off = (p.fc as usize).checked_add(i.saturating_mul(2));
                let Some(byte_off) = byte_off else { break };
                let Some(cu) = read_u16(word, byte_off) else {
                    break;
                };
                if let Some(ch) = char::from_u32(cu as u32) {
                    out.chars.push(ch);
                    out.fc.push(byte_off as u32);
                }
            }
        }
    }
    out
}

/// Parse the `CLX` at `fcClx` in the table stream: skip leading `clxtPrc` (`0x01`)
/// property blocks, then read the `clxtPlcfpcd` (`0x02`) `Plcfpcd` into pieces.
/// Returns `None` if the CLX is absent or no `Plcfpcd` is present.
fn parse_piece_table(table: &[u8], fib: &Fib) -> Option<Vec<Piece>> {
    if fib.lcb_clx == 0 {
        return None;
    }
    let start = fib.fc_clx as usize;
    let end = start.checked_add(fib.lcb_clx as usize)?;
    let clx = table.get(start..end.min(table.len()))?;

    let mut off = 0usize;
    // The CLX is a sequence of `Prc` (tag `0x01`) then exactly one `Pcdt`
    // (tag `0x02`). Skip every `Prc`: tag byte + `cbGrpprl` (u16) + that many bytes.
    while off < clx.len() {
        match clx[off] {
            0x01 => {
                let cb = read_u16(clx, off.checked_add(1)?)? as usize;
                off = off.checked_add(3)?.checked_add(cb)?;
            }
            0x02 => {
                // Pcdt: tag (1) + lcb (u32) + Plcfpcd (lcb bytes).
                let lcb = read_u32(clx, off.checked_add(1)?)? as usize;
                let pl_start = off.checked_add(5)?;
                let pl_end = pl_start.checked_add(lcb)?;
                let plcfpcd = clx.get(pl_start..pl_end.min(clx.len()))?;
                return Some(parse_plcfpcd(plcfpcd));
            }
            _ => return None, // unknown tag ⇒ give up (fall back to single piece)
        }
    }
    None
}

/// Parse a `Plcfpcd`: `n+1` little-endian `u32` CPs followed by `n` 8-byte `Pcd`s.
/// Each `Pcd`'s `fc.fc` field encodes the byte offset *and* the CP1252/UTF-16 flag.
fn parse_plcfpcd(pl: &[u8]) -> Vec<Piece> {
    // A `PLC` of n `Pcd`s has size `(n+1)*4 + n*8` ⇒ `n = (size - 4) / 12`.
    if pl.len() < 4 + 8 {
        return Vec::new();
    }
    let n = (pl.len() - 4) / 12;
    if n == 0 {
        return Vec::new();
    }
    let cps_bytes = 4 * (n + 1);
    let mut pieces = Vec::with_capacity(n);
    for i in 0..n {
        let cp_start = read_u32(pl, i * 4).unwrap_or(0);
        let cp_end = read_u32(pl, (i + 1) * 4).unwrap_or(cp_start);
        let pcd_off = cps_bytes + i * 8;
        // Pcd: u16 flags, then `fc` (a 4-byte FcCompressed) at +2, then PRM at +6.
        let Some(fc_compressed) = read_u32(pl, pcd_off + 2) else {
            continue;
        };
        // FcCompressed: bit 30 (`fCompressed`) ⇒ CP1252, and the real byte offset
        // is `(fc & 0x3FFF_FFFF) / 2`. Otherwise the offset is `fc` and the text
        // is UTF-16LE.
        let cp1252 = fc_compressed & 0x4000_0000 != 0;
        let fc = if cp1252 {
            (fc_compressed & 0x3FFF_FFFF) / 2
        } else {
            fc_compressed
        };
        pieces.push(Piece {
            cp_start,
            cp_end,
            fc,
            cp1252,
        });
    }
    pieces
}

// ===========================================================================
// Bin tables → FKP pages → CHPX / PAPX (MS-DOC §2.8.6, §2.9.4, §2.9.177)
// ===========================================================================

/// A character-formatting run over a half-open byte range `[fc_start, fc_end)` in
/// `WordDocument`, with the resolved [`CharStyle`].
#[derive(Debug, Clone)]
struct ChpRun {
    fc_start: u32,
    fc_end: u32,
    style: CharStyle,
}

/// A paragraph-formatting run over a half-open byte range, with the resolved
/// paragraph alignment.
#[derive(Debug, Clone)]
struct PapRun {
    fc_start: u32,
    fc_end: u32,
    align: model::Align,
    table_row_end: bool,
    col_widths: Vec<f64>,
    cell_shading: Vec<Option<[f64; 3]>>,
    /// `sprmPIlfo`: 1-based index into the `PlfLfo` (0 ⇒ not a list member).
    ilfo: u16,
    /// `sprmPIlvl`: the list level (0–8) within the resolved list.
    ilvl: u8,
}

/// Read a `PlcfBteChpx`/`PlcfBtePapx` bin table: it is a `PLC` of `u32` FC keys
/// (`n+1` of them) followed by `n` `PnFkpChpx`/`PnFkpPapx` entries (each a 4-byte
/// value whose low 22 bits — `pn` — give the FKP page number; the FKP itself
/// lives at `pn * 512` in `WordDocument`). Returns the list of FKP page numbers.
fn bin_table_fkp_pages(table: &[u8], fc: u32, lcb: u32) -> Vec<u32> {
    if lcb == 0 {
        return Vec::new();
    }
    let start = fc as usize;
    let Some(end) = start.checked_add(lcb as usize) else {
        return Vec::new();
    };
    let Some(plc) = table.get(start..end.min(table.len())) else {
        return Vec::new();
    };
    // size = (n+1)*4 + n*4 = 8n + 4 ⇒ n = (size - 4) / 8.
    if plc.len() < 8 {
        return Vec::new();
    }
    let n = (plc.len() - 4) / 8;
    let keys_bytes = 4 * (n + 1);
    let mut pages = Vec::with_capacity(n);
    for i in 0..n {
        let off = keys_bytes + i * 4;
        if let Some(v) = read_u32(plc, off) {
            // `pn` is the low 22 bits of the PnFkp* (MS-DOC §2.9.180).
            pages.push(v & 0x003F_FFFF);
        }
    }
    pages
}

/// Parse all CHPX runs by walking the FKP pages named by the `PlcfBteChpx`. Each
/// run starts from `base` (the style-sheet default-paragraph character defaults)
/// so a run carrying only a delta sprm still inherits the document default.
fn parse_chpx_runs(word: &[u8], table: &[u8], fib: &Fib, base: &CharStyle) -> Vec<ChpRun> {
    let pages = bin_table_fkp_pages(table, fib.fc_plcf_bte_chpx, fib.lcb_plcf_bte_chpx);
    let mut runs = Vec::new();
    for pn in pages {
        parse_chpx_fkp(word, pn, base, &mut runs);
    }
    runs.sort_by_key(|r| r.fc_start);
    runs
}

/// Parse all PAPX runs by walking the FKP pages named by the `PlcfBtePapx`.
fn parse_papx_runs(word: &[u8], table: &[u8], fib: &Fib) -> Vec<PapRun> {
    let pages = bin_table_fkp_pages(table, fib.fc_plcf_bte_papx, fib.lcb_plcf_bte_papx);
    let mut runs = Vec::new();
    for pn in pages {
        parse_papx_fkp(word, pn, &mut runs);
    }
    runs.sort_by_key(|r| r.fc_start);
    runs
}

/// Parse the style-sheet (`STSH` at `fcStshf` in the table stream) and return the
/// character defaults of the **default paragraph style** (istd 0, "Normal").
///
/// STSH layout (MS-DOC §2.9.271): a `cbStshi` (u16) length prefix, then the
/// `STSHI` header (whose first two fields are `cstd` (u16, the STD count) and
/// `cbSTDBaseInFile` (u16)), then the array of STDs. Each STD is a `cbStd` (u16)
/// length-prefix followed by `cbStd` bytes: an `STDF` base (`cbSTDBaseInFile`
/// bytes, ≥ 8) then the style name (an MS-DOC `Xst` / `xstzName`) then the
/// `grpprl`s. Style 0 is the document default paragraph style, so its character
/// `grpprl` carries the document-wide default size/colour/etc.
///
/// This walks just far enough to reach STD 0's `grpprl` and feeds its character
/// `sprm`s through [`apply_chpx`]. Anything missing/garbled ⇒ the model default
/// [`CharStyle`] (no panic). Paragraph defaults from the style sheet (alignment,
/// indents) are **not** lowered here — only the character base — keeping the
/// "stylesheet base styles are a bonus" scope tight (see the module docs).
fn parse_stshf_base_style(table: &[u8], fib: &Fib) -> CharStyle {
    let mut base = CharStyle::default();
    if fib.lcb_stshf < 2 {
        return base;
    }
    let start = fib.fc_stshf as usize;
    let Some(end) = start.checked_add(fib.lcb_stshf as usize) else {
        return base;
    };
    let Some(stsh) = table.get(start..end.min(table.len())) else {
        return base;
    };

    // `cbStshi` length-prefix, then the STSHI header.
    let Some(cb_stshi) = read_u16(stsh, 0) else {
        return base;
    };
    let stshi_start = 2usize;
    // `cbSTDBaseInFile` is the STSHI's second u16 (after `cstd`).
    let Some(cb_std_base) = read_u16(stsh, stshi_start + 2) else {
        return base;
    };
    // STD array begins right after the STSHI header.
    let std_array = match stshi_start.checked_add(cb_stshi as usize) {
        Some(off) if off <= stsh.len() => off,
        _ => return base,
    };

    // STD 0: `cbStd` (u16) length, then `cbStd` bytes of STDF + name + grpprls.
    let Some(cb_std) = read_u16(stsh, std_array) else {
        return base;
    };
    if cb_std == 0 {
        return base; // an empty STD ⇒ no overrides; keep the model default
    }
    let std_body_start = std_array + 2;
    let std_body_end = match std_body_start.checked_add(cb_std as usize) {
        Some(e) if e <= stsh.len() => e,
        _ => return base,
    };
    let std = &stsh[std_body_start..std_body_end];

    // After the STDF base comes the style name as an `Xst`: a `cch` (u16) count of
    // UTF-16 units, then `cch` units, then a terminating NUL unit. Skip it to reach
    // the grpprls, then skip the paragraph grpprl to reach the character grpprl.
    let base_off = cb_std_base as usize;
    let Some(cch) = read_u16(std, base_off) else {
        return base;
    };
    // name bytes = 2 (cch) + cch*2 (units) + 2 (NUL terminator).
    let name_bytes = 2usize
        .checked_add((cch as usize).saturating_mul(2))
        .and_then(|n| n.checked_add(2));
    let Some(name_bytes) = name_bytes else {
        return base;
    };
    let grpprls_start = match base_off.checked_add(name_bytes) {
        Some(o) if o <= std.len() => o,
        _ => return base,
    };

    // The grpprls follow as a packed area. For a paragraph style the area holds a
    // PAPX (`sprmP*`) and a CHPX (`sprmC*`); rather than guess the PAPX/CHPX split
    // (which varies by format), scan every `sprm` in the remaining bytes and apply
    // the character ones — `apply_chpx` ignores non-character opcodes, and
    // `for_each_sprm` advances by each opcode's true operand length, so a leading
    // paragraph sprm is stepped over cleanly. This yields the default character
    // properties regardless of the split.
    apply_chpx(&std[grpprls_start..], &mut base);
    base
}

/// Borrow the 512-byte FKP page `pn` from `WordDocument`, length-checked.
fn fkp_page(word: &[u8], pn: u32) -> Option<&[u8]> {
    let base = (pn as usize).checked_mul(512)?;
    let end = base.checked_add(512)?;
    word.get(base..end)
}

/// Parse one **CHPX FKP** page (MS-DOC §2.9.4): the last byte `crun` is the run
/// count; the first `crun+1` `u32`s are the FC boundaries; then `crun` 1-byte
/// `BX` word-offsets (each pointing at a `ChpxFkp` = `cb` byte + that many grpprl
/// bytes) — a `BX` of `0` means "no exceptions" (default formatting).
fn parse_chpx_fkp(word: &[u8], pn: u32, base: &CharStyle, out: &mut Vec<ChpRun>) {
    let Some(page) = fkp_page(word, pn) else {
        return;
    };
    let crun = page[511] as usize;
    if crun == 0 {
        return;
    }
    // FC boundaries occupy `(crun+1)*4` bytes; the `crun` BX bytes follow.
    let fc_area = (crun + 1) * 4;
    let bx_area_end = fc_area + crun; // one BX byte per run
    if bx_area_end > 511 {
        return; // malformed page; refuse rather than misread
    }
    for i in 0..crun {
        let Some(fc_start) = read_u32(page, i * 4) else {
            continue;
        };
        let Some(fc_end) = read_u32(page, (i + 1) * 4) else {
            continue;
        };
        if fc_end <= fc_start {
            continue;
        }
        let word_off = page[fc_area + i] as usize;
        let mut style = base.clone();
        if word_off != 0 {
            let chpx_off = word_off * 2; // BX offset is in 2-byte words
            if let Some(grpprl) = chpx_at(page, chpx_off) {
                apply_chpx(grpprl, &mut style);
            }
        }
        out.push(ChpRun {
            fc_start,
            fc_end,
            style,
        });
    }
}

/// Borrow a `ChpxFkp` grpprl at byte offset `off` within an FKP page: a `cb`
/// length byte followed by `cb` bytes of `sprm`s. `None` if it runs past the page.
fn chpx_at(page: &[u8], off: usize) -> Option<&[u8]> {
    let cb = *page.get(off)? as usize;
    let start = off.checked_add(1)?;
    let end = start.checked_add(cb)?;
    page.get(start..end)
}

/// Parse one **PAPX FKP** page (MS-DOC §2.9.177): like the CHPX FKP but each run's
/// `BX` is a 13-byte structure whose first byte `wOffset` (×2) locates a `PapxFkp`
/// = a `cb` byte (where `cb==0` means a following 2-byte `cb` ×2) then `istd`
/// (u16) then the grpprl bytes.
fn parse_papx_fkp(word: &[u8], pn: u32, out: &mut Vec<PapRun>) {
    let Some(page) = fkp_page(word, pn) else {
        return;
    };
    let crun = page[511] as usize;
    if crun == 0 {
        return;
    }
    let fc_area = (crun + 1) * 4;
    let bx_area_end = fc_area + crun * 13; // BX is 13 bytes for PAPX
    if bx_area_end > 511 {
        return;
    }
    for i in 0..crun {
        let Some(fc_start) = read_u32(page, i * 4) else {
            continue;
        };
        let Some(fc_end) = read_u32(page, (i + 1) * 4) else {
            continue;
        };
        if fc_end <= fc_start {
            continue;
        }
        let bx_off = fc_area + i * 13;
        let mut align = model::Align::Left;
        let mut table_row_end = false;
        let mut col_widths = Vec::new();
        let mut cell_shading = Vec::new();
        let mut ilfo = 0u16;
        let mut ilvl = 0u8;
        if let Some(&w_offset) = page.get(bx_off) {
            if w_offset != 0 {
                if let Some(grpprl) = papx_grpprl_at(page, w_offset as usize * 2) {
                    apply_papx(grpprl, &mut align, &mut table_row_end);
                    table_layout(grpprl, &mut col_widths, &mut cell_shading);
                    apply_papx_list(grpprl, &mut ilfo, &mut ilvl);
                }
            }
        }
        out.push(PapRun {
            fc_start,
            fc_end,
            align,
            table_row_end,
            col_widths,
            cell_shading,
            ilfo,
            ilvl,
        });
    }
}

/// Borrow a `PapxInFkp` grpprl at byte offset `off`: `cb` byte; if `cb != 0` the
/// grpprl size is `2*cb - 1` and `istd`+grpprl follow the `cb` byte; if `cb == 0`
/// a 2-byte `cb` follows and the size is `2*cb`. The leading `istd` (u16) is
/// skipped, returning only the `sprm` bytes.
fn papx_grpprl_at(page: &[u8], off: usize) -> Option<&[u8]> {
    let cb = *page.get(off)? as usize;
    let (size, body_off) = if cb != 0 {
        // grpprl byte length = 2*cb - 1; body starts right after the cb byte and
        // begins with the 2-byte `istd`.
        (cb.checked_mul(2)?.checked_sub(1)?, off.checked_add(1)?)
    } else {
        let cb2 = *page.get(off.checked_add(1)?)? as usize;
        (cb2.checked_mul(2)?, off.checked_add(2)?)
    };
    // The body is `istd` (2 bytes) + grpprl. Skip the istd.
    let grpprl_len = size.checked_sub(2)?;
    let start = body_off.checked_add(2)?;
    let end = start.checked_add(grpprl_len)?;
    page.get(start..end)
}

// ===========================================================================
// sprm decoding (MS-DOC §2.6.1, §2.9.255) — the common character/paragraph sprms
// ===========================================================================

/// Decode one sprm's operand size from its 16-bit opcode's `spra` field (bits
/// 13–15), per MS-DOC §2.6.1. Returns the operand byte length, or `None` for the
/// variable-length case (`spra == 6`, handled by reading a leading length byte).
fn sprm_operand_len(opcode: u16) -> Option<usize> {
    match (opcode >> 13) & 0x7 {
        0 | 1 => Some(1),     // 0 = toggle/operation (1 byte), 1 = 1-byte
        2 | 4 | 5 => Some(2), // 2-byte
        3 => Some(4),         // 4-byte (e.g. sprmCCv colour, a 4-byte COLORREF)
        6 => None,            // variable: a length byte precedes the operand
        7 => Some(3),         // 3-byte
        _ => Some(0),
    }
}

/// Iterate a `grpprl` (a packed sequence of `sprm`s), calling `f(opcode, operand)`
/// for each. Bounded and bounds-checked; a malformed length ends iteration.
fn for_each_sprm(grpprl: &[u8], mut f: impl FnMut(u16, &[u8])) {
    let mut off = 0usize;
    // Cap iterations to the byte length (each sprm consumes ≥ 2 bytes).
    let mut guard = grpprl.len().saturating_add(1);
    while off + 2 <= grpprl.len() && guard > 0 {
        guard -= 1;
        let opcode = u16::from_le_bytes([grpprl[off], grpprl[off + 1]]);
        let body = off + 2;
        let (operand_len, len_prefix) = match sprm_operand_len(opcode) {
            Some(n) => (n, 0usize),
            None if opcode == 0xD608 => {
                let Some(cb) = read_u16(grpprl, body) else {
                    break;
                };
                (cb.saturating_sub(1) as usize, 2usize)
            }
            None => {
                // Variable length: a single length byte precedes the operand.
                let Some(&n) = grpprl.get(body) else { break };
                (n as usize, 1usize)
            }
        };
        let operand_start = body + len_prefix;
        let operand_end = operand_start.saturating_add(operand_len);
        if operand_end > grpprl.len() {
            break;
        }
        f(opcode, &grpprl[operand_start..operand_end]);
        off = operand_end;
    }
}

/// Apply a CHPX `grpprl` to a [`CharStyle`]: the common character `sprm`s
/// (bold/italic/underline/size/colour). Unknown `sprm`s are ignored.
fn apply_chpx(grpprl: &[u8], style: &mut CharStyle) {
    for_each_sprm(grpprl, |opcode, operand| match opcode {
        // sprmCFBold (0x0835): toggle bold. Operand 0/1 = off/on; 128/129 = "as
        // style"/"negate style" — treat the low bit as the boolean.
        0x0835 => style.bold = toggle_bool(operand, style.bold),
        // sprmCFItalic (0x0836): toggle italic.
        0x0836 => style.italic = toggle_bool(operand, style.italic),
        // sprmCKul (0x2A3E): underline kind. 0 = none; anything else = underlined.
        0x2A3E => style.underline = operand.first().is_some_and(|&v| v != 0),
        // sprmCFStrike (0x0837): toggle strike-through.
        0x0837 => style.strike = toggle_bool(operand, style.strike),
        // sprmCHps (0x4A43): font size in half-points (u16) ⇒ points.
        0x4A43 => {
            if let Some(hps) = read_u16(operand, 0) {
                if hps > 0 {
                    style.size_pt = hps as f64 / 2.0;
                }
            }
        }
        // sprmCCv (0x6870): a 4-byte COLORREF (`0x00bbggrr` little-endian ⇒ bytes
        // R, G, B, 0). `rgb_from_operand` reads the first three bytes as R,G,B.
        0x6870 => {
            if let Some(rgb) = rgb_from_operand(operand) {
                style.color = Some(rgb);
            }
        }
        // sprmCIco (0x2A42): one of the 16 classic Word palette colours (1-byte).
        0x2A42 => {
            if let Some(&ico) = operand.first() {
                if let Some(rgb) = ico_color(ico) {
                    style.color = Some(rgb);
                }
            }
        }
        _ => {}
    });
}

fn tdef_table_widths(operand: &[u8]) -> Vec<f64> {
    let count = operand.first().copied().unwrap_or(0) as usize;
    if count == 0 || count > 63 || operand.len() < 1 + (count + 1) * 2 {
        return Vec::new();
    }
    let mut widths = Vec::with_capacity(count);
    for index in 0..count {
        let left = read_u16(operand, 1 + index * 2).unwrap_or(0) as i16 as i32;
        let right = read_u16(operand, 3 + index * 2).unwrap_or(0) as i16 as i32;
        widths.push((right - left).max(0) as f64 / 20.0);
    }
    widths
}

fn def_table_shading(operand: &[u8], offset: usize) -> Vec<Option<[f64; 3]>> {
    operand
        .chunks_exact(10)
        .skip(offset)
        .map(|shd| {
            if shd.get(7) == Some(&0xFF) {
                None
            } else {
                rgb_from_operand(&shd[4..8])
            }
        })
        .collect()
}

fn table_layout(
    grpprl: &[u8],
    col_widths: &mut Vec<f64>,
    cell_shading: &mut Vec<Option<[f64; 3]>>,
) {
    for_each_sprm(grpprl, |opcode, operand| match opcode {
        0xD608 => *col_widths = tdef_table_widths(operand),
        0xD612 => *cell_shading = def_table_shading(operand, 0),
        0xD616 => {
            cell_shading.resize(22, None);
            cell_shading.extend(def_table_shading(operand, 0));
        }
        0xD60C => {
            cell_shading.resize(44, None);
            cell_shading.extend(def_table_shading(operand, 0));
        }
        _ => {}
    });
}

/// Apply a PAPX `grpprl`, extracting paragraph alignment (`sprmPJc`) and the
/// table row-end flags (`sprmPFTtp` and `sprmPFInnerTtp`).
fn apply_papx(grpprl: &[u8], align: &mut model::Align, table_row_end: &mut bool) {
    for_each_sprm(grpprl, |opcode, operand| {
        if opcode == 0x2417 || opcode == 0x244C {
            *table_row_end = operand.first().is_some_and(|value| *value != 0);
        }
        // sprmPJc80 (0x2403) and sprmPJc (0x2461) both carry the justification
        // code as a 1-byte operand: 0=left, 1=center, 2=right, 3/4=justify.
        if opcode == 0x2403 || opcode == 0x2461 {
            if let Some(&jc) = operand.first() {
                *align = match jc {
                    1 => model::Align::Center,
                    2 => model::Align::Right,
                    3 | 4 | 5 | 7 | 8 | 9 => model::Align::Justify,
                    _ => model::Align::Left,
                };
            }
        }
    });
}

/// Apply the list-membership `sprm`s of a PAPX `grpprl`: `sprmPIlfo` (`0x460B`,
/// a 1-based index into the `PlfLfo`, 0 ⇒ not a list) and `sprmPIlvl`
/// (`0x260A`, the level within the list, 0–8). Any other `sprm` is ignored.
fn apply_papx_list(grpprl: &[u8], ilfo: &mut u16, ilvl: &mut u8) {
    for_each_sprm(grpprl, |opcode, operand| match opcode {
        0x460B => {
            if let Some(v) = read_u16(operand, 0) {
                *ilfo = v;
            }
        }
        0x260A => {
            if let Some(&v) = operand.first() {
                *ilvl = v;
            }
        }
        _ => {}
    });
}

/// Resolve a toggle `sprm`'s operand against the current value: `0` ⇒ false,
/// `1` ⇒ true, `0x80` ⇒ keep (use style default = current), `0x81` ⇒ negate.
fn toggle_bool(operand: &[u8], current: bool) -> bool {
    match operand.first() {
        Some(0) => false,
        Some(1) => true,
        Some(0x80) => current,
        Some(0x81) => !current,
        _ => current,
    }
}

/// Build an RGB triple (`0.0..=1.0`) from a 3- or 4-byte colour operand (R,G,B in
/// the first three bytes). `None` if too short.
fn rgb_from_operand(operand: &[u8]) -> Option<[f64; 3]> {
    if operand.len() < 3 {
        return None;
    }
    Some([
        operand[0] as f64 / 255.0,
        operand[1] as f64 / 255.0,
        operand[2] as f64 / 255.0,
    ])
}

/// Map a classic Word `Ico` palette index (1–16; 0 = "auto") to RGB. Returns
/// `None` for `0`/out-of-range so the model keeps its default (black).
fn ico_color(ico: u8) -> Option<[f64; 3]> {
    // MS-DOC §2.9.123: 0=auto, then black, blue, cyan, green, magenta, red,
    // yellow, white, dark variants, then grey shades.
    let rgb255: [u8; 3] = match ico {
        1 => [0x00, 0x00, 0x00],  // black
        2 => [0x00, 0x00, 0xFF],  // blue
        3 => [0x00, 0xFF, 0xFF],  // cyan
        4 => [0x00, 0xFF, 0x00],  // green
        5 => [0xFF, 0x00, 0xFF],  // magenta
        6 => [0xFF, 0x00, 0x00],  // red
        7 => [0xFF, 0xFF, 0x00],  // yellow
        8 => [0xFF, 0xFF, 0xFF],  // white
        9 => [0x00, 0x00, 0x80],  // dark blue
        10 => [0x00, 0x80, 0x80], // dark cyan
        11 => [0x00, 0x80, 0x00], // dark green
        12 => [0x80, 0x00, 0x80], // dark magenta
        13 => [0x80, 0x00, 0x00], // dark red
        14 => [0x80, 0x80, 0x00], // dark yellow (olive)
        15 => [0x80, 0x80, 0x80], // dark grey
        16 => [0xC0, 0xC0, 0xC0], // light grey
        _ => return None,
    };
    Some([
        rgb255[0] as f64 / 255.0,
        rgb255[1] as f64 / 255.0,
        rgb255[2] as f64 / 255.0,
    ])
}

// ===========================================================================
// List tables — PlfLst/LVL (definitions) + PlfLfo/LFOLVL (overrides)
// (MS-DOC §2.9.169–2.9.179, "Determining List Formatting of a Paragraph")
// ===========================================================================

/// One parsed `LVL`: the level's start-at, number format (`nfc`), and raw
/// number-text template (`xst`). In `text`, the chars `\u{0}..=\u{8}` are the
/// level-number placeholders (char value = the referenced level).
#[derive(Debug, Clone, Default)]
struct LvlDef {
    start_at: u32,
    nfc: u8,
    text: Vec<char>,
}

/// One list definition: the `LSTF`'s `lsid` plus its `LVL`s (one for a simple
/// list, nine for a multi-level one — fewer when the LVL array is truncated).
#[derive(Debug, Clone, Default)]
struct LstDef {
    lsid: i32,
    levels: Vec<LvlDef>,
}

/// One `LFO`: links paragraphs (via their `ilfo`) to an `LSTF` (via `lsid`),
/// with optional per-level start-at overrides from its `LFOLVL` records.
#[derive(Debug, Clone, Default)]
struct LfoDef {
    lsid: i32,
    /// `(level, start_at)` pairs from `LFOLVL` records with `fStartAt` set.
    start_overrides: Vec<(u8, u32)>,
}

impl LfoDef {
    /// The start-at override for `level`, if the `LFOData` carries one.
    fn start_override(&self, level: usize) -> Option<u32> {
        self.start_overrides
            .iter()
            .find(|&&(lvl, _)| usize::from(lvl) == level)
            .map(|&(_, start)| start)
    }
}

/// The document's list tables: the `PlfLst` definitions and the `PlfLfo`
/// indirection/overrides.
#[derive(Debug, Default)]
struct ListTables {
    lsts: Vec<LstDef>,
    lfos: Vec<LfoDef>,
}

impl ListTables {
    fn parse(table: &[u8], fib: &Fib) -> ListTables {
        ListTables {
            lsts: parse_plf_lst(table, fib.fc_plf_lst, fib.lcb_plf_lst),
            lfos: parse_plf_lfo(table, fib.fc_plf_lfo, fib.lcb_plf_lfo),
        }
    }

    /// Resolve a paragraph's `ilfo` (1-based) to its `(LFO, LST)` pair.
    fn resolve(&self, ilfo: u16) -> Option<(&LfoDef, &LstDef)> {
        if ilfo == 0 {
            return None;
        }
        let lfo = self.lfos.get(usize::from(ilfo) - 1)?;
        let lst = self.lsts.iter().find(|lst| lst.lsid == lfo.lsid)?;
        Some((lfo, lst))
    }
}

/// Parse the `PlfLst` at `fc`: a `cLst` (u16) count, then that many 28-byte
/// `LSTF`s (`lsid`, `tplc`, `rgistdPara`, flags, `grfhic`). The `LVL` array is
/// appended right after the PlfLst (at `fc + lcb`), in LSTF order — one LVL
/// per simple list (`fSimpleList` = flags bit 0), nine per multi-level list.
/// A truncated LVL ends its list's level array (never panics).
fn parse_plf_lst(table: &[u8], fc: u32, lcb: u32) -> Vec<LstDef> {
    let mut defs = Vec::new();
    if lcb < 2 {
        return defs;
    }
    let start = fc as usize;
    let Some(end) = start.checked_add(lcb as usize) else {
        return defs;
    };
    let Some(plf) = table.get(start..end.min(table.len())) else {
        return defs;
    };
    let Some(c_lst) = read_u16(plf, 0) else {
        return defs;
    };
    let mut heads: Vec<(i32, bool)> = Vec::new();
    for i in 0..c_lst as usize {
        let Some(base) = 2usize.checked_add(i.saturating_mul(28)) else {
            break;
        };
        let Some(lsid) = read_u32(plf, base) else {
            break;
        };
        let f_simple = plf.get(base + 26).is_some_and(|flags| flags & 0x01 != 0);
        heads.push((lsid as i32, f_simple));
    }
    let mut off = end;
    for (lsid, f_simple) in heads {
        let count = if f_simple { 1 } else { 9 };
        let mut levels = Vec::with_capacity(count);
        for _ in 0..count {
            match parse_lvl(table, off) {
                Some((lvl, len)) => {
                    levels.push(lvl);
                    off += len;
                }
                None => break,
            }
        }
        defs.push(LstDef { lsid, levels });
    }
    defs
}

/// Parse one `LVL` at `off`, returning the level and its total byte length.
/// Layout: 28-byte `LVLF` (`iStartAt`, `nfc`, flags, `rgbxchNums`,
/// `ixchFollow`, `dxaIndentSav`, `unused2`, `cbGrpprlChpx`, `cbGrpprlPapx`,
/// `ilvlRestartLim`, `grfhic`), then `grpprlPapx`, then `grpprlChpx`, then the
/// `Xst` number text (`cch` u16 + `cch` UTF-16 units).
fn parse_lvl(buf: &[u8], off: usize) -> Option<(LvlDef, usize)> {
    let len = lvl_len(buf, off)?;
    let start_at = read_u32(buf, off)?;
    let nfc = *buf.get(off.checked_add(4)?)?;
    let cb_chpx = usize::from(*buf.get(off.checked_add(24)?)?);
    let cb_papx = usize::from(*buf.get(off.checked_add(25)?)?);
    let text_start = off.checked_add(28 + cb_papx + cb_chpx + 2)?;
    let text = buf.get(text_start..off.checked_add(len)?)?;
    let text: Vec<char> = text
        .chunks_exact(2)
        .map(|pair| {
            let unit = u16::from_le_bytes([pair[0], pair[1]]);
            char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')
        })
        .collect();
    Some((
        LvlDef {
            start_at,
            nfc,
            text,
        },
        len,
    ))
}

/// The byte length of the `LVL` at `off`, or `None` if any length field runs
/// past `buf` (truncated/corrupt record).
fn lvl_len(buf: &[u8], off: usize) -> Option<usize> {
    let cb_chpx = usize::from(*buf.get(off.checked_add(24)?)?);
    let cb_papx = usize::from(*buf.get(off.checked_add(25)?)?);
    let body = off
        .checked_add(28)?
        .checked_add(cb_papx)?
        .checked_add(cb_chpx)?;
    let cch = usize::from(read_u16(buf, body)?);
    let text_bytes = cch.checked_mul(2)?;
    let end = body.checked_add(2)?.checked_add(text_bytes)?;
    if end > buf.len() {
        return None;
    }
    Some(end - off)
}

/// Parse the `PlfLfo` at `fc`: `lfoMac` (u32), then that many 16-byte `LFO`s
/// (`lsid`, unused, unused, `clfolvl`, …), then the `LFOData` array — each a
/// `cp` (ignored) followed by `clfolvl` `LFOLVL` records. An `LFOLVL` is an
/// 8-byte fixed part (`iStartAt`, then a flags byte whose low nibble is `iLvl`,
/// bit 4 `fStartAt`, bit 5 `fFormatting`, then `grfhic` + unused) plus, when
/// `fFormatting` is set, a full `LVL` (skipped here — only the start-at
/// overrides are applied; see the module scope notes). Truncation stops the
/// walk and keeps whatever was parsed.
fn parse_plf_lfo(table: &[u8], fc: u32, lcb: u32) -> Vec<LfoDef> {
    let mut lfos: Vec<LfoDef> = Vec::new();
    if lcb < 4 {
        return lfos;
    }
    let start = fc as usize;
    let Some(end) = start.checked_add(lcb as usize) else {
        return lfos;
    };
    let Some(plf) = table.get(start..end.min(table.len())) else {
        return lfos;
    };
    let Some(lfo_mac) = read_u32(plf, 0) else {
        return lfos;
    };
    let mut clfolvls: Vec<usize> = Vec::new();
    for i in 0..lfo_mac as usize {
        let Some(base) = 4usize.checked_add(i.saturating_mul(16)) else {
            break;
        };
        let (Some(lsid), Some(&clfolvl)) = (read_u32(plf, base), plf.get(base + 12)) else {
            break;
        };
        lfos.push(LfoDef {
            lsid: lsid as i32,
            start_overrides: Vec::new(),
        });
        clfolvls.push(usize::from(clfolvl));
    }
    let Some(mut off) = 4usize.checked_add((lfo_mac as usize).saturating_mul(16)) else {
        return lfos;
    };
    for (lfo, &clfolvl) in lfos.iter_mut().zip(&clfolvls) {
        let Some(past_cp) = off.checked_add(4) else {
            break;
        };
        off = past_cp;
        for _ in 0..clfolvl {
            let Some(flags_off) = off.checked_add(4) else {
                break;
            };
            let Some(flags) = plf.get(flags_off).copied() else {
                break;
            };
            let ilvl = flags & 0x0F;
            let f_start_at = flags & 0x10 != 0;
            let f_formatting = flags & 0x20 != 0;
            let mut advance = 8usize;
            if f_start_at && !f_formatting {
                // A start-at override (undefined when fFormatting is also set).
                if let Some(start_at) = read_u32(plf, off) {
                    if start_at <= 0x7FFF {
                        lfo.start_overrides.push((ilvl, start_at));
                    }
                }
            }
            if f_formatting {
                match lvl_len(plf, off + 8) {
                    Some(len) => advance += len,
                    None => break,
                }
            }
            match off.checked_add(advance) {
                Some(next) if next <= plf.len() => off = next,
                _ => break,
            }
        }
    }
    lfos
}

/// The marker shape of one level: ordered-ness, [`model::ListMarker`], the
/// single-template affixes, and the effective start-at (LFO override over the
/// `LVL`'s `iStartAt`). `None` for a static-text level (`nfc 0xFF`) — outside
/// the ordered/bullet subset.
#[derive(Debug, Clone, PartialEq)]
struct LevelMarker {
    ordered: bool,
    marker: model::ListMarker,
    suffix: Option<char>,
    prefix: Option<String>,
    start: u32,
}

fn level_marker(lfo: &LfoDef, lst: &LstDef, level: usize) -> Option<LevelMarker> {
    let lvl = lst.levels.get(level)?;
    match lvl.nfc {
        0xFF => None,
        0x17 => Some(LevelMarker {
            ordered: false,
            marker: model::ListMarker::Bullet(bullet_char(&lvl.text)),
            suffix: None,
            prefix: None,
            start: 1,
        }),
        nfc => {
            let (prefix, suffix) = marker_affixes(&lvl.text);
            Some(LevelMarker {
                ordered: true,
                marker: ordered_marker(nfc),
                suffix,
                prefix,
                start: lfo.start_override(level).unwrap_or(lvl.start_at),
            })
        }
    }
}

/// Map an ordered `MSONFC` to the model marker: arabic ⇒ decimal, roman/alpha
/// to their variants; every textual/exotic scheme approximates to decimal (the
/// model has no representation for them).
fn ordered_marker(nfc: u8) -> model::ListMarker {
    match nfc {
        0x01 => model::ListMarker::UpperRoman,
        0x02 => model::ListMarker::LowerRoman,
        0x03 => model::ListMarker::UpperAlpha,
        0x04 => model::ListMarker::LowerAlpha,
        _ => model::ListMarker::Decimal,
    }
}

/// The bullet character of a bullet level's number text: its first char, with
/// the font nibble masked away (`xchBullet & 0xF000` nonzero ⇒ `& 0x0FFF`,
/// e.g. Symbol-font `0xF0B7` ⇒ `·`) per MS-DOC "Determining List Formatting".
/// Empty text falls back to the conventional `•`.
fn bullet_char(text: &[char]) -> char {
    let Some(&c) = text.first() else {
        return '•';
    };
    let v = c as u32;
    let masked = if v & 0xF000 != 0 { v & 0x0FFF } else { v };
    char::from_u32(masked).filter(|&c| c != '\0').unwrap_or('•')
}

/// Read the marker prefix/suffix from a number-text template, but only for the
/// unambiguous single-placeholder case (`"%1."` ⇒ `.` suffix, `"(%1)"` ⇒ `(`
/// prefix + `)` suffix). Multi-placeholder templates (inherited level numbers,
/// `"1-a)"`) yield no affixes — generating those is outside the subset.
fn marker_affixes(text: &[char]) -> (Option<String>, Option<char>) {
    let placeholders: Vec<usize> = text
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| ((c as u32) <= 8).then_some(i))
        .collect();
    if placeholders.len() != 1 {
        return (None, None);
    }
    let p = placeholders[0];
    let prefix: String = text[..p].iter().collect();
    let suffix = text.get(p + 1).copied();
    (
        (!prefix.is_empty()).then_some(prefix),
        suffix.filter(|&c| (c as u32) > 8),
    )
}

// ===========================================================================
// Structure building — paragraphs & tables from the decoded text + formatting
// ===========================================================================

/// A logical paragraph as split from the text stream: its visible characters with
/// their originating FCs, and whether it ended at a cell mark (`\u{07}`) — which,
/// in the absence of an explicit row marker, signals a table-cell boundary.
#[derive(Debug, Default)]
struct RawPara {
    chars: Vec<char>,
    fc: Vec<u32>,
    /// `true` when this paragraph's terminator was a cell mark, not a `\r`.
    ends_cell: bool,
    /// Number of `\u{01}` picture placeholders in the paragraph (several may
    /// share one paragraph; each consumes one blip, in order).
    pictures: u32,
    terminator_fc: Option<u32>,
}

/// Split the decoded text into logical paragraphs at `\r`, `\u{07}` (cell), page
/// and section marks, stripping the field/picture control characters and the
/// field *instructions* (keeping only each field's cached result). A run of
/// cell-terminated paragraphs forms one table row (closed by the row's final cell
/// mark — in MS-DOC a row ends with a cell mark whose paragraph carries the
/// "table row end" property; lacking the full TAP parse we treat a `\u{07}`
/// immediately followed by `\r`, or the last `\u{07}` before a non-cell paragraph,
/// as the row end). Line breaks (`\u{0B}`) are kept inside the paragraph text.
fn split_paragraphs(doc: &DocText) -> Vec<RawPara> {
    let mut paras = Vec::new();
    let mut cur = RawPara::default();
    // Field automaton (MS-DOC §2.4.1): a bounded stack of the open fields, where
    // `true` marks a field still in its *instruction* part (between `\u{13}` and
    // `\u{14}`) — instruction text is metadata and drops; only the cached
    // *result* between `\u{14}` and `\u{15}` is kept. Fields nest (a field may
    // sit inside another's instruction or result); nesting past MAX_FIELD_DEPTH
    // is counted but not tracked so matching ENDs cannot pop real fields. A
    // field left open across a paragraph boundary is abandoned there — a
    // corrupt unterminated instruction must not eat the rest of the story.
    let mut field_stack: Vec<bool> = Vec::new();
    let mut overflow_fields = 0usize;
    let mut instruction_fields = 0usize;
    for (i, &ch) in doc.chars.iter().enumerate() {
        let fc = doc.fc.get(i).copied().unwrap_or(0);
        match ch {
            CH_PARA | CH_PAGE => {
                cur.ends_cell = false;
                cur.terminator_fc = Some(fc);
                paras.push(std::mem::take(&mut cur));
                field_stack.clear();
                overflow_fields = 0;
                instruction_fields = 0;
            }
            CH_CELL => {
                cur.ends_cell = true;
                cur.terminator_fc = Some(fc);
                paras.push(std::mem::take(&mut cur));
                field_stack.clear();
                overflow_fields = 0;
                instruction_fields = 0;
            }
            CH_PIC => cur.pictures += 1,
            CH_FIELD_BEGIN => {
                if field_stack.len() < MAX_FIELD_DEPTH {
                    field_stack.push(true);
                    instruction_fields += 1;
                } else {
                    overflow_fields += 1;
                }
            }
            CH_FIELD_SEP => {
                if overflow_fields == 0 {
                    if let Some(top) = field_stack.last_mut() {
                        if *top {
                            *top = false;
                            instruction_fields -= 1;
                        }
                    }
                }
            }
            CH_FIELD_END => {
                if overflow_fields > 0 {
                    overflow_fields -= 1;
                } else if let Some(was_instruction) = field_stack.pop() {
                    if was_instruction {
                        instruction_fields -= 1;
                    }
                }
            }
            CH_SECTION => {}
            // The anchor is not visible text; its content is in the textbox story.
            CH_DRAWN => {}
            // Keep a hard line break as a real newline inside the paragraph text.
            CH_LINE => {
                if instruction_fields == 0 {
                    cur.chars.push('\n');
                    cur.fc.push(fc);
                }
            }
            _ => {
                if instruction_fields == 0 {
                    cur.chars.push(ch);
                    cur.fc.push(fc);
                }
            }
        }
    }
    // A trailing paragraph with content but no terminator still counts.
    if !cur.chars.is_empty() {
        paras.push(cur);
    }
    paras
}

fn is_table_row_end(paragraph: &RawPara, pap: &[PapRun]) -> bool {
    paragraph.terminator_fc.is_some_and(|fc| {
        pap.iter()
            .any(|run| run.table_row_end && fc >= run.fc_start && fc < run.fc_end)
    })
}

/// The list currently being accumulated in [`build_blocks`]: the resolved
/// `ilfo` it groups, the level of its first item (seeds the list-wide marker),
/// and the items so far.
struct OpenList {
    ilfo: u16,
    first_level: usize,
    items: Vec<model::ListItem>,
}

/// Whether a paragraph is a list member, per the spec algorithm ("Determining
/// List Formatting of a Paragraph", part 1): its PAPX carries a nonzero
/// `sprmPIlfo` that resolves through the `PlfLfo` to an `LSTF`, and the level
/// (`sprmPIlvl`) exists in that list and is ordered or bulleted (`nfc 0xFF`
/// static-text levels stay ordinary paragraphs). Returns `(ilfo, level)`.
fn list_membership(tables: &ListTables, pap: &[PapRun], rp: &RawPara) -> Option<(u16, usize)> {
    if tables.lfos.is_empty() || tables.lsts.is_empty() {
        return None;
    }
    let fc = rp.fc.first().copied().or(rp.terminator_fc)?;
    let run = pap.iter().find(|r| fc >= r.fc_start && fc < r.fc_end)?;
    if run.ilfo == 0 {
        return None;
    }
    let (_, lst) = tables.resolve(run.ilfo)?;
    let level = usize::from(run.ilvl);
    let lvl = lst.levels.get(level)?;
    if lvl.nfc == 0xFF {
        return None;
    }
    Some((run.ilfo, level))
}

/// Flush the in-progress list into a [`model::List`] block: the list-wide
/// `ordered`/`marker`/affixes/`start` come from the first item's level (as in
/// the PPTX importer), and `levels` carries the whole per-depth table so a
/// nested list keeps its `1. / a) / i.` scheme. On any resolution failure the
/// items degrade back to their paragraph blocks rather than being dropped.
fn flush_list(blocks: &mut Vec<Block>, tables: &ListTables, open: &mut Option<OpenList>) {
    let Some(ol) = open.take() else {
        return;
    };
    if ol.items.is_empty() {
        return;
    }
    let degrade = |blocks: &mut Vec<Block>, items: Vec<model::ListItem>| {
        for item in items {
            blocks.extend(item.blocks);
        }
    };
    let Some((lfo, lst)) = tables.resolve(ol.ilfo) else {
        degrade(blocks, ol.items);
        return;
    };
    let Some(first) = level_marker(lfo, lst, ol.first_level) else {
        degrade(blocks, ol.items);
        return;
    };
    let levels = (0..lst.levels.len())
        .map(|i| match level_marker(lfo, lst, i) {
            Some(m) => model::ListLevelStyle {
                marker: m.marker,
                suffix: m.suffix,
                start: m.start,
            },
            // Static-text depth (nfc 0xFF): no real marker exists; the model
            // default is a placeholder, never indexed by an item (those
            // paragraphs stay plain, see `list_membership`).
            None => model::ListLevelStyle::default(),
        })
        .collect();
    blocks.push(Block {
        kind: BlockKind::List(model::List {
            ordered: first.ordered,
            marker: first.marker,
            items: ol.items,
            start: if first.ordered { first.start } else { 1 },
            marker_suffix: first.suffix,
            levels,
            marker_prefix: first.prefix,
        }),
        ..Block::default()
    });
}

/// Build the model blocks: consecutive cell-terminated paragraphs are grouped into
/// table rows (and runs of rows into a [`Table`]); consecutive list paragraphs
/// sharing an `ilfo` fold into a [`model::List`]; every other paragraph becomes a
/// [`Paragraph`] block. Character runs within a paragraph are split where the CHPX
/// formatting changes; paragraph alignment comes from the PAPX covering its text.
fn build_blocks(
    doc: &DocText,
    chp: &[ChpRun],
    pap: &[PapRun],
    base: &CharStyle,
    images: &[Block],
    tables: &ListTables,
) -> Vec<Block> {
    let paras = split_paragraphs(doc);
    let mut blocks: Vec<Block> = Vec::new();
    let mut picture_index = 0usize;
    // Pending table rows being accumulated from consecutive cell-terminated paras.
    let mut pending_rows: Vec<Row> = Vec::new();
    let mut pending_widths: Vec<f64> = Vec::new();
    // Cells of the row currently being built.
    let mut cur_cells: Vec<Cell> = Vec::new();
    // The list currently being accumulated (same-`ilfo` consecutive paragraphs).
    let mut open_list: Option<OpenList> = None;

    for (para_index, rp) in paras.iter().enumerate() {
        let row_end = is_table_row_end(rp, pap);
        let next_is_cell = paras.get(para_index + 1).is_some_and(|next| next.ends_cell);
        if rp.ends_cell {
            // A table interrupts any open list.
            flush_list(&mut blocks, tables, &mut open_list);
            // This paragraph is a table cell. Build the cell's paragraph block
            // and push it as a cell; picture placeholders inside the cell keep
            // their images in the same cell, in blip order, so the pairing of
            // placeholders to blips stays aligned across the table boundary.
            let para_block = build_paragraph_block(rp, chp, pap, base);
            let mut cell = Cell {
                blocks: vec![para_block],
                ..Cell::default()
            };
            for _ in 0..rp.pictures {
                let Some(image) = images.get(picture_index) else {
                    break;
                };
                cell.blocks.push(image.clone());
                picture_index += 1;
            }
            cur_cells.push(cell);
            if row_end {
                if let Some(run) = rp
                    .terminator_fc
                    .and_then(|fc| pap.iter().find(|run| fc >= run.fc_start && fc < run.fc_end))
                {
                    if !run.col_widths.is_empty() {
                        pending_widths = run.col_widths.clone();
                    }
                    for (index, cell) in cur_cells.iter_mut().enumerate() {
                        cell.shading = run.cell_shading.get(index).copied().flatten();
                    }
                }
                pending_rows.push(Row {
                    cells: std::mem::take(&mut cur_cells),
                    ..Row::default()
                });
                if !next_is_cell && !pending_rows.is_empty() {
                    blocks.push(table_block(
                        std::mem::take(&mut pending_rows),
                        std::mem::take(&mut pending_widths),
                    ));
                }
            }
            continue;
        }

        // Outside a table, every picture placeholder emits its image block in
        // blip order; the first emission closes any open table and any open
        // list (a picture interrupts the list, like in the DOCX/PPTX paths).
        if rp.pictures > 0 {
            let mut emitted = false;
            for _ in 0..rp.pictures {
                let Some(image) = images.get(picture_index) else {
                    break;
                };
                if !emitted {
                    if !cur_cells.is_empty() {
                        pending_rows.push(Row {
                            cells: std::mem::take(&mut cur_cells),
                            ..Row::default()
                        });
                    }
                    if !pending_rows.is_empty() {
                        blocks.push(table_block(
                            std::mem::take(&mut pending_rows),
                            std::mem::take(&mut pending_widths),
                        ));
                    }
                    flush_list(&mut blocks, tables, &mut open_list);
                    emitted = true;
                }
                blocks.push(image.clone());
                picture_index += 1;
            }
            if emitted && rp.chars.is_empty() {
                continue;
            }
        }

        // A normal paragraph ends any open table row, then any open table.
        if !cur_cells.is_empty() {
            pending_rows.push(Row {
                cells: std::mem::take(&mut cur_cells),
                ..Row::default()
            });
        }
        if !pending_rows.is_empty() && !next_is_cell {
            blocks.push(table_block(
                std::mem::take(&mut pending_rows),
                std::mem::take(&mut pending_widths),
            ));
        }
        if row_end && rp.chars.is_empty() {
            flush_list(&mut blocks, tables, &mut open_list);
            continue;
        }

        // A paragraph the list machinery claims (a nonzero `sprmPIlfo` that
        // resolves to a real level) joins the open list — or opens a new one
        // when the `ilfo` changes; anything else flushes the list and stays an
        // ordinary paragraph (never list-ified by indentation or looks).
        match list_membership(tables, pap, rp) {
            Some((ilfo, level)) => {
                let para_block = build_paragraph_block(rp, chp, pap, base);
                let item = model::ListItem {
                    blocks: vec![para_block],
                    level: level as u8,
                    label: None,
                };
                match &mut open_list {
                    Some(ol) if ol.ilfo == ilfo => ol.items.push(item),
                    _ => {
                        flush_list(&mut blocks, tables, &mut open_list);
                        open_list = Some(OpenList {
                            ilfo,
                            first_level: level,
                            items: vec![item],
                        });
                    }
                }
            }
            None => {
                flush_list(&mut blocks, tables, &mut open_list);
                blocks.push(build_paragraph_block(rp, chp, pap, base));
            }
        }
    }

    // Flush a table left open at the end of the document.
    if !cur_cells.is_empty() {
        pending_rows.push(Row {
            cells: cur_cells,
            ..Row::default()
        });
    }
    if !pending_rows.is_empty() {
        blocks.push(table_block(pending_rows, pending_widths));
    }
    flush_list(&mut blocks, tables, &mut open_list);
    blocks
}

/// Wrap accumulated rows into a `Table` block, computing the column count as the
/// widest row so the model's `col_widths` length is sensible (widths default to
/// `0.0`, meaning "auto" to the exporters).
fn table_block(rows: Vec<Row>, col_widths: Vec<f64>) -> Block {
    let cols = rows.iter().map(|r| r.cells.len()).max().unwrap_or(0);
    Block {
        kind: BlockKind::Table(Table {
            rows,
            col_widths: if col_widths.is_empty() {
                vec![0.0; cols]
            } else {
                col_widths
            },
            border: model::BorderStyle::default(),
        }),
        ..Block::default()
    }
}

/// Build a [`Paragraph`] block from one raw paragraph: split its characters into
/// styled runs at CHPX boundaries and set the paragraph alignment from the PAPX
/// covering its first character.
fn build_paragraph_block(rp: &RawPara, chp: &[ChpRun], pap: &[PapRun], base: &CharStyle) -> Block {
    let runs = build_runs(rp, chp, base);
    let align = rp
        .fc
        .first()
        .map(|&fc| align_at(pap, fc))
        .unwrap_or(model::Align::Left);
    Block {
        kind: BlockKind::Paragraph(Paragraph {
            style: ParagraphStyle {
                align,
                ..ParagraphStyle::default()
            },
            style_ref: None,
            runs,
        }),
        ..Block::default()
    }
}

/// Split a paragraph's characters into [`Inline::Run`]s, starting a new run
/// whenever the CHPX style of the underlying FC changes. Adjacent characters with
/// equal style coalesce into one run.
fn build_runs(rp: &RawPara, chp: &[ChpRun], base: &CharStyle) -> Vec<model::Inline> {
    let mut runs: Vec<model::Inline> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_style: Option<CharStyle> = None;

    for (i, &ch) in rp.chars.iter().enumerate() {
        let fc = rp.fc.get(i).copied().unwrap_or(0);
        let style = style_at(chp, fc, base);
        match &cur_style {
            Some(s) if s.is_compatible_with(&style) => cur_text.push(ch),
            _ => {
                if let Some(s) = cur_style.take() {
                    if !cur_text.is_empty() {
                        runs.push(make_run(std::mem::take(&mut cur_text), s));
                    }
                }
                cur_text.clear();
                cur_text.push(ch);
                cur_style = Some(style);
            }
        }
    }
    if let Some(s) = cur_style {
        if !cur_text.is_empty() {
            runs.push(make_run(cur_text, s));
        }
    }
    runs
}

/// Build an `Inline::Run` from finished text + style, filling the portable
/// `generic` fallback (always `Sans` here — the legacy format names no family
/// reliably without the STSH/SttbfFfn, a deferred bonus).
fn make_run(text: String, mut style: CharStyle) -> model::Inline {
    if style.generic == Generic::default() && style.family.is_empty() {
        style.generic = Generic::Sans;
    }
    model::Inline::Run(model::InlineRun {
        text,
        style,
        source_index: None,
        width_pt: None,
    })
}

/// The [`CharStyle`] in effect at byte offset `fc`: the CHPX run whose `[start,end)`
/// range contains `fc`, or the style-sheet `base` style when none does.
fn style_at(chp: &[ChpRun], fc: u32, base: &CharStyle) -> CharStyle {
    // Runs are sorted by `fc_start`; a linear scan is fine for the run counts
    // legacy docs produce, and keeps the lookup allocation-free.
    for r in chp {
        if fc >= r.fc_start && fc < r.fc_end {
            return r.style.clone();
        }
    }
    base.clone()
}

/// The paragraph alignment in effect at byte offset `fc` (PAPX run containing it).
fn align_at(pap: &[PapRun], fc: u32) -> model::Align {
    for r in pap {
        if fc >= r.fc_start && fc < r.fc_end {
            return r.align;
        }
    }
    model::Align::Left
}

// ===========================================================================
// Document assembly
// ===========================================================================

/// Restore a fixed-layout DOC whose main story contains only drawn-object
/// anchors. FSPA supplies each shape's rectangle in twips and `PlcftxbxTxt`
/// supplies the matching textbox-story CP range, in shape order.
fn fixed_textbox_document(
    doc: &DocText,
    fib: &Fib,
    table: &[u8],
    chp: &[ChpRun],
    pap: &[PapRun],
    base: &CharStyle,
) -> Option<Document> {
    if fib.ccp_txbx == 0 || fib.lcb_plcspa_mom < 4 {
        return None;
    }
    let main_len = (fib.ccp_text as usize).min(doc.chars.len());
    if doc.chars[..main_len].iter().any(|ch| {
        !matches!(
            *ch,
            CH_DRAWN | CH_PARA | CH_PAGE | CH_SECTION | CH_LINE | CH_CELL
        )
    }) {
        return None;
    }

    // A PLC of n FSPA records holds n+1 CPs, then n*26 bytes of rectangles.
    let shape_count = ((fib.lcb_plcspa_mom as usize) - 4) / 30;
    if shape_count == 0 || shape_count > 100_000 {
        return None;
    }
    let spa = fib.fc_plcspa_mom as usize;
    let records = spa.checked_add((shape_count + 1).checked_mul(4)?)?;
    let mut shapes = Vec::with_capacity(shape_count);
    for i in 0..shape_count {
        let at = records.checked_add(i.checked_mul(26)?)?;
        let x0 = read_u32(table, at.checked_add(4)?)? as i32 as f64 / 20.0;
        let y0 = read_u32(table, at.checked_add(8)?)? as i32 as f64 / 20.0;
        let x1 = read_u32(table, at.checked_add(12)?)? as i32 as f64 / 20.0;
        let y1 = read_u32(table, at.checked_add(16)?)? as i32 as f64 / 20.0;
        let start = read_u32(
            table,
            (fib.fc_plcftxbx_txt as usize).checked_add(i.checked_mul(4)?)?,
        )? as usize;
        let end = read_u32(
            table,
            (fib.fc_plcftxbx_txt as usize).checked_add((i + 1).checked_mul(4)?)?,
        )? as usize;
        shapes.push((start, end, x0, y0, x1, y1));
    }
    let page_area = |s: &(usize, usize, f64, f64, f64, f64)| {
        let (_, _, x0, y0, x1, y1) = *s;
        (y1 - y0).abs() * (x1 - x0).abs()
    };
    let largest = shapes
        .iter()
        .max_by(|a, b| page_area(a).total_cmp(&page_area(b)))?;
    let (_, _, x0, y0, x1, y1) = *largest;
    let page_w = (x1 - x0).abs();
    let page_h = (y1 - y0).abs();
    if page_w <= 0.0 || page_h <= 0.0 {
        return None;
    }

    let mut blocks = Vec::new();
    for (i, (start, end, x0, y0, x1, y1)) in shapes.into_iter().enumerate() {
        if start >= end || end > fib.ccp_txbx as usize {
            continue;
        }
        let from = main_len.checked_add(start)?;
        let to = main_len.checked_add(end)?;
        if to > doc.chars.len() {
            continue;
        }
        let story = DocText {
            chars: doc.chars[from..to].to_vec(),
            fc: doc.fc[from..to].to_vec(),
        };
        for para in split_paragraphs(&story) {
            if para.chars.iter().all(|c| c.is_whitespace()) {
                continue;
            }
            let mut block = build_paragraph_block(&para, chp, pap, base);
            block.frame = Some(model::Rect {
                x: x0.min(x1),
                y: y0.min(y1),
                w: (x1 - x0).abs(),
                h: (y1 - y0).abs(),
            });
            block.paint_order = Some(i as u32);
            blocks.push(block);
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let geometry = PageGeometry {
        width: page_w,
        height: page_h,
        margins: model::Margins {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
        column_count: 1,
        ..PageGeometry::default()
    };
    Some(Document {
        meta: model::DocMeta {
            application: word_version_name(fib.n_fib).to_string(),
            ..model::DocMeta::default()
        },
        sections: vec![Section {
            geometry,
            pages: vec![model::Page {
                blocks,
                absolute: true,
            }],
            ..Section::default()
        }],
        ..Document::default()
    })
}

/// Wrap the built blocks into a single-section, single-page [`Document`], using
/// the `..Default::default()` pattern so the model stays robust to fields added
/// concurrently. `n_fib` (the FIB format version) is recorded as the generating
/// application so the origin Word generation survives into the model metadata.
fn document_from_blocks(blocks: Vec<Block>, n_fib: u16) -> Document {
    Document {
        meta: model::DocMeta {
            application: word_version_name(n_fib).to_string(),
            ..model::DocMeta::default()
        },
        sections: vec![Section {
            geometry: default_geometry(),
            pages: vec![model::Page {
                blocks,
                absolute: false,
            }],
            ..Section::default()
        }],
        ..Document::default()
    }
}

/// Human label for an `nFib` FIB version — the legacy Word generation that wrote
/// the file (MS-DOC §2.5.1 / the public `nFib` table). Unknown values fall back to
/// a generic "Microsoft Word (legacy .doc)" so the field is never misleading.
fn word_version_name(n_fib: u16) -> &'static str {
    match n_fib {
        0x00C1 => "Microsoft Word 97",
        0x00D9 => "Microsoft Word 2000",
        0x0101 => "Microsoft Word 2002",
        0x010C => "Microsoft Word 2003",
        0x0112 => "Microsoft Word 2007 (legacy .doc)",
        _ => "Microsoft Word (legacy .doc)",
    }
}

/// A well-formed empty document (one empty page) for a valid-but-text-less file.
/// `n_fib` is taken from the parsed FIB so even the empty case records its origin.
fn empty_document(n_fib: u16) -> Document {
    document_from_blocks(Vec::new(), n_fib)
}

/// US-Letter page geometry in points — the legacy `.doc` default when the section
/// table is not parsed (deferred). Built via `..Default::default()` so any new
/// geometry field defaults cleanly.
fn default_geometry() -> PageGeometry {
    PageGeometry {
        width: 612.0,
        height: 792.0,
        column_count: 1,
        ..PageGeometry::default()
    }
}

// ===========================================================================
// Byte helpers + CP1252 (zero-dependency)
// ===========================================================================

/// Read a little-endian `u16` at `off`, or `None` if it would run past the end.
fn read_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    if end > bytes.len() {
        return None;
    }
    Some(u16::from_le_bytes([bytes[off], bytes[off + 1]]))
}

/// Read a little-endian `u32` at `off`, or `None` if it would run past the end.
fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    if end > bytes.len() {
        return None;
    }
    Some(u32::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
    ]))
}

/// Decode a single Windows-1252 (CP1252) byte to its Unicode scalar. The `0x80..=0x9F`
/// band differs from Latin-1; the official mapping is reproduced. Undefined
/// positions (`0x81`, `0x8D`, `0x8F`, `0x90`, `0x9D`) map to their C1 control
/// code points (the de-facto behaviour of every decoder).
fn cp1252_decode(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}', // €
        0x82 => '\u{201A}', // ‚
        0x83 => '\u{0192}', // ƒ
        0x84 => '\u{201E}', // „
        0x85 => '\u{2026}', // …
        0x86 => '\u{2020}', // †
        0x87 => '\u{2021}', // ‡
        0x88 => '\u{02C6}', // ˆ
        0x89 => '\u{2030}', // ‰
        0x8A => '\u{0160}', // Š
        0x8B => '\u{2039}', // ‹
        0x8C => '\u{0152}', // Œ
        0x8E => '\u{017D}', // Ž
        0x91 => '\u{2018}', // ‘
        0x92 => '\u{2019}', // ’
        0x93 => '\u{201C}', // “
        0x94 => '\u{201D}', // ”
        0x95 => '\u{2022}', // •
        0x96 => '\u{2013}', // –
        0x97 => '\u{2014}', // —
        0x98 => '\u{02DC}', // ˜
        0x99 => '\u{2122}', // ™
        0x9A => '\u{0161}', // š
        0x9B => '\u{203A}', // ›
        0x9C => '\u{0153}', // œ
        0x9E => '\u{017E}', // ž
        0x9F => '\u{0178}', // Ÿ
        // 0x00..=0x7F and 0xA0..=0xFF coincide with Unicode Latin-1; the
        // C1-control positions fall through here too (mapped 1:1).
        other => other as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-built minimal Word `.doc` (MS-DOC) inside a valid CFB container.
    /// Mirrors the CFB module's `Builder` approach: lay out 512-byte sectors, wire
    /// a FAT + directory, then place a `WordDocument` and a `1Table` stream.
    ///
    /// Layout (one stream = one or more whole sectors, kept simple — each stream is
    /// ≥ the 4096-byte mini-cutoff so it uses the regular FAT, avoiding the
    /// mini-stream machinery):
    ///   sector 0      : FAT
    ///   sector 1      : directory (Root + WordDocument + 1Table)
    ///   sectors 2..   : WordDocument payload (8 sectors = 4096 bytes)
    ///   sectors ..    : 1Table payload (8 sectors = 4096 bytes)
    struct DocBuilder {
        word: Vec<u8>,
        table: Vec<u8>,
        /// Optional `Data` stream payload (Escher blips); empty ⇒ stream omitted.
        data: Vec<u8>,
    }

    impl DocBuilder {
        fn new() -> DocBuilder {
            DocBuilder {
                // Generous fixed sizes so all our structures fit and each stream
                // exceeds the 4096 mini-cutoff (⇒ regular FAT, simpler test wiring).
                word: vec![0u8; 4096],
                table: vec![0u8; 4096],
                data: Vec::new(),
            }
        }

        fn put_u16(buf: &mut [u8], off: usize, v: u16) {
            buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
        }
        fn put_u32(buf: &mut [u8], off: usize, v: u32) {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }

        /// Write the FIB at offset 0 of `word`, wiring `fWhichTblStm = 1` (use
        /// `1Table`) and the four fc/lcb pairs we exercise. The count-prefixed
        /// `csw`/`cslw`/`cbRgFcLcb` arrays are emitted so [`Fib::parse`]'s generic
        /// walk lands the blob exactly — `csw=0`, `cslw=4` (through `ccpText`),
        /// `cbRgFcLcb=0x5D` (the 93-pair FibRgFcLcb97).
        #[allow(clippy::too_many_arguments)]
        fn fib(
            &mut self,
            ccp_text: u32,
            fc_clx: u32,
            lcb_clx: u32,
            fc_chpx: u32,
            lcb_chpx: u32,
            fc_papx: u32,
            lcb_papx: u32,
        ) {
            let w = &mut self.word;
            DocBuilder::put_u16(w, 0, WIDENT); // wIdent
            DocBuilder::put_u16(w, 2, 0x00C1); // nFib (Word 97)
            DocBuilder::put_u16(w, 10, 0x0200); // base.A: fWhichTblStm = 1

            // Count-prefixed arrays after the 32-byte base:
            //   off 32: csw (u16) = 0  → no fibRgW shorts
            //   off 34: cslw (u16) = 4 → cbMac, reserved1, reserved2, ccpText
            //   off 48: ccpText (u32), the fourth fibRgLw long
            //   off 52: cbRgFcLcb (u16) = 0x5D
            //   off 54: fibRgFcLcbBlob start (93 × 8 bytes)
            DocBuilder::put_u16(w, 32, 0); // csw
            DocBuilder::put_u16(w, 34, 4); // cslw
            DocBuilder::put_u32(w, 48, ccp_text);
            DocBuilder::put_u16(w, 52, 0x5D); // cbRgFcLcb (93 pairs)
            let blob = 54usize;
            let mut pair = |idx: usize, fc: u32, lcb: u32| {
                let base = blob + idx * 8;
                DocBuilder::put_u32(w, base, fc);
                DocBuilder::put_u32(w, base + 4, lcb);
            };
            pair(1, 0, 0); // fcStshf (unused here)
            pair(12, fc_chpx, lcb_chpx); // fcPlcfBteChpx
            pair(13, fc_papx, lcb_papx); // fcPlcfBtePapx
            pair(33, fc_clx, lcb_clx); // fcClx
        }

        #[allow(clippy::too_many_arguments)]
        fn fib_textboxes(
            &mut self,
            ccp_text: u32,
            ccp_txbx: u32,
            fc_clx: u32,
            lcb_clx: u32,
            fc_spa: u32,
            lcb_spa: u32,
            fc_txbx: u32,
            lcb_txbx: u32,
        ) {
            let w = &mut self.word;
            DocBuilder::put_u16(w, 0, WIDENT);
            DocBuilder::put_u16(w, 2, 0x0101);
            DocBuilder::put_u16(w, 10, 0x0200);
            DocBuilder::put_u16(w, 32, 0);
            DocBuilder::put_u16(w, 34, 10);
            DocBuilder::put_u32(w, 48, ccp_text);
            DocBuilder::put_u32(w, 72, ccp_txbx);
            DocBuilder::put_u16(w, 76, 0x5D);
            let blob = 78usize;
            let mut pair = |idx: usize, fc: u32, lcb: u32| {
                let base = blob + idx * 8;
                DocBuilder::put_u32(w, base, fc);
                DocBuilder::put_u32(w, base + 4, lcb);
            };
            pair(1, 0, 0);
            pair(12, 0, 0);
            pair(13, 0, 0);
            pair(33, fc_clx, lcb_clx);
            pair(40, fc_spa, lcb_spa);
            pair(56, fc_txbx, lcb_txbx);
        }

        /// Place raw bytes into the `WordDocument` stream at `off`, growing the
        /// stream (to a whole-sector multiple) if the write runs past its end.
        fn word_bytes(&mut self, off: usize, data: &[u8]) {
            let need = off + data.len();
            if need > self.word.len() {
                self.word.resize(need.next_multiple_of(512), 0);
            }
            self.word[off..off + data.len()].copy_from_slice(data);
        }
        /// Place raw bytes into the `1Table` stream at `off`, growing as needed.
        fn table_bytes(&mut self, off: usize, data: &[u8]) {
            let need = off + data.len();
            if need > self.table.len() {
                self.table.resize(need.next_multiple_of(512), 0);
            }
            self.table[off..off + data.len()].copy_from_slice(data);
        }

        /// Build a single-piece UTF-16 `CLX` (`Pcdt` only) into `1Table` at `off`,
        /// covering CPs `0..cp_end` whose text starts at `WordDocument` byte `fc`.
        /// Returns the CLX byte length (for the FIB's `lcbClx`).
        fn clx_single_utf16(&mut self, off: usize, cp_end: u32, fc: u32) -> u32 {
            // Pcdt: tag 0x02, lcb (u32), Plcfpcd. Plcfpcd = [cp0,cp1] (2 u32) + one
            // 8-byte Pcd: u16 flags, u32 fc (uncompressed ⇒ UTF-16), u16 prm.
            let plcfpcd_len = 4 * 2 + 8; // 16
            let mut clx = vec![0u8; 1 + 4 + plcfpcd_len];
            clx[0] = 0x02;
            DocBuilder::put_u32(&mut clx, 1, plcfpcd_len as u32);
            // CPs: 0 then cp_end.
            DocBuilder::put_u32(&mut clx, 5, 0);
            DocBuilder::put_u32(&mut clx, 9, cp_end);
            // Pcd at offset 5 + 8 = 13. flags(0), fc (uncompressed), prm(0).
            DocBuilder::put_u32(&mut clx, 13 + 2, fc); // fc field at Pcd+2
            self.table_bytes(off, &clx);
            clx.len() as u32
        }

        /// Build a two-piece `CLX`: piece 0 UTF-16 (`cp` `0..split`, bytes at
        /// `fc0`), piece 1 CP1252 (`cp` `split..end`, bytes at `fc1`). Returns the
        /// CLX byte length.
        fn clx_two_pieces(&mut self, off: usize, split: u32, end: u32, fc0: u32, fc1: u32) -> u32 {
            // Plcfpcd: 3 CPs (0, split, end) + 2 Pcds (8 bytes each).
            let plcfpcd_len = 4 * 3 + 8 * 2; // 28
            let mut clx = vec![0u8; 1 + 4 + plcfpcd_len];
            clx[0] = 0x02;
            DocBuilder::put_u32(&mut clx, 1, plcfpcd_len as u32);
            DocBuilder::put_u32(&mut clx, 5, 0);
            DocBuilder::put_u32(&mut clx, 9, split);
            DocBuilder::put_u32(&mut clx, 13, end);
            // Pcds start after the 3 CPs: offset 5 + 12 = 17.
            // Piece 0: UTF-16 ⇒ fc field = fc0 (no high bit).
            DocBuilder::put_u32(&mut clx, 17 + 2, fc0);
            // Piece 1: CP1252 ⇒ FcCompressed bit 30 set, stored fc = fc1*2.
            let fc1_compressed = 0x4000_0000u32 | (fc1 * 2);
            DocBuilder::put_u32(&mut clx, 17 + 8 + 2, fc1_compressed);
            self.table_bytes(off, &clx);
            clx.len() as u32
        }

        /// Build a one-page CHPX bin table (`PlcfBteChpx`) in `1Table` at `off`
        /// naming FKP page `pn`, plus the FKP page itself in `WordDocument`.
        /// The FKP maps one run `[fc_start, fc_end)` to the given `grpprl`.
        /// Returns the bin-table byte length.
        fn chpx_one_run(
            &mut self,
            off: usize,
            pn: u32,
            fc_start: u32,
            fc_end: u32,
            grpprl: &[u8],
        ) -> u32 {
            // --- the FKP page (512 bytes) at pn*512 in WordDocument ---
            let mut fkp = [0u8; 512];
            // crun = 1; FC boundaries (2 u32s) at 0..8.
            DocBuilder::put_u32(&mut fkp, 0, fc_start);
            DocBuilder::put_u32(&mut fkp, 4, fc_end);
            // One BX byte at offset 8 = word offset of the ChpxFkp. Place the
            // ChpxFkp near the page end at byte 500 (word offset 250).
            let chpx_byte = 500usize;
            fkp[8] = (chpx_byte / 2) as u8;
            // ChpxFkp: cb byte + grpprl.
            fkp[chpx_byte] = grpprl.len() as u8;
            fkp[chpx_byte + 1..chpx_byte + 1 + grpprl.len()].copy_from_slice(grpprl);
            // crun in the last byte.
            fkp[511] = 1;
            self.word_bytes(pn as usize * 512, &fkp);

            // --- the bin table (PlcfBteChpx): 2 FC keys + 1 PnFkpChpx ---
            let mut plc = vec![0u8; 4 * 2 + 4];
            DocBuilder::put_u32(&mut plc, 0, fc_start);
            DocBuilder::put_u32(&mut plc, 4, fc_end);
            DocBuilder::put_u32(&mut plc, 8, pn); // PnFkpChpx (pn in low 22 bits)
            self.table_bytes(off, &plc);
            plc.len() as u32
        }

        /// Give the document a `Data` stream carrying `payload` (Escher blip
        /// records), padded to the mini-stream cutoff at build time.
        fn data_stream(&mut self, payload: &[u8]) {
            self.data = payload.to_vec();
        }

        /// Point the FIB at the list tables: `fcPlfLst`/`lcbPlfLst`
        /// (FibRgFcLcb97 pair 73) and `fcPlfLfo`/`lcbPlfLfo` (pair 74). Must be
        /// called after [`DocBuilder::fib`] — it patches the pair slots in the
        /// already-written blob.
        fn fib_list_tables(&mut self, fc_lst: u32, lcb_lst: u32, fc_lfo: u32, lcb_lfo: u32) {
            let w = &mut self.word;
            let blob = 54usize; // matches fib()'s count-prefixed layout
            let mut pair = |idx: usize, fc: u32, lcb: u32| {
                let base = blob + idx * 8;
                DocBuilder::put_u32(w, base, fc);
                DocBuilder::put_u32(w, base + 4, lcb);
            };
            pair(73, fc_lst, lcb_lst);
            pair(74, fc_lfo, lcb_lfo);
        }

        /// Write a `PlfLst` holding a single `LSTF` at `off` in `1Table`, with
        /// the `LVL` array appended right after it (per MS-DOC the LVLs live at
        /// `fcPlfLst + lcbPlfLst`, in LSTF order — one LVL for a simple list,
        /// nine for a multi-level one). Returns the `lcbPlfLst` value (the
        /// appended LVLs are *not* part of it).
        fn plf_lst(&mut self, off: usize, lsid: i32, simple: bool, levels: &[Vec<u8>]) -> u32 {
            let mut plf = Vec::new();
            plf.extend_from_slice(&1u16.to_le_bytes()); // cLst = 1
            plf.extend_from_slice(&lsid.to_le_bytes()); // LSTF.lsid
            plf.extend_from_slice(&0u32.to_le_bytes()); // tplc
            for _ in 0..9 {
                plf.extend_from_slice(&0x0FFFu16.to_le_bytes()); // rgistdPara: no linked style
            }
            plf.push(u8::from(simple)); // flags: fSimpleList is bit 0
            plf.push(0); // grfhic
            let lcb = plf.len() as u32;
            self.table_bytes(off, &plf);
            let mut pos = off + plf.len();
            for lvl in levels {
                self.table_bytes(pos, lvl);
                pos += lvl.len();
            }
            lcb
        }

        /// Write a `PlfLfo` holding a single `LFO` (→ `lsid`) plus its
        /// `LFOData`, which carries `overrides` as `LFOLVL` records
        /// `(ilvl, iStartAt)` with `fStartAt` set. Returns the byte length.
        fn plf_lfo(&mut self, off: usize, lsid: i32, overrides: &[(u8, u32)]) -> u32 {
            let mut plf = Vec::new();
            plf.extend_from_slice(&1u32.to_le_bytes()); // lfoMac = 1
                                                        // LFO (16 bytes): lsid, unused1, unused2, clfolvl, ibstFltAutoNum,
                                                        // grfhic, unused3.
            plf.extend_from_slice(&lsid.to_le_bytes());
            plf.extend_from_slice(&[0; 8]);
            plf.push(overrides.len() as u8); // clfolvl
            plf.extend_from_slice(&[0; 3]);
            // LFOData: cp (ignored) then the LFOLVLs.
            plf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            for &(ilvl, start_at) in overrides {
                plf.extend_from_slice(&start_at.to_le_bytes());
                plf.push(ilvl | 0x10); // iLvl (low nibble) + fStartAt (bit 4)
                plf.extend_from_slice(&[0; 3]); // grfhic + unused
            }
            self.table_bytes(off, &plf);
            plf.len() as u32
        }

        /// Finalise: wire a CFB around the two streams and return the file bytes.
        /// `WordDocument` gets directory slot 1, `1Table` slot 2 (siblings); a
        /// `Data` stream, when set, follows as slot 3.
        fn build(mut self) -> Vec<u8> {
            const SIG: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
            let has_data = !self.data.is_empty();
            if has_data && self.data.len() < 4096 {
                self.data.resize(4096, 0);
            }
            let word_sectors = self.word.len().div_ceil(512); // 8
            let table_sectors = self.table.len().div_ceil(512); // 8
            let data_sectors = self.data.len().div_ceil(512);
            // sector 0 FAT, 1 directory, then WordDocument, then 1Table, then Data.
            let word_first = 2u32;
            let table_first = word_first + word_sectors as u32;
            let data_first = table_first + table_sectors as u32;
            let total = 2 + word_sectors + table_sectors + data_sectors;

            let mut sectors = vec![[0u8; 512]; total];

            // ---- FAT (sector 0) ----
            {
                let fat = &mut sectors[0];
                DocBuilder::put_u32(fat, 0, 0xFFFF_FFFD); // FATSECT (sector 0)
                DocBuilder::put_u32(fat, 4, 0xFFFF_FFFE); // directory ⇒ ENDOFCHAIN
                                                          // WordDocument chain.
                for k in 0..word_sectors {
                    let sec = word_first as usize + k;
                    let next = if k + 1 < word_sectors {
                        sec as u32 + 1
                    } else {
                        0xFFFF_FFFE
                    };
                    DocBuilder::put_u32(fat, sec * 4, next);
                }
                // 1Table chain.
                for k in 0..table_sectors {
                    let sec = table_first as usize + k;
                    let next = if k + 1 < table_sectors {
                        sec as u32 + 1
                    } else {
                        0xFFFF_FFFE
                    };
                    DocBuilder::put_u32(fat, sec * 4, next);
                }
                // Data chain.
                for k in 0..data_sectors {
                    let sec = data_first as usize + k;
                    let next = if k + 1 < data_sectors {
                        sec as u32 + 1
                    } else {
                        0xFFFF_FFFE
                    };
                    DocBuilder::put_u32(fat, sec * 4, next);
                }
                for sec in total..(512 / 4) {
                    DocBuilder::put_u32(fat, sec * 4, 0xFFFF_FFFF); // FREESECT
                }
            }

            // ---- directory (sector 1) ----
            {
                let dir = &mut sectors[1];
                dir_entry(
                    dir,
                    0,
                    "Root Entry",
                    5,
                    NOSTREAM,
                    NOSTREAM,
                    1,
                    0xFFFF_FFFE,
                    0,
                );
                // WordDocument: slot 1, right→slot 2 (sibling).
                dir_entry(
                    dir,
                    1,
                    "WordDocument",
                    2,
                    NOSTREAM,
                    2,
                    NOSTREAM,
                    word_first,
                    self.word.len() as u64,
                );
                // 1Table: slot 2, right→slot 3 when a Data stream exists.
                dir_entry(
                    dir,
                    2,
                    "1Table",
                    2,
                    NOSTREAM,
                    if has_data { 3 } else { NOSTREAM },
                    NOSTREAM,
                    table_first,
                    self.table.len() as u64,
                );
                // Data: slot 3 (only when set).
                if has_data {
                    dir_entry(
                        dir,
                        3,
                        "Data",
                        2,
                        NOSTREAM,
                        NOSTREAM,
                        NOSTREAM,
                        data_first,
                        self.data.len() as u64,
                    );
                }
            }

            // ---- stream payloads ----
            for k in 0..word_sectors {
                let sec = &mut sectors[word_first as usize + k];
                let s = k * 512;
                let e = (s + 512).min(self.word.len());
                sec[..e - s].copy_from_slice(&self.word[s..e]);
            }
            for k in 0..table_sectors {
                let sec = &mut sectors[table_first as usize + k];
                let s = k * 512;
                let e = (s + 512).min(self.table.len());
                sec[..e - s].copy_from_slice(&self.table[s..e]);
            }
            for k in 0..data_sectors {
                let sec = &mut sectors[data_first as usize + k];
                let s = k * 512;
                let e = (s + 512).min(self.data.len());
                sec[..e - s].copy_from_slice(&self.data[s..e]);
            }

            // ---- assemble + header ----
            let mut out = vec![0u8; 512 + total * 512];
            for (i, sec) in sectors.iter().enumerate() {
                out[512 + i * 512..512 + (i + 1) * 512].copy_from_slice(sec);
            }
            out[0..8].copy_from_slice(&SIG);
            DocBuilder::put_u16(&mut out, 24, 0x0003); // major version 3
            DocBuilder::put_u16(&mut out, 26, 0x003E); // minor
            DocBuilder::put_u16(&mut out, 28, 0xFFFE); // BOM
            DocBuilder::put_u16(&mut out, 30, 0x0009); // 512-byte sectors
            DocBuilder::put_u16(&mut out, 32, 0x0006); // 64-byte mini-sectors
            DocBuilder::put_u32(&mut out, 44, 1); // num FAT sectors
            DocBuilder::put_u32(&mut out, 48, 1); // dir start sector
            DocBuilder::put_u32(&mut out, 56, 4096); // mini cutoff
            DocBuilder::put_u32(&mut out, 60, 0xFFFF_FFFE); // mini-FAT start (none)
            DocBuilder::put_u32(&mut out, 64, 0); // num mini-FAT
            DocBuilder::put_u32(&mut out, 68, 0xFFFF_FFFE); // DIFAT start (none)
            DocBuilder::put_u32(&mut out, 72, 0); // num DIFAT
            DocBuilder::put_u32(&mut out, 76, 0); // inline DIFAT[0] = FAT sector 0
            for k in 1..109 {
                DocBuilder::put_u32(&mut out, 76 + k * 4, 0xFFFF_FFFF);
            }
            out
        }
    }

    const NOSTREAM: u32 = 0xFFFF_FFFF;

    /// Write a 128-byte CFB directory entry (UTF-16LE name + links + start/size).
    #[allow(clippy::too_many_arguments)]
    fn dir_entry(
        dir: &mut [u8; 512],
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
            dir[base + k * 2..base + k * 2 + 2].copy_from_slice(&ch.to_le_bytes());
            nlen = (k + 1) * 2;
        }
        nlen += 2; // include the NUL terminator
        dir[base + 64..base + 66].copy_from_slice(&(nlen as u16).to_le_bytes());
        dir[base + 66] = obj_type;
        dir[base + 67] = 1; // colour black
        dir[base + 68..base + 72].copy_from_slice(&left.to_le_bytes());
        dir[base + 72..base + 76].copy_from_slice(&right.to_le_bytes());
        dir[base + 76..base + 80].copy_from_slice(&child.to_le_bytes());
        dir[base + 116..base + 120].copy_from_slice(&start.to_le_bytes());
        dir[base + 120..base + 124].copy_from_slice(&((size & 0xFFFF_FFFF) as u32).to_le_bytes());
        dir[base + 124..base + 128].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
    }

    /// Encode a string as little-endian UTF-16 bytes (helper for placing text).
    fn utf16le(s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len() * 2);
        for u in s.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    }

    /// Collect the plain text of a paragraph block's runs (in order).
    fn para_text(block: &Block) -> String {
        match &block.kind {
            BlockKind::Paragraph(p) => p
                .runs
                .iter()
                .filter_map(|r| match r {
                    model::Inline::Run(run) => Some(run.text.clone()),
                    _ => None,
                })
                .collect(),
            _ => String::new(),
        }
    }

    /// Flatten every paragraph block on the document's single page to its text.
    fn page_paragraphs(doc: &Document) -> Vec<String> {
        doc.sections[0].pages[0]
            .blocks
            .iter()
            .filter(|b| matches!(b.kind, BlockKind::Paragraph(_)))
            .map(para_text)
            .collect()
    }

    #[test]
    fn hello_world_with_bold_run() {
        // Text: "Hello world\r" — 12 chars (incl. the paragraph mark). "world" is
        // bold via a CHPX over its byte range.
        let text = "Hello world\r";
        let cp_end = text.encode_utf16().count() as u32; // 12
        let text_fc = 0x400u32; // place the text well past the FIB
        let utf16 = utf16le(text);

        let mut b = DocBuilder::new();
        b.word_bytes(text_fc as usize, &utf16);

        // CLX (single UTF-16 piece) at table offset 0.
        let lcb_clx = b.clx_single_utf16(0, cp_end, text_fc);

        // Bold CHPX over "world" = chars 6..11 ⇒ bytes [fc+12, fc+22).
        // sprmCFBold (0x0835), 1-byte operand 0x01 (on).
        let world_start = text_fc + 6 * 2;
        let world_end = text_fc + 11 * 2;
        let chpx_grpprl = [0x35u8, 0x08, 0x01];
        let lcb_chpx = b.chpx_one_run(0x100, 7, world_start, world_end, &chpx_grpprl);

        b.fib(cp_end, 0, lcb_clx, 0x100, lcb_chpx, 0, 0);
        let bytes = b.build();

        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let paras = page_paragraphs(&doc);
        assert_eq!(
            paras,
            vec!["Hello world".to_string()],
            "one paragraph, text intact"
        );

        // The paragraph must contain a bold "world" run.
        let block = &doc.sections[0].pages[0].blocks[0];
        let BlockKind::Paragraph(p) = &block.kind else {
            panic!("expected a paragraph block");
        };
        let bold_text: String = p
            .runs
            .iter()
            .filter_map(|r| match r {
                model::Inline::Run(run) if run.style.bold => Some(run.text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(bold_text, "world", "the 'world' run must be bold");
        // And "Hello " must be a non-bold run.
        let plain_bold = p.runs.iter().any(|r| {
            matches!(
                r, model::Inline::Run(run) if !run.style.bold && run.text.contains("Hello")
            )
        });
        assert!(plain_bold, "'Hello ' must be a non-bold run");
    }

    #[test]
    fn main_story_excludes_following_header_text() {
        let text = "Body\rHeader\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(5, 0, lcb_clx, 0, 0, 0, 0);
        let doc = doc_to_model(&b.build()).expect("valid multi-story document");
        assert_eq!(page_paragraphs(&doc), vec!["Body".to_string()]);
    }

    #[test]
    fn two_piece_table_reassembles_in_order() {
        // Piece 0 (UTF-16): "Foo" at fc0. Piece 1 (CP1252): "Bar\r" at fc1.
        // The é (CP1252 0xE9) proves the 8-bit decode path.
        let p0 = "Foo";
        let p1 = "Bär\r"; // 'ä' = CP1252 0xE4
        let split = p0.encode_utf16().count() as u32; // 3
        let end = split + p1.chars().count() as u32; // 3 + 4 = 7

        let fc0 = 0x400u32;
        let fc1 = 0x600u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc0 as usize, &utf16le(p0));
        // CP1252 bytes for "Bär\r": B, ä(0xE4), r, \r.
        b.word_bytes(fc1 as usize, &[b'B', 0xE4, b'r', b'\r']);

        let lcb_clx = b.clx_two_pieces(0, split, end, fc0, fc1);
        b.fib(end, 0, lcb_clx, 0, 0, 0, 0);
        let bytes = b.build();

        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let paras = page_paragraphs(&doc);
        assert_eq!(
            paras,
            vec!["FooBär".to_string()],
            "pieces reassemble in CP order"
        );
    }

    #[test]
    fn papx_inner_ttp_marks_a_table_row_end() {
        let mut align = model::Align::Left;
        let mut row_end = false;
        apply_papx(&[0x4C, 0x24, 0x01], &mut align, &mut row_end);
        assert!(row_end);
        assert_eq!(align, model::Align::Left);
    }

    #[test]
    fn word_table_operands_recover_widths_and_shading() {
        let mut definition = vec![2];
        for edge in [0i16, 2000, 4000] {
            definition.extend_from_slice(&edge.to_le_bytes());
        }
        assert_eq!(tdef_table_widths(&definition), vec![100.0, 100.0]);
        let shading = [0, 0, 0, 0xFF, 0x08, 0x7F, 0x5B, 0x00, 0x00, 0x00];
        assert_eq!(
            def_table_shading(&shading, 0),
            vec![Some([8.0 / 255.0, 127.0 / 255.0, 91.0 / 255.0])]
        );
    }

    #[test]
    fn tdef_table_does_not_consume_the_following_shading_sprm() {
        let mut data = vec![0x08, 0xD6, 0x04, 0x00, 0xAA, 0xBB, 0xCC];
        data.extend_from_slice(&[0x12, 0xD6, 0x00]);
        let mut opcodes = Vec::new();
        for_each_sprm(&data, |opcode, _| opcodes.push(opcode));
        assert_eq!(opcodes, vec![0xD608, 0xD612]);
    }

    #[test]
    fn papx_ttp_marks_a_table_row_end() {
        let mut align = model::Align::Left;
        let mut row_end = false;
        apply_papx(&[0x17, 0x24, 0x01], &mut align, &mut row_end);
        assert!(row_end);
    }

    #[test]
    fn cell_marks_build_a_table() {
        // "A\u{07}B\u{07}\r" — two cells (A, B) then a row-end paragraph mark.
        // Expect one Table block with a row of two cells "A" and "B".
        let text = "A\u{07}B\u{07}\r";
        let cp_end = text.encode_utf16().count() as u32; // 5
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        let bytes = b.build();

        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let tables: Vec<&Table> = doc.sections[0].pages[0]
            .blocks
            .iter()
            .filter_map(|blk| match &blk.kind {
                BlockKind::Table(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(
            tables.len(),
            1,
            "the cell marks must build exactly one table"
        );
        let table = tables[0];
        assert_eq!(table.rows.len(), 1, "one row");
        assert_eq!(table.rows[0].cells.len(), 2, "two cells in the row");
        let cell_text =
            |c: &Cell| -> String { c.blocks.first().map(para_text).unwrap_or_default() };
        assert_eq!(cell_text(&table.rows[0].cells[0]), "A", "first cell = A");
        assert_eq!(cell_text(&table.rows[0].cells[1]), "B", "second cell = B");
    }

    #[test]
    fn table_papx_reaches_widths_and_shading_in_the_model() {
        let text = "A\u{07}B\u{07}\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let mut papx = vec![0x17, 0x24, 0x01, 0x08, 0xD6, 0x08, 0x00, 0x02];
        for edge in [0i16, 2000, 4000] {
            papx.extend_from_slice(&edge.to_le_bytes());
        }
        papx.extend_from_slice(&[0x12, 0xD6, 10]);
        papx.extend_from_slice(&[0, 0, 0, 0xFF, 0x08, 0x7F, 0x5B, 0, 0, 0]);
        let lcb_papx = papx_one_run(&mut b, 0x80, 9, fc, fc + cp_end * 2, &papx);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        let doc = doc_to_model(&b.build()).expect("valid table document");
        let table = doc.sections[0].pages[0]
            .blocks
            .iter()
            .find_map(|block| match &block.kind {
                BlockKind::Table(table) => Some(table),
                _ => None,
            })
            .expect("table");
        assert_eq!(table.col_widths, vec![100.0, 100.0]);
        assert_eq!(
            table.rows[0].cells[0].shading,
            Some([8.0 / 255.0, 127.0 / 255.0, 91.0 / 255.0])
        );
    }

    #[test]
    fn paragraph_alignment_from_papx() {
        // "Centered\r" with a PAPX setting sprmPJc = 1 (center) over its bytes.
        let text = "Centered\r";
        let cp_end = text.encode_utf16().count() as u32; // 9
        let fc = 0x400u32;
        let para_end = fc + cp_end * 2;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        // PAPX bin table at table offset 0x80, FKP page 9, sprmPJc80 (0x2403) = 1.
        let papx_grpprl = [0x03u8, 0x24, 0x01];
        let lcb_papx = papx_one_run(&mut b, 0x80, 9, fc, para_end, &papx_grpprl);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        let bytes = b.build();

        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let block = &doc.sections[0].pages[0].blocks[0];
        let BlockKind::Paragraph(p) = &block.kind else {
            panic!("expected a paragraph block");
        };
        assert_eq!(
            p.style.align,
            model::Align::Center,
            "alignment must be centered"
        );
    }

    /// Build a one-page PAPX bin table (`PlcfBtePapx`) in `1Table` at `off` naming
    /// FKP page `pn`, plus the FKP page in `WordDocument`. Maps one run
    /// `[fc_start, fc_end)` to `grpprl`. Returns the bin-table byte length.
    fn papx_one_run(
        b: &mut DocBuilder,
        off: usize,
        pn: u32,
        fc_start: u32,
        fc_end: u32,
        grpprl: &[u8],
    ) -> u32 {
        // --- the PAPX FKP page (512 bytes) at pn*512 in WordDocument ---
        let mut fkp = [0u8; 512];
        DocBuilder::put_u32(&mut fkp, 0, fc_start);
        DocBuilder::put_u32(&mut fkp, 4, fc_end);
        // One 13-byte BX at offset 8; its first byte is the word offset of the
        // PapxFkp. Put the PapxFkp at byte 480 (word offset 240).
        let papx_byte = 480usize;
        fkp[8] = (papx_byte / 2) as u8;
        // PapxInFkp: cb byte (nonzero) ⇒ grpprl len = 2*cb - 1; body = istd(2)+grpprl.
        // We need body size = 2 (istd) + grpprl.len(); choose cb so 2*cb-1 = that.
        let body_size = 2 + grpprl.len(); // istd + grpprl
        let cb = body_size.div_ceil(2); // 2*cb - 1 >= body_size
        fkp[papx_byte] = cb as u8;
        // istd (2 bytes) = 0, then the grpprl.
        let istd_off = papx_byte + 1;
        DocBuilder::put_u16(&mut fkp, istd_off, 0);
        fkp[istd_off + 2..istd_off + 2 + grpprl.len()].copy_from_slice(grpprl);
        fkp[511] = 1; // crun
        b.word_bytes(pn as usize * 512, &fkp);

        // --- the bin table (PlcfBtePapx): 2 FC keys + 1 PnFkpPapx ---
        let mut plc = vec![0u8; 4 * 2 + 4];
        DocBuilder::put_u32(&mut plc, 0, fc_start);
        DocBuilder::put_u32(&mut plc, 4, fc_end);
        DocBuilder::put_u32(&mut plc, 8, pn);
        b.table_bytes(off, &plc);
        plc.len() as u32
    }

    #[test]
    fn field_code_is_dropped_result_kept() {
        // "\u{13}HYPERLINK x\u{14}Cliquer\u{15}\r" — the field *instruction*
        // (between BEGIN and SEPARATOR) is metadata, not visible text; only the
        // cached result between SEPARATOR and END survives.
        let text = "\u{13}HYPERLINK x\u{14}Cliquer\u{15}\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        assert_eq!(page_paragraphs(&doc), vec!["Cliquer".to_string()]);
    }

    #[test]
    fn unterminated_field_result_still_kept() {
        // A field whose END never arrives keeps its result text (the trailing
        // paragraph without a terminator still counts).
        let text = "\u{13}HYPERLINK x\u{14}Cliquer";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        assert_eq!(page_paragraphs(&doc), vec!["Cliquer".to_string()]);
    }

    #[test]
    fn unterminated_field_instruction_ends_at_paragraph() {
        // A field with no SEPARATOR/END drops its instruction, and the paragraph
        // mark bounds the damage: the next paragraph's text is untouched.
        let text = "A\u{13}BROKEN x\rNext\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "Next".to_string()]
        );
    }

    #[test]
    fn nested_fields_drop_all_instructions() {
        // "A\u{13}F\u{13}G\u{14}H\u{15}I\u{14}J\u{15}K\r" — a field nested inside
        // another field's instruction: both instruction parts drop ("F", "G",
        // and the inner result "H"/"I" which is still outer instruction text);
        // only "J" (outer result) and the surrounding plain text survive.
        let text = "A\u{13}F\u{13}G\u{14}H\u{15}I\u{14}J\u{15}K\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        assert_eq!(page_paragraphs(&doc), vec!["AJK".to_string()]);
    }

    /// Wrap PNG bytes in a flat Escher blip record as found in a Word `Data`
    /// stream: an 8-byte record header (ver/instance, type, length) then the
    /// payload. The blip decoder sniffs the image magic inside the payload, so
    /// no BSE container is needed for the test.
    fn blip_record(png: &[u8]) -> Vec<u8> {
        let mut d = Vec::with_capacity(8 + png.len());
        d.extend_from_slice(&0x06E0u16.to_le_bytes()); // ver 0, instance 0x6E0
        d.extend_from_slice(&0xF01Eu16.to_le_bytes()); // blip record type
        d.extend_from_slice(&(png.len() as u32).to_le_bytes());
        d.extend_from_slice(png);
        d
    }

    /// Two distinct 1-px-class PNGs: blip 0 is 2×1, blip 1 is 1×2 — their
    /// `size_pt` (0.75 pt/px) identifies which is which in the model.
    fn two_blip_data_stream() -> Vec<u8> {
        let png1 = crate::raster::png::encode_png(2, 1, &[0xFF, 0, 0, 0xFF, 0, 0, 0, 0]);
        let png2 = crate::raster::png::encode_png(1, 2, &[0, 0, 0xFF, 0xFF, 0, 0, 0, 0]);
        let mut data = blip_record(&png1);
        data.extend_from_slice(&blip_record(&png2));
        data
    }

    /// The image blocks directly on the page (not nested in a table), as
    /// `size_pt` pairs in document order.
    fn top_level_image_sizes(doc: &Document) -> Vec<Option<(f64, f64)>> {
        doc.sections[0].pages[0]
            .blocks
            .iter()
            .filter_map(|blk| match &blk.kind {
                BlockKind::Image(img) => Some(img.size_pt),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn cell_picture_consumes_its_blip_and_keeps_order() {
        // Text "A\u{01}\u{07}\u{01}\r": a cell holding "A" plus a picture, then
        // a plain paragraph holding the second picture. Both blips must be
        // emitted, in order — the cell's placeholder consumes blip 0 (2×1) and
        // the paragraph gets blip 1 (1×2), not blip 0 again.
        let text = "A\u{01}\u{07}\u{01}\r";
        let cp_end = text.encode_utf16().count() as u32; // 5
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        b.data_stream(&two_blip_data_stream());

        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        let table = doc.sections[0].pages[0]
            .blocks
            .iter()
            .find_map(|blk| match &blk.kind {
                BlockKind::Table(t) => Some(t),
                _ => None,
            })
            .expect("one table block");
        let cell_blocks = &table.rows[0].cells[0].blocks;
        assert_eq!(
            cell_blocks.first().map(para_text).as_deref(),
            Some("A"),
            "cell text paragraph first"
        );
        let cell_image = cell_blocks
            .iter()
            .find_map(|blk| match &blk.kind {
                BlockKind::Image(img) => Some(img),
                _ => None,
            })
            .expect("the cell keeps its picture");
        assert_eq!(
            cell_image.size_pt,
            Some((1.5, 0.75)),
            "blip 0 (2x1 px) stays with the cell"
        );
        assert_eq!(
            top_level_image_sizes(&doc),
            vec![Some((0.75, 1.5))],
            "blip 1 (1x2 px) follows in order at top level"
        );
    }

    #[test]
    fn multiple_picture_placeholders_in_one_paragraph() {
        // "\u{01}\u{01}\r" — two placeholders in one paragraph must consume two
        // blips, in order.
        let text = "\u{01}\u{01}\r";
        let cp_end = text.encode_utf16().count() as u32; // 3
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        b.data_stream(&two_blip_data_stream());

        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        assert_eq!(
            top_level_image_sizes(&doc),
            vec![Some((1.5, 0.75)), Some((0.75, 1.5))],
            "both placeholders emit, in blip order"
        );
    }

    #[test]
    fn garbage_is_none_no_panic() {
        assert!(
            doc_to_model(b"not a compound file").is_none(),
            "garbage ⇒ None"
        );
        assert!(doc_to_model(&[]).is_none(), "empty ⇒ None");
        // A valid CFB but with no WordDocument stream ⇒ None.
        // (Reuse the CFB module's expectation: our builder always adds one, so we
        // craft a CFB whose WordDocument FIB magic is wrong instead.)
        let mut b = DocBuilder::new();
        b.fib(0, 0, 0, 0, 0, 0, 0);
        // Corrupt the wIdent so Fib::parse rejects it.
        b.word[0] = 0x00;
        b.word[1] = 0x00;
        let bytes = b.build();
        assert!(doc_to_model(&bytes).is_none(), "bad wIdent ⇒ None");
    }

    #[test]
    fn truncated_is_safe() {
        let text = "Hello world\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        let bytes = b.build();
        // Truncate at several points; never panic, returns None or a safe doc.
        for cut in [16usize, 256, 600, 1024, bytes.len() / 2] {
            if cut <= bytes.len() {
                let _ = doc_to_model(&bytes[..cut]);
            }
        }
    }

    #[test]
    fn cp1252_decodes_special_band() {
        // The 0x80..0x9F band must map to the CP1252 glyphs, not Latin-1.
        assert_eq!(cp1252_decode(0x80), '€');
        assert_eq!(cp1252_decode(0x92), '\u{2019}'); // right single quote
        assert_eq!(cp1252_decode(0x97), '—'); // em dash
        assert_eq!(cp1252_decode(0xE9), 'é'); // Latin-1 region passes through
        assert_eq!(cp1252_decode(b'A'), 'A');
    }

    #[test]
    fn sprm_operand_lengths() {
        // spra encodings (bits 13–15): bold (0x0835) is a toggle ⇒ spra 0 ⇒ 1 byte;
        // CHps (0x4A43) ⇒ spra 2 ⇒ 2 bytes; CCv (0x6870) ⇒ spra 3 ⇒ a 4-byte
        // COLORREF; sprmPJc (0x2403) ⇒ spra 1 ⇒ 1 byte; spra 6 ⇒ variable (None);
        // spra 7 ⇒ 3 bytes.
        assert_eq!(sprm_operand_len(0x0835), Some(1), "toggle ⇒ 1 byte");
        assert_eq!(sprm_operand_len(0x2403), Some(1), "sprmPJc ⇒ 1 byte");
        assert_eq!(sprm_operand_len(0x4A43), Some(2), "CHps ⇒ 2 bytes");
        assert_eq!(sprm_operand_len(0x6870), Some(4), "CCv ⇒ 4-byte COLORREF");
        // Construct a spra=6 opcode (bits 13..15 = 6 ⇒ 0xC000 base) ⇒ variable.
        assert_eq!(sprm_operand_len(0xC000), None, "spra=6 ⇒ variable");
        // spra=7 (bits 13..15 = 7 ⇒ 0xE000 base) ⇒ 3 bytes.
        assert_eq!(sprm_operand_len(0xE000), Some(3), "spra=7 ⇒ 3 bytes");
    }

    // ------------------------------------------------------------------
    // Lists (PlfLst/LVL + PlfLfo/LFOLVL + sprmPIlfo/sprmPIlvl)
    // ------------------------------------------------------------------

    /// Build one `LVL` record: the 28-byte `LVLF` (with empty grpprls) then the
    /// `Xst` number text. Placeholders in `text` are the raw level chars
    /// `\u{0}..=\u{8}`; `rgbxchNums` is filled with their 1-based positions,
    /// zero-terminated (mirroring what Word writes).
    fn lvl_bytes(start_at: u32, nfc: u8, text: &str) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&start_at.to_le_bytes()); // iStartAt
        v.push(nfc); // nfc (MSONFC)
        v.push(0); // jc + flag bits
        let mut nums = [0u8; 9];
        let mut k = 0;
        for (i, ch) in text.chars().enumerate() {
            if (ch as u32) <= 8 && k < 9 {
                nums[k] = (i + 1) as u8;
                k += 1;
            }
        }
        v.extend_from_slice(&nums); // rgbxchNums
        v.push(0); // ixchFollow: a tab follows the number text
        v.extend_from_slice(&[0; 8]); // dxaIndentSav + unused2
        v.push(0); // cbGrpprlChpx
        v.push(0); // cbGrpprlPapx
        v.push(0); // ilvlRestartLim
        v.push(0); // grfhic
                   // Xst: cch (u16) + cch UTF-16 units, no terminator.
        let cch = text.chars().count() as u16;
        v.extend_from_slice(&cch.to_le_bytes());
        for unit in text.encode_utf16() {
            v.extend_from_slice(&unit.to_le_bytes());
        }
        v
    }

    /// A PAPX grpprl carrying `sprmPIlfo` (0x460B, ilfo u16) then `sprmPIlvl`
    /// (0x260A, ilvl u8).
    fn list_grpprl(ilfo: u16, ilvl: u8) -> Vec<u8> {
        let mut v = vec![0x0B, 0x46];
        v.extend_from_slice(&ilfo.to_le_bytes());
        v.extend_from_slice(&[0x0A, 0x26, ilvl]);
        v
    }

    /// Build a one-page PAPX bin table whose FKP maps several runs, each
    /// `(fc_start, fc_end, grpprl)`, to distinct PapxInFkp bodies. Returns the
    /// bin-table byte length.
    fn papx_fkp_multi(
        b: &mut DocBuilder,
        off: usize,
        pn: u32,
        runs: &[(u32, u32, Vec<u8>)],
    ) -> u32 {
        let mut fkp = [0u8; 512];
        let crun = runs.len();
        for (i, (s, e, _)) in runs.iter().enumerate() {
            DocBuilder::put_u32(&mut fkp, i * 4, *s);
            DocBuilder::put_u32(&mut fkp, (i + 1) * 4, *e);
        }
        let fc_area = (crun + 1) * 4;
        // PapxInFkp bodies from byte 448 up (even, so the word offset is exact);
        // each body occupies 1 + (2*cb - 1) = 2*cb bytes, keeping the parity.
        let mut body_off = 448usize;
        for (i, (_, _, grpprl)) in runs.iter().enumerate() {
            let body_size = 2 + grpprl.len(); // istd + grpprl
            let cb = body_size.div_ceil(2);
            fkp[body_off] = cb as u8;
            DocBuilder::put_u16(&mut fkp, body_off + 1, 0); // istd
            fkp[body_off + 3..body_off + 3 + grpprl.len()].copy_from_slice(grpprl);
            fkp[fc_area + i * 13] = (body_off / 2) as u8; // BX wOffset
            body_off += 2 * cb;
        }
        fkp[511] = crun as u8;
        b.word_bytes(pn as usize * 512, &fkp);

        let mut plc = vec![0u8; 4 * (crun + 1) + 4 * crun];
        for (i, (s, e, _)) in runs.iter().enumerate() {
            DocBuilder::put_u32(&mut plc, i * 4, *s);
            DocBuilder::put_u32(&mut plc, (i + 1) * 4, *e);
        }
        for i in 0..crun {
            DocBuilder::put_u32(&mut plc, 4 * (crun + 1) + i * 4, pn);
        }
        b.table_bytes(off, &plc);
        plc.len() as u32
    }

    /// The concatenated text of a list item's first paragraph.
    fn item_text(item: &model::ListItem) -> String {
        item.blocks.first().map(para_text).unwrap_or_default()
    }

    /// Extract the single `List` block of a one-block page.
    fn only_list(doc: &Document) -> &model::List {
        let blocks = &doc.sections[0].pages[0].blocks;
        assert_eq!(blocks.len(), 1, "expected exactly one block");
        match &blocks[0].kind {
            BlockKind::List(list) => list,
            other => panic!("expected a List block, got {other:?}"),
        }
    }

    /// Wire a standard list document: `text` at `fc`, one PAPX run per
    /// `(fc_start, fc_end, grpprl)`, one LST (lsid 42) with `levels`, one LFO
    /// (ilfo 1) with `overrides`. Table stream layout: PlfLst at 0x200 (LVLs
    /// appended), PlfLfo at 0x400.
    #[allow(clippy::too_many_arguments)]
    fn list_doc(
        text: &str,
        runs: &[(u32, u32, Vec<u8>)],
        simple: bool,
        levels: &[Vec<u8>],
        overrides: &[(u8, u32)],
    ) -> Vec<u8> {
        let fc = 0x400u32;
        let cp_end = text.encode_utf16().count() as u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let lcb_papx = papx_fkp_multi(&mut b, 0x80, 9, runs);
        let lcb_lst = b.plf_lst(0x200, 42, simple, levels);
        let lcb_lfo = b.plf_lfo(0x400, 42, overrides);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        b.fib_list_tables(0x200, lcb_lst, 0x400, lcb_lfo);
        b.build()
    }

    /// Nine LVLs whose first two entries are `l0`/`l1`, the rest decimal "%1.".
    fn nine_levels(l0: Vec<u8>, l1: Vec<u8>) -> Vec<Vec<u8>> {
        let mut levels = vec![l0, l1];
        for _ in 2..9 {
            levels.push(lvl_bytes(1, 0x00, "\u{0}."));
        }
        levels
    }

    #[test]
    fn ordered_list_from_lfo_and_lvl_tables() {
        // "One\rTwo\r" — both paragraphs ilfo 1 / ilvl 0; the LST is a
        // multi-level list with a decimal level 0 ("%1.") and a lower-alpha
        // level 1 ("%1)"). Expect one ordered List block of two items.
        let fc = 0x400u32;
        let end = fc + 8 * 2;
        let levels = nine_levels(lvl_bytes(1, 0x00, "\u{0}."), lvl_bytes(1, 0x04, "\u{0})"));
        let bytes = list_doc(
            "One\rTwo\r",
            &[(fc, end, list_grpprl(1, 0))],
            false,
            &levels,
            &[],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let list = only_list(&doc);
        assert!(list.ordered, "decimal level ⇒ ordered");
        assert_eq!(list.marker, model::ListMarker::Decimal);
        assert_eq!(list.marker_suffix, Some('.'));
        assert_eq!(list.start, 1, "iStartAt 1");
        assert_eq!(list.items.len(), 2);
        assert_eq!(item_text(&list.items[0]), "One");
        assert_eq!(item_text(&list.items[1]), "Two");
        assert_eq!(
            list.items.iter().map(|i| i.level).collect::<Vec<_>>(),
            vec![0, 0]
        );
        // The per-depth table survives: level 1 is lower-alpha with a ')' suffix.
        assert_eq!(list.levels.len(), 9);
        assert_eq!(list.levels[1].marker, model::ListMarker::LowerAlpha);
        assert_eq!(list.levels[1].suffix, Some(')'));
    }

    #[test]
    fn bullet_list_keeps_the_lvl_bullet_char() {
        // A simple bullet list: nfc 0x17, number text is the font-tagged bullet
        // char 0xF0B7 (Symbol-font '•') — the high nibble carries the font and
        // masks away to 0x00B7 '·' per MS-DOC "Determining List Formatting".
        let fc = 0x400u32;
        let end = fc + 4 * 2;
        let levels = vec![lvl_bytes(1, 0x17, "\u{F0B7}")];
        let bytes = list_doc(
            "A\rB\r",
            &[(fc, end, list_grpprl(1, 0))],
            true,
            &levels,
            &[],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let list = only_list(&doc);
        assert!(!list.ordered, "bullet ⇒ unordered");
        assert_eq!(list.marker, model::ListMarker::Bullet('·'));
        assert_eq!(list.start, 1);
        assert_eq!(list.items.len(), 2);
        assert_eq!(item_text(&list.items[0]), "A");
        assert_eq!(item_text(&list.items[1]), "B");
    }

    #[test]
    fn nested_levels_keep_ilvl_and_per_level_markers() {
        // "A\rB\rC\r": A ilvl 0 (decimal "%1."), B ilvl 1 (lower-alpha "%1)"),
        // C back to ilvl 0 — one list whose items keep their own depth.
        let fc = 0x400u32;
        let para = 2 * 2; // "X\r" = 2 chars = 4 bytes
        let runs = vec![
            (fc, fc + para, list_grpprl(1, 0)),
            (fc + para, fc + 2 * para, list_grpprl(1, 1)),
            (fc + 2 * para, fc + 3 * para, list_grpprl(1, 0)),
        ];
        let levels = nine_levels(lvl_bytes(1, 0x00, "\u{0}."), lvl_bytes(1, 0x04, "\u{0})"));
        let bytes = list_doc("A\rB\rC\r", &runs, false, &levels, &[]);
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let list = only_list(&doc);
        assert_eq!(list.items.len(), 3, "same ilfo ⇒ one list");
        assert_eq!(
            list.items.iter().map(|i| i.level).collect::<Vec<_>>(),
            vec![0, 1, 0],
            "ilvl survives per item"
        );
        assert_eq!(item_text(&list.items[1]), "B");
    }

    #[test]
    fn lvl_i_start_at_is_the_list_start() {
        let fc = 0x400u32;
        let end = fc + 4 * 2;
        let levels = nine_levels(lvl_bytes(3, 0x00, "\u{0}."), lvl_bytes(1, 0x00, "\u{0}."));
        let bytes = list_doc(
            "A\rB\r",
            &[(fc, end, list_grpprl(1, 0))],
            false,
            &levels,
            &[],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let list = only_list(&doc);
        assert_eq!(list.start, 3, "the LVL's iStartAt seeds the list");
        assert_eq!(list.levels[0].start, 3);
    }

    #[test]
    fn lfolvl_start_at_override_wins() {
        // LVL says iStartAt 1, but the LFOData's LFOLVL overrides level 0 to 7.
        let fc = 0x400u32;
        let end = fc + 4 * 2;
        let levels = nine_levels(lvl_bytes(1, 0x00, "\u{0}."), lvl_bytes(1, 0x00, "\u{0}."));
        let bytes = list_doc(
            "A\rB\r",
            &[(fc, end, list_grpprl(1, 0))],
            false,
            &levels,
            &[(0, 7)],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let list = only_list(&doc);
        assert_eq!(list.start, 7, "LFOLVL.fStartAt overrides lvlf.iStartAt");
        assert_eq!(list.levels[0].start, 7);
        assert_eq!(list.levels[1].start, 1, "other levels keep the LVL start");
    }

    #[test]
    fn roman_and_alpha_nfc_map_to_model_markers() {
        assert_eq!(ordered_marker(0x00), model::ListMarker::Decimal);
        assert_eq!(ordered_marker(0x01), model::ListMarker::UpperRoman);
        assert_eq!(ordered_marker(0x02), model::ListMarker::LowerRoman);
        assert_eq!(ordered_marker(0x03), model::ListMarker::UpperAlpha);
        assert_eq!(ordered_marker(0x04), model::ListMarker::LowerAlpha);
        // Exotic schemes (ordinal, ideodigital, …) approximate to decimal.
        assert_eq!(ordered_marker(0x05), model::ListMarker::Decimal);
    }

    #[test]
    fn marker_affixes_come_from_single_placeholder_text() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(
            marker_affixes(&chars("\u{0}.")),
            (None, Some('.')),
            "plain numbered level"
        );
        assert_eq!(
            marker_affixes(&chars("(\u{0})")),
            (Some("(".to_string()), Some(')')),
            "parenthesized level"
        );
        // Multi-placeholder templates ("1-a)") are outside the subset: no
        // prefix/suffix is guessed.
        assert_eq!(marker_affixes(&chars("\u{0}-\u{1})")), (None, None));
        assert_eq!(marker_affixes(&chars("\u{0}")), (None, None));
    }

    #[test]
    fn bullet_char_masks_the_font_nibble() {
        assert_eq!(bullet_char(&['\u{F0B7}']), '·', "0xF0B7 ⇒ 0x00B7");
        assert_eq!(bullet_char(&['o']), 'o', "a plain char is kept");
        assert_eq!(
            bullet_char(&[]),
            '•',
            "empty text falls back to the default bullet"
        );
    }

    #[test]
    fn paragraphs_without_list_tables_stay_plain() {
        // PAPX claims ilfo 1 but the FIB names no list tables: the paragraphs
        // must degrade to ordinary paragraphs (never panic, never invent a list).
        let text = "A\rB\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let lcb_papx = papx_one_run(&mut b, 0x80, 9, fc, fc + cp_end * 2, &list_grpprl(1, 0));
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "B".to_string()],
            "no list tables ⇒ plain paragraphs"
        );
    }

    #[test]
    fn mixed_list_and_plain_paragraphs_split_blocks() {
        // "A\rB\r": only A is in the list (ilfo 1); B has no list sprms. Expect
        // a one-item List followed by a plain Paragraph.
        let fc = 0x400u32;
        let para = 2 * 2;
        let runs = vec![
            (fc, fc + para, list_grpprl(1, 0)),
            (fc + para, fc + 2 * para, vec![0x03, 0x24, 0x01]), // sprmPJc only
        ];
        let levels = nine_levels(lvl_bytes(1, 0x00, "\u{0}."), lvl_bytes(1, 0x00, "\u{0}."));
        let bytes = list_doc("A\rB\r", &runs, false, &levels, &[]);
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        let blocks = &doc.sections[0].pages[0].blocks;
        assert_eq!(blocks.len(), 2, "list, then plain paragraph");
        assert!(matches!(blocks[0].kind, BlockKind::List(_)));
        let BlockKind::List(list) = &blocks[0].kind else {
            unreachable!()
        };
        assert_eq!(list.items.len(), 1);
        assert_eq!(item_text(&list.items[0]), "A");
        assert_eq!(para_text(&blocks[1]), "B");
    }

    #[test]
    fn nfc_none_static_text_level_stays_a_paragraph() {
        // nfc 0xFF ("no number", e.g. the spec example's "Example:" level) is
        // neither ordered nor a bullet: outside the subset ⇒ plain paragraph.
        let fc = 0x400u32;
        let end = fc + 8 * 2;
        let levels = nine_levels(lvl_bytes(1, 0xFF, "Example:"), lvl_bytes(1, 0x00, "\u{0}."));
        let bytes = list_doc(
            "One\rTwo\r",
            &[(fc, end, list_grpprl(1, 0))],
            false,
            &levels,
            &[],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["One".to_string(), "Two".to_string()],
            "nfc 0xFF stays prose"
        );
    }

    #[test]
    fn unknown_ilfo_or_level_degrades_to_plain_paragraphs() {
        let levels = vec![lvl_bytes(1, 0x00, "\u{0}.")];
        // (a) ilfo 5 with a single LFO.
        let fc = 0x400u32;
        let end = fc + 4 * 2;
        let bytes = list_doc(
            "A\rB\r",
            &[(fc, end, list_grpprl(5, 0))],
            true,
            &levels,
            &[],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "B".to_string()],
            "ilfo out of range ⇒ plain"
        );
        // (b) ilvl 3 on a one-level simple list.
        let bytes = list_doc(
            "A\rB\r",
            &[(fc, end, list_grpprl(1, 3))],
            true,
            &levels,
            &[],
        );
        let doc = doc_to_model(&bytes).expect("valid .doc must parse");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "B".to_string()],
            "ilvl out of range ⇒ plain"
        );
    }

    #[test]
    fn truncated_list_tables_are_safe() {
        let fc = 0x400u32;
        let cp_end = 4u32; // "A\rB\r"
                           // (a) lcbPlfLst = 2: only cLst, no LSTF.
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le("A\rB\r"));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let lcb_papx = papx_one_run(&mut b, 0x80, 9, fc, fc + cp_end * 2, &list_grpprl(1, 0));
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        b.fib_list_tables(0x200, 2, 0x400, 0);
        let doc = doc_to_model(&b.build()).expect("truncated PlfLst still parses");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "B".to_string()]
        );

        // (b) A LVL claiming a 200-byte grpprlPapx, placed so the declared
        // length runs past the end of the table stream (PlfLst at 0xF00 ⇒ the
        // LVL lands at 0xF1E; 0xF1E + 28 + 200 > 4096): the level is skipped,
        // the LST ends up with no levels ⇒ plain paragraphs.
        let mut bad_lvl = Vec::new();
        bad_lvl.extend_from_slice(&1u32.to_le_bytes()); // iStartAt
        bad_lvl.push(0x00); // nfc
        bad_lvl.extend_from_slice(&[0; 19]); // flags + rgbxchNums + ixchFollow + dxa/unused
        bad_lvl.push(0); // cbGrpprlChpx (offset 24)
        bad_lvl.push(200); // cbGrpprlPapx (offset 25) — absurd
        bad_lvl.extend_from_slice(&[0; 2]); // ilvlRestartLim + grfhic
        bad_lvl.extend_from_slice(&1u16.to_le_bytes()); // xst cch 1
        bad_lvl.extend_from_slice(&[0x2E, 0x00]); // "."
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le("A\rB\r"));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let lcb_papx = papx_one_run(&mut b, 0x80, 9, fc, fc + cp_end * 2, &list_grpprl(1, 0));
        let lcb_lst = b.plf_lst(0xF00, 42, true, &[bad_lvl]);
        let lcb_lfo = b.plf_lfo(0x400, 42, &[]);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        b.fib_list_tables(0xF00, lcb_lst, 0x400, lcb_lfo);
        let doc = doc_to_model(&b.build()).expect("corrupt LVL still parses");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "B".to_string()],
            "corrupt LVL ⇒ graceful plain paragraphs"
        );

        // (c) lcbPlfLfo too small for the declared lfoMac: LFO walk stops early;
        // no resolution ⇒ plain paragraphs, no panic.
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le("A\rB\r"));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let lcb_papx = papx_one_run(&mut b, 0x80, 9, fc, fc + cp_end * 2, &list_grpprl(1, 0));
        b.plf_lfo(0x400, 42, &[]);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        b.fib_list_tables(0x200, 0, 0x400, 5); // says lfoMac exists but is cut off
        let doc = doc_to_model(&b.build()).expect("truncated PlfLfo still parses");
        assert_eq!(
            page_paragraphs(&doc),
            vec!["A".to_string(), "B".to_string()]
        );
    }

    #[test]
    fn fib_header_only_yields_an_empty_document() {
        // Regression: a `WordDocument` stream that is just a FIB header
        // (`wIdent` + `nFib`) followed by NULs — every count-prefixed array is
        // zero, so `cbRgFcLcb == 0` and *all* fc/lcb pairs are absent. Absent
        // means `(0, 0)`, not a parse failure: the reader must still yield the
        // well-formed empty one-page document (the OLE2 routing test relies on
        // this).
        let mut b = DocBuilder::new();
        b.word.iter_mut().for_each(|byte| *byte = 0);
        DocBuilder::put_u16(&mut b.word, 0, WIDENT);
        DocBuilder::put_u16(&mut b.word, 2, 0x00C1);
        let doc = doc_to_model(&b.build()).expect("FIB header alone must parse");
        assert_eq!(doc.sections.len(), 1);
        assert_eq!(doc.sections[0].pages.len(), 1, "one empty page");
        assert!(doc.sections[0].pages[0].blocks.is_empty());
    }

    #[test]
    fn short_fib_rg_fc_lcb_hides_the_list_pairs() {
        // A FIB whose cbRgFcLcb stops before pairs 73/74 (older writers): the
        // list pairs must read as absent, not as garbage from the text area.
        let text = "A\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0, 0);
        DocBuilder::put_u16(&mut b.word, 52, 34); // cbRgFcLcb stops at pair 33
        let doc = doc_to_model(&b.build()).expect("short FIB blob still parses");
        assert_eq!(page_paragraphs(&doc), vec!["A".to_string()]);
    }

    #[test]
    fn list_text_fields_and_pictures_are_untouched() {
        // A list item holding a field (cached result kept) and a picture
        // placeholder must keep both behaviours: the field result text stays in
        // the item, the blip still surfaces as an image block.
        let text = "\u{13}X\u{14}Shown\u{15}\u{1}\rPlain\r";
        let cp_end = text.encode_utf16().count() as u32;
        let fc = 0x400u32;
        let end = fc + cp_end * 2;
        let levels = nine_levels(lvl_bytes(1, 0x00, "\u{0}."), lvl_bytes(1, 0x00, "\u{0}."));
        let runs = vec![(fc, end, list_grpprl(1, 0))];
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16le(text));
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);
        let lcb_papx = papx_fkp_multi(&mut b, 0x80, 9, &runs);
        let lcb_lst = b.plf_lst(0x200, 42, false, &levels);
        let lcb_lfo = b.plf_lfo(0x400, 42, &[]);
        b.fib(cp_end, 0, lcb_clx, 0, 0, 0x80, lcb_papx);
        b.fib_list_tables(0x200, lcb_lst, 0x400, lcb_lfo);
        b.data_stream(&two_blip_data_stream());
        let doc = doc_to_model(&b.build()).expect("valid .doc must parse");
        let blocks = &doc.sections[0].pages[0].blocks;
        // As for plain paragraphs, the picture is lifted out as a top-level
        // image ahead of its paragraph's block: Image, then one List grouping
        // the field paragraph ("Shown") and "Plain" (same ilfo).
        assert!(
            matches!(blocks[0].kind, BlockKind::Image(_)),
            "the blip is lifted out ahead of the paragraph"
        );
        assert_eq!(
            top_level_image_sizes(&doc),
            vec![Some((1.5, 0.75))],
            "the blip is still emitted in order"
        );
        let BlockKind::List(list) = &blocks[1].kind else {
            panic!("the two list paragraphs fold into one list");
        };
        assert_eq!(list.items.len(), 2, "same ilfo ⇒ one list");
        assert_eq!(
            item_text(&list.items[0]),
            "Shown",
            "cached field result survives"
        );
        assert_eq!(item_text(&list.items[1]), "Plain");
    }

    /// A fixed-layout DOC carries anchors in the main story and visible text in
    /// `ccpTxbx`; FSPA and the textbox CP table restore its position as well.
    #[test]
    fn fixed_textbox_story_restores_text_and_fspa_frame() {
        let main = "\u{08}\r";
        let txbx = "In a box\r";
        let text = format!("{main}{txbx}");
        let utf16: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let fc = 0x400u32;
        let mut b = DocBuilder::new();
        b.word_bytes(fc as usize, &utf16);
        let cp_end = text.chars().count() as u32;
        let lcb_clx = b.clx_single_utf16(0, cp_end, fc);

        // One FSPA after the two main-story CPs: (100, 200)..(300, 400) twips.
        let mut spa = vec![0u8; 34];
        DocBuilder::put_u32(&mut spa, 4, 1);
        DocBuilder::put_u32(&mut spa, 8, 1);
        for (off, value) in [(12, 100u32), (16, 200), (20, 300), (24, 400)] {
            DocBuilder::put_u32(&mut spa, off, value);
        }
        DocBuilder::put_u16(&mut spa, 8 + 20, 0x2000); // fRcaSimple: page-relative
        b.table_bytes(64, &spa);
        let mut cps = vec![0u8; 8];
        DocBuilder::put_u32(&mut cps, 4, txbx.chars().count() as u32);
        b.table_bytes(128, &cps);
        b.fib_textboxes(
            main.chars().count() as u32,
            txbx.chars().count() as u32,
            0,
            lcb_clx,
            64,
            spa.len() as u32,
            128,
            cps.len() as u32,
        );
        let doc = doc_to_model(&b.build()).expect("valid fixed-layout .doc");
        let page = &doc.sections[0].pages[0];
        assert!(page.absolute, "a page made of text boxes is absolute");
        let block =
            page.blocks
                .iter()
                .find(|block| match &block.kind {
                    BlockKind::Paragraph(p) => p.runs.iter().any(
                        |r| matches!(r, model::Inline::Run(run) if run.text.contains("In a box")),
                    ),
                    _ => false,
                })
                .unwrap_or_else(|| panic!("textbox content missing: {:?}", page_paragraphs(&doc)));
        let frame = block.frame.expect("FSPA frame");
        assert_eq!(
            (frame.x, frame.y, frame.w, frame.h),
            (5.0, 10.0, 10.0, 10.0)
        );
    }
}
