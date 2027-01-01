//! A from-scratch reader for **legacy PowerPoint 97–2003 (`.ppt`)** — the
//! Microsoft binary presentation format ([MS-PPT]). Zero dependencies; it reads
//! real records, not a text-scrape heuristic.
//!
//! A `.ppt` is an OLE2 / CFB compound file (parsed by [`crate::convert::cfb`])
//! holding two streams of interest: **`Current User`** (a `CurrentUserAtom`
//! whose `offsetToCurrentEdit` points at the most recent edit) and **`PowerPoint
//! Document`** (the record tree itself). Resolution proceeds exactly as the spec
//! prescribes:
//!
//! 1. **Persist directory.** From `Current User` read `offsetToCurrentEdit`, seek
//!    there in `PowerPoint Document` to the newest `UserEditAtom`, then follow its
//!    `offsetLastEdit` backwards through the whole edit chain. Each `UserEditAtom`
//!    references a `PersistDirectoryAtom` (at `offsetPersistDirectory`) which maps
//!    **persist-object IDs → byte offsets** within the stream. Newer edits win on
//!    a duplicate id.
//! 2. **Document container.** The newest `UserEditAtom.docPersistIdRef` resolves
//!    (through the persist map) to the `DocumentContainer`.
//! 3. **Slides.** Each `SlidePersistAtom` in the document's `SlideListWithText`
//!    gives a slide's persist id; the persist map turns that into the offset of a
//!    `SlideContainer`. Its `OfficeArtDg` drawing holds the text: each
//!    `OfficeArtClientTextbox` pairs a `TextHeaderAtom` (placeholder kind:
//!    title/body/notes/…) with a `TextCharsAtom` (UTF-16LE) or `TextBytesAtom`
//!    (CP1252). Paragraph breaks are `\r`; vertical-tabs are soft line breaks.
//! 4. **Notes.** The `NotesPersistAtom`s in `SlideListWithText` (instance "notes")
//!    map note persist ids to `NotesContainer`s; a note's body text becomes the
//!    owning slide's [`Slide::notes`].
//!
//! Optional run/paragraph formatting (`StyleTextPropAtom`) is lowered onto the
//! resulting [`CharStyle`]/[`Align`] as far as the structure allows. Non-
//! placeholder master content is inherited by each slide, and OLE chart previews
//! survive as rasterised metafile images.
//!
//! **Tables.** MS-PPT has no table record: a PowerPoint 2002/2003 table is an
//! Escher group shape whose children are the cell rectangles (see the
//! `binary tables (group-of-cells)` section near [`slide_table_blocks`]). A
//! group whose anchored children tile a strict rectangular grid (≥ 4 span-1
//! cells, shared edges, complete coverage) is reconstructed into a native
//! [`Table`] block — column widths, row heights, frame, per-cell styled text,
//! fill shading, per-cell borders and vertical anchoring — and its cells no
//! longer leak into the slide's shapes or text placeholders. Merged cells,
//! decorative (non-tiling) groups, and groups of fewer than four cells keep
//! the historical shapes + placeholders fallback. Animations remain out of
//! scope.
//!
//! **Robustness.** The bytes are untrusted. Every record walk is bounded (capped
//! by the stream length and an explicit iteration limit), the `UserEditAtom`
//! chain is cycle-guarded by a visited-offset set, all field reads are
//! length-checked, and any truncated/garbage input yields `None`/empty rather
//! than a panic or an infinite loop.
//!
//! [MS-PPT]: https://learn.microsoft.com/openspecs/office_file_formats/ms-ppt/

use crate::content::vector::PathSeg;
use crate::convert::cfb::Cfb;
use crate::convert::escher;
use crate::model::{
    Align, Block, BlockKind, BorderStyle, Cell, CellVAlign, CharStyle, Document, ImageRef, Inline,
    InlineRun, Page, PageGeometry, ParaBorder, Paragraph, ParagraphStyle, Placeholder,
    PlaceholderRole, Rect, Row, Section, Shape, Slide, SlideBlock, Table, TextBox,
};
use std::collections::BTreeMap;

// ───────────────────────────── record type codes ─────────────────────────────
//
// Subset of the `RecordType` enumeration (MS-PPT §2.13.24) needed to navigate
// from the persist directory down to per-slide text. Container records carry
// `recVer == 0xF`; the rest are atoms.

const RT_DOCUMENT: u16 = 0x03E8; // DocumentContainer
const RT_SLIDE: u16 = 0x03EE; // SlideContainer
const RT_SLIDE_ATOM: u16 = 0x03EF; // SlideAtom (masterIdRef)
const RT_NOTES: u16 = 0x03F0; // NotesContainer
const RT_MAIN_MASTER: u16 = 0x03F8; // MainMasterContainer

const RT_SLIDE_LIST_WITH_TEXT: u16 = 0x0FF0; // SlideListWithTextContainer
const RT_SLIDE_PERSIST_ATOM: u16 = 0x03F3; // SlidePersistAtom
const RT_NOTES_ATOM: u16 = 0x03F1; // NotesAtom (notes → owning slide id)
const RT_DOCUMENT_ATOM: u16 = 0x0401; // DocumentAtom (slideSize)
const RT_COLOR_SCHEME_ATOM: u16 = 0x07F0; // ColorSchemeAtom (8 COLORREFs)

const RT_PPDRAWING: u16 = 0x040C; // PPDrawingContainer
const RT_TEXT_HEADER_ATOM: u16 = 0x0F9F; // TextHeaderAtom (placeholder kind)
const RT_TEXT_CHARS_ATOM: u16 = 0x0FA0; // TextCharsAtom (UTF-16LE)
const RT_TEXT_BYTES_ATOM: u16 = 0x0FA8; // TextBytesAtom (CP1252)
const RT_STYLE_TEXT_PROP_ATOM: u16 = 0x0FA1; // StyleTextPropAtom (run/para props)

const RT_PERSIST_DIRECTORY_ATOM: u16 = 0x1772; // PersistDirectoryAtom
const RT_USER_EDIT_ATOM: u16 = 0x0FF5; // UserEditAtom

// Office-Art (escher) drawing records (MS-ODRAW). Containers have `recVer 0xF`.
const RT_DG_CONTAINER: u16 = 0xF002; // OfficeArtDgContainer
const RT_SPGR_CONTAINER: u16 = 0xF003; // OfficeArtSpgrContainer (group)
const RT_SP_CONTAINER: u16 = 0xF004; // OfficeArtSpContainer (one shape)
const RT_FOPT: u16 = 0xF00B; // OfficeArtFOPT (shape properties)
const RT_CLIENT_TEXTBOX: u16 = 0xF00D; // OfficeArtClientTextbox (holds text records)

/// Container records have `recVer == 0xF` (MS-PPT §2.3.1 record header).
const REC_VER_CONTAINER: u16 = 0xF;

/// Hard cap on records visited in any single container walk — a defence against
/// a crafted file that would otherwise make the walker spin.
const MAX_RECORDS: usize = 1 << 18;

// ───────────────────────────── public entry point ────────────────────────────

/// Parse legacy `.ppt` (MS-PPT) `bytes` into a [`Document`] whose single
/// [`BlockKind::Slide`] holds one [`Slide`] per slide, each carrying its
/// placeholder paragraphs (title first, then body) and any speaker notes.
///
/// Returns `None` when the bytes are not a Compound File, lack a `PowerPoint
/// Document` stream, or yield no resolvable slide text. Never panics or loops.
pub fn ppt_to_model(bytes: &[u8]) -> Option<Document> {
    let cfb = Cfb::open(bytes)?;
    let doc_stream = cfb.read_stream("PowerPoint Document")?;
    if doc_stream.is_empty() {
        return None;
    }
    // `Current User` gives the entry offset; if absent or unusable, fall back to
    // scanning for the newest `UserEditAtom` directly in the document stream.
    let current_user = cfb.read_stream("Current User").unwrap_or_default();
    let entry = current_edit_offset(&current_user).unwrap_or(0);

    let persist = PersistDirectory::resolve(&doc_stream, entry);
    let pictures = cfb
        .read_stream("Pictures")
        .map(|data| escher::collect_blips(&data))
        .unwrap_or_default();
    let mut images = BTreeMap::new();
    let slides = build_slides(&doc_stream, &persist, &pictures, &mut images);
    if slides.is_empty() {
        return None;
    }

    let mut document = slide_document(slides);
    document.resources.images = images;
    Some(document)
}

// ───────────────────────────── record primitives ─────────────────────────────

/// One parsed record header (MS-PPT §2.3.1): version nibble, 12-bit instance,
/// type, and the byte range of the record's data (following the 8-byte header).
#[derive(Debug, Clone, Copy)]
struct RecHeader {
    rec_ver: u16,
    rec_instance: u16,
    rec_type: u16,
    /// Offset of the record's *data* within the stream (header end).
    data_start: usize,
    /// Offset one past the record's data.
    data_end: usize,
}

impl RecHeader {
    fn is_container(&self) -> bool {
        self.rec_ver == REC_VER_CONTAINER
    }

    /// The record's data slice within `stream`, length-checked.
    fn data<'a>(&self, stream: &'a [u8]) -> Option<&'a [u8]> {
        stream.get(self.data_start..self.data_end)
    }
}

/// Read the 8-byte record header at `off`. The combined `recVer`/`recInstance`
/// `u16` packs `recVer` in the low 4 bits and `recInstance` in the high 12.
/// Returns `None` if the header — or the data length it declares — runs past the
/// stream end.
fn read_header(stream: &[u8], off: usize) -> Option<RecHeader> {
    let ver_inst = read_u16(stream, off)?;
    let rec_type = read_u16(stream, off + 2)?;
    let rec_len = read_u32(stream, off + 4)? as usize;
    let data_start = off.checked_add(8)?;
    let data_end = data_start.checked_add(rec_len)?;
    if data_end > stream.len() {
        return None;
    }
    Some(RecHeader {
        rec_ver: ver_inst & 0x000F,
        rec_instance: ver_inst >> 4,
        rec_type,
        data_start,
        data_end,
    })
}

/// Iterate the child records contained directly within `[start, end)` of
/// `stream`, invoking `f` on each header. Bounded by [`MAX_RECORDS`] and by the
/// fact that every step advances past a non-empty 8-byte header, so it always
/// terminates. A malformed length that would not advance the cursor stops the
/// walk cleanly.
fn for_each_child<F: FnMut(&RecHeader)>(stream: &[u8], start: usize, end: usize, mut f: F) {
    let end = end.min(stream.len());
    let mut off = start;
    let mut steps = 0usize;
    while off + 8 <= end && steps < MAX_RECORDS {
        let Some(h) = read_header(stream, off) else {
            break;
        };
        // The next record begins right after this one's data.
        let next = h.data_end;
        if next <= off {
            break; // no forward progress ⇒ corruption; stop
        }
        f(&h);
        off = next;
        steps += 1;
    }
}

/// Find the first direct child of `[start, end)` whose type is `rec_type`.
fn find_child(stream: &[u8], start: usize, end: usize, rec_type: u16) -> Option<RecHeader> {
    let mut found = None;
    for_each_child(stream, start, end, |h| {
        if found.is_none() && h.rec_type == rec_type {
            found = Some(*h);
        }
    });
    found
}

// ───────────────────────────── persist resolution ────────────────────────────

/// The resolved persist directory: a map from persist-object id to the byte
/// offset of its record in the `PowerPoint Document` stream, plus the document
/// container's persist id taken from the newest edit.
#[derive(Debug, Default)]
struct PersistDirectory {
    /// persist id → stream offset of the referenced record's header.
    offsets: BTreeMap<u32, usize>,
    /// `docPersistIdRef` of the most recent `UserEditAtom`.
    doc_persist_id: Option<u32>,
}

impl PersistDirectory {
    /// Resolve the persist directory by walking the `UserEditAtom` chain starting
    /// at `entry` (the `Current User`'s `offsetToCurrentEdit`). Newer edits are
    /// visited first, so their persist entries take precedence; the chain is
    /// cycle-guarded and bounded.
    fn resolve(stream: &[u8], entry: usize) -> PersistDirectory {
        let mut dir = PersistDirectory::default();
        let mut visited: Vec<usize> = Vec::new();
        let mut off = entry;
        let mut steps = 0usize;
        // The chain can be at most one edit per record; cap generously by the
        // stream length (every edit consumes ≥ a header) and a hard ceiling.
        let cap = (stream.len() / 8).saturating_add(1).min(MAX_RECORDS);

        while steps < cap {
            // Stop on a re-visited offset (cycle) or an out-of-range pointer.
            if visited.contains(&off) {
                break;
            }
            visited.push(off);

            let Some(edit) = read_user_edit_atom(stream, off) else {
                break;
            };
            // The most recent edit (visited first) owns the document reference.
            if dir.doc_persist_id.is_none() && edit.doc_persist_id_ref != 0 {
                dir.doc_persist_id = Some(edit.doc_persist_id_ref);
            }
            // Merge this edit's persist directory; do NOT overwrite ids already
            // set by a newer edit (insert-if-absent).
            dir.merge_persist_dir(stream, edit.offset_persist_directory);

            if edit.offset_last_edit == 0 || edit.offset_last_edit >= stream.len() {
                break; // start of the chain (or invalid) ⇒ done
            }
            off = edit.offset_last_edit;
            steps += 1;
        }

        // If `Current User` was missing/garbage, `entry == 0` may not point at a
        // UserEditAtom. As a fallback, scan the whole stream for the LAST
        // UserEditAtom (highest offset = newest) and re-resolve from there.
        if dir.offsets.is_empty() || dir.doc_persist_id.is_none() {
            if let Some(scan) = scan_last_user_edit(stream) {
                if scan != entry {
                    return PersistDirectory::resolve(stream, scan);
                }
            }
        }
        dir
    }

    /// Read the `PersistDirectoryAtom` at `off` and fold its (persist id →
    /// offset) entries into `self`, without clobbering ids already recorded.
    fn merge_persist_dir(&mut self, stream: &[u8], off: usize) {
        if off == 0 || off >= stream.len() {
            return;
        }
        let Some(h) = read_header(stream, off) else {
            return;
        };
        if h.rec_type != RT_PERSIST_DIRECTORY_ATOM {
            return;
        }
        let Some(data) = h.data(stream) else {
            return;
        };
        for (id, offset) in parse_persist_directory(data) {
            // Offset must address a real record header within the stream.
            if (offset as usize) + 8 <= stream.len() {
                self.offsets.entry(id).or_insert(offset as usize);
            }
        }
    }

    /// Resolve a persist id to the offset of the record it references.
    fn offset_of(&self, id: u32) -> Option<usize> {
        self.offsets.get(&id).copied()
    }
}

/// One `UserEditAtom`'s fields we need (MS-PPT §2.3.3): the previous edit's
/// offset, this edit's persist-directory offset, and the document persist id.
#[derive(Debug, Clone, Copy)]
struct UserEditAtom {
    offset_last_edit: usize,
    offset_persist_directory: usize,
    doc_persist_id_ref: u32,
}

/// Read a `UserEditAtom` whose header sits at `off`. The atom's data layout is:
/// `lastSlideIdRef`(4) `version`(2) `minorVersion`(1) `majorVersion`(1)
/// `offsetLastEdit`(4) `offsetPersistDirectory`(4) `docPersistIdRef`(4) … —
/// only the three offsets/ids above are consumed. `None` if the header at `off`
/// is not a `UserEditAtom` or the data is too short.
fn read_user_edit_atom(stream: &[u8], off: usize) -> Option<UserEditAtom> {
    let h = read_header(stream, off)?;
    if h.rec_type != RT_USER_EDIT_ATOM {
        return None;
    }
    let d = h.data(stream)?;
    // Need at least up to docPersistIdRef: 4+2+1+1+4+4+4 = 20 bytes.
    if d.len() < 20 {
        return None;
    }
    let offset_last_edit = u32_at(d, 8)? as usize;
    let offset_persist_directory = u32_at(d, 12)? as usize;
    let doc_persist_id_ref = u32_at(d, 16)?;
    Some(UserEditAtom {
        offset_last_edit,
        offset_persist_directory,
        doc_persist_id_ref,
    })
}

/// Scan the entire stream for the highest-offset `UserEditAtom` (the newest
/// edit). Used only as a fallback when `Current User` did not give a usable
/// entry point. Bounded by the stream length.
fn scan_last_user_edit(stream: &[u8]) -> Option<usize> {
    let mut last = None;
    let mut off = 0usize;
    let mut steps = 0usize;
    while off + 8 <= stream.len() && steps < MAX_RECORDS {
        let Some(h) = read_header(stream, off) else {
            break;
        };
        let next = h.data_end;
        if next <= off {
            break;
        }
        if !h.is_container() && h.rec_type == RT_USER_EDIT_ATOM {
            last = Some(off);
        }
        off = next;
        steps += 1;
    }
    last
}

/// Parse a `PersistDirectoryAtom`'s data into `(persistId, offset)` pairs
/// (MS-PPT §2.3.4 — `rgPersistDirEntry`). The body is a sequence of
/// `PersistDirectoryEntry`s, each a `u32` bit-field (`persistId` in the low 20
/// bits, `cPersist` count in the high 12) followed by `cPersist` little-endian
/// `u32` offsets, which apply to consecutive ids `persistId, persistId+1, …`.
/// Bounded by the data length.
fn parse_persist_directory(data: &[u8]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut steps = 0usize;
    while i + 4 <= data.len() && steps < MAX_RECORDS {
        let field = u32_at(data, i).unwrap_or(0);
        i += 4;
        let persist_id = field & 0x000F_FFFF; // low 20 bits
        let count = (field >> 20) & 0x0000_0FFF; // high 12 bits
        if count == 0 {
            // A zero count is malformed; without progress on offsets we would
            // spin reading the same field — advance was already +4, continue.
            steps += 1;
            continue;
        }
        for k in 0..count {
            let Some(offset) = u32_at(data, i) else {
                return out; // truncated entry list ⇒ stop with what we have
            };
            i += 4;
            out.push((persist_id.wrapping_add(k), offset));
        }
        steps += 1;
    }
    out
}

/// Read the `offsetToCurrentEdit` from a `Current User` stream's
/// `CurrentUserAtom` (MS-PPT §2.3.2). The atom starts at offset 0: `size`(4)
/// `headerToken`(4) `offsetToCurrentEdit`(4) … Returns `None` if the stream is
/// too short or the header token is not one of the documented values.
fn current_edit_offset(current_user: &[u8]) -> Option<usize> {
    if current_user.len() < 12 {
        return None;
    }
    // Real files wrap CurrentUserAtom in a record header; older fixtures and a
    // few producers expose the bare atom body.
    let record_wrapped = read_u16(current_user, 2) == Some(0x0FF6);
    let (token_offset, edit_offset) = if record_wrapped { (12, 16) } else { (4, 8) };
    // headerToken: 0xE391C05F (not encrypted) or 0xF3D1C4DF (encrypted).
    let token = u32_at(current_user, token_offset)?;
    if token != 0xE391_C05F && token != 0xF3D1_C4DF {
        return None;
    }
    Some(u32_at(current_user, edit_offset)? as usize)
}

// ──────────────────────────────── slide build ────────────────────────────────

/// The placeholder kind of a `TextHeaderAtom` (MS-PPT §2.13.31 — `TextTypeEnum`).
/// Only the distinctions we map to a [`PlaceholderRole`] matter; everything else
/// is treated as body text.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TextType {
    Title,
    Body,
    Notes,
    Other,
}

impl TextType {
    fn from_code(code: u32) -> TextType {
        match code {
            0 => TextType::Title, // Title
            1 => TextType::Body,  // Body
            2 => TextType::Notes, // Notes
            6 => TextType::Title, // CenterTitle
            5 => TextType::Body,  // CenterBody
            7 => TextType::Body,  // HalfBody
            8 => TextType::Body,  // QuarterBody
            _ => TextType::Other, // Other / number / date / footer / header
        }
    }
}

/// One block of text recovered from a `OfficeArtClientTextbox`: its placeholder
/// kind plus the decoded paragraphs (each a run of [`Inline`]s, already split on
/// `\r`).
#[derive(Debug, Default)]
struct TextRun {
    kind: Option<TextType>,
    paragraphs: Vec<ModelPara>,
    frame: Option<Rect>,
    is_placeholder: bool,
}

/// A decoded paragraph: its inline content and resolved paragraph alignment.
#[derive(Debug, Default)]
struct ModelPara {
    runs: Vec<Inline>,
    align: Align,
}

fn master_for_slide(
    stream: &[u8],
    slide: &RecHeader,
    masters: &[PersistRef],
    persist: &PersistDirectory,
) -> Option<RecHeader> {
    let master_id = find_child(stream, slide.data_start, slide.data_end, RT_SLIDE_ATOM)
        .and_then(|atom| u32_at(atom.data(stream)?, 8))
        .filter(|id| *id != 0);
    let reference = master_id
        .and_then(|id| masters.iter().find(|master| master.persist_id == id))
        .or_else(|| masters.first())?;
    let master = read_header(stream, persist.offset_of(reference.persist_id)?)?;
    (master.rec_type == RT_MAIN_MASTER).then_some(master)
}

fn inherited_master_content(
    stream: &[u8],
    master: Option<RecHeader>,
    pictures: &[Vec<u8>],
    resources: &mut BTreeMap<u64, crate::model::ImageResource>,
    scheme: Option<&ColorScheme>,
) -> (Vec<Block>, Vec<Placeholder>) {
    let Some(master) = master else {
        return (Vec::new(), Vec::new());
    };
    let mut shapes = slide_table_blocks(stream, &master, scheme);
    shapes.extend(slide_shape_blocks(stream, &master, scheme));
    shapes.extend(slide_picture_blocks(stream, &master, pictures, resources));
    let mut placeholders = Vec::new();
    collect_drawing_text(stream, &master, scheme, &mut |tr| {
        if tr.is_placeholder {
            return;
        }
        let blocks = paras_to_blocks(&tr.paragraphs);
        if !blocks.is_empty() {
            placeholders.push(Placeholder {
                role: role_of(tr.kind),
                block: textbox_block(blocks, tr.frame),
            });
        }
    });
    (shapes, placeholders)
}

/// Walk the resolved persist directory and build the model slides. Each slide's
/// persist id (from the document's `SlideListWithText`) resolves to a
/// `SlideContainer`; notes ids resolve to `NotesContainer`s and attach to the
/// owning slide.
fn build_slides(
    stream: &[u8],
    persist: &PersistDirectory,
    pictures: &[Vec<u8>],
    resources: &mut BTreeMap<u64, crate::model::ImageResource>,
) -> Vec<Slide> {
    // Locate the DocumentContainer via the newest edit's docPersistIdRef.
    let Some(doc) = locate_document(stream, persist) else {
        return Vec::new();
    };
    let geometry = document_slide_geometry(stream, doc).unwrap_or_else(slide_geometry);
    // The document's colour scheme resolves scheme-indexed COLORREFs (default
    // fill/text/accent colours) anywhere below.
    let scheme = read_color_scheme(stream, doc);

    // Slide + notes persist ids in document order, from SlideListWithText.
    let SlideListing {
        slides,
        masters,
        notes,
    } = read_slide_listing(stream, doc);

    // Map "slide persist id" → decoded notes paragraphs (resolved from the notes
    // containers, keyed by the slide id each note references).
    let mut notes_by_slide: BTreeMap<u32, Vec<ModelPara>> = BTreeMap::new();
    for note in &notes {
        let Some(off) = persist.offset_of(note.persist_id) else {
            continue;
        };
        let Some(h) = read_header(stream, off) else {
            continue;
        };
        if h.rec_type != RT_NOTES {
            continue;
        }
        let owner = note
            .slide_id
            .or_else(|| notes_owner_slide(stream, &h))
            .unwrap_or(0);
        let mut paras = Vec::new();
        collect_drawing_text(stream, &h, scheme.as_ref(), &mut |tr| {
            for p in tr.paragraphs {
                if !p.runs.is_empty() {
                    paras.push(p);
                }
            }
        });
        if !paras.is_empty() {
            notes_by_slide.entry(owner).or_default().extend(paras);
        }
    }

    let mut out = Vec::new();
    for sp in &slides {
        let Some(off) = persist.offset_of(sp.persist_id) else {
            continue;
        };
        let Some(h) = read_header(stream, off) else {
            continue;
        };
        if h.rec_type != RT_SLIDE {
            continue;
        }
        let master = master_for_slide(stream, &h, &masters, persist);
        let (mut shapes, inherited) =
            inherited_master_content(stream, master, pictures, resources, scheme.as_ref());
        shapes.extend(slide_table_blocks(stream, &h, scheme.as_ref()));
        shapes.extend(slide_shape_blocks(stream, &h, scheme.as_ref()));
        shapes.extend(slide_picture_blocks(stream, &h, pictures, resources));
        let mut placeholders: Vec<Placeholder> = Vec::new();
        let mut title_first: Vec<Placeholder> = Vec::new();

        collect_drawing_text(stream, &h, scheme.as_ref(), &mut |tr| {
            let role = role_of(tr.kind);
            let blocks = paras_to_blocks(&tr.paragraphs);
            if blocks.is_empty() {
                return;
            }
            let ph = Placeholder {
                role: role.clone(),
                block: textbox_block(blocks, tr.frame),
            };
            if role == PlaceholderRole::Title {
                title_first.push(ph);
            } else {
                placeholders.push(ph);
            }
        });

        // Master objects sit behind the slide's own title/body content.
        let mut all = inherited;
        all.append(&mut title_first);
        all.append(&mut placeholders);

        // Notes for this slide (matched by the slide's own persist id).
        let notes_blocks = notes_by_slide
            .get(&sp.slide_number_id)
            .or_else(|| notes_by_slide.get(&sp.persist_id))
            .map(|ps| paras_to_blocks(ps));

        // Emit a slide even if it carries no text placeholders but has notes, so
        // a notes-only slide still appears; skip a truly empty slide.
        if all.is_empty()
            && shapes.is_empty()
            && notes_blocks.as_ref().map(|b| b.is_empty()).unwrap_or(true)
        {
            continue;
        }

        out.push(Slide {
            geometry: geometry.clone(),
            shapes,
            placeholders: all,
            notes: notes_blocks.filter(|b| !b.is_empty()),
            ..Slide::default()
        });
    }
    out
}

/// Resolve and return the `DocumentContainer`'s header. Tries the persist map
/// first (newest edit's `docPersistIdRef`); falls back to scanning the stream
/// for a top-level `RT_DOCUMENT` record.
fn locate_document(stream: &[u8], persist: &PersistDirectory) -> Option<RecHeader> {
    if let Some(id) = persist.doc_persist_id {
        if let Some(off) = persist.offset_of(id) {
            if let Some(h) = read_header(stream, off) {
                if h.rec_type == RT_DOCUMENT {
                    return Some(h);
                }
            }
        }
    }
    // Fallback: any persist offset that lands on a DocumentContainer.
    for &off in persist.offsets.values() {
        if let Some(h) = read_header(stream, off) {
            if h.rec_type == RT_DOCUMENT {
                return Some(h);
            }
        }
    }
    // Last resort: scan the whole stream for a DocumentContainer record.
    scan_for_record(stream, RT_DOCUMENT)
}

fn document_slide_geometry(stream: &[u8], doc: RecHeader) -> Option<PageGeometry> {
    let atom = find_child(stream, doc.data_start, doc.data_end, RT_DOCUMENT_ATOM)?;
    let data = atom.data(stream)?;
    let x = u32_at(data, 0)?;
    let y = u32_at(data, 4)?;
    if !(0x240..=0x7E00).contains(&x) || !(0x240..=0x7E00).contains(&y) {
        return None;
    }
    Some(PageGeometry {
        width: x as f64 / 8.0,
        height: y as f64 / 8.0,
        column_count: 1,
        ..PageGeometry::default()
    })
}

/// Scan the whole stream for the first record of `rec_type` at a record
/// boundary. Bounded; used only as a recovery path.
fn scan_for_record(stream: &[u8], rec_type: u16) -> Option<RecHeader> {
    let mut off = 0usize;
    let mut steps = 0usize;
    while off + 8 <= stream.len() && steps < MAX_RECORDS {
        let Some(h) = read_header(stream, off) else {
            break;
        };
        if h.rec_type == rec_type {
            return Some(h);
        }
        let next = h.data_end;
        if next <= off {
            break;
        }
        off = next;
        steps += 1;
    }
    None
}

/// A slide/notes persist reference recovered from `SlideListWithText`.
#[derive(Debug, Clone, Copy)]
struct PersistRef {
    persist_id: u32,
    /// For a `SlidePersistAtom`, the slide's own `slideId`. For a notes ref this
    /// is unused.
    slide_number_id: u32,
    /// For a notes ref, the `slideId` the notes belong to (from `NotesAtom`).
    slide_id: Option<u32>,
}

/// The document's slide and notes listings (persist references), in order.
#[derive(Debug, Default)]
struct SlideListing {
    slides: Vec<PersistRef>,
    masters: Vec<PersistRef>,
    notes: Vec<PersistRef>,
}

/// Read the `DocumentContainer`'s `SlideListWithText` children into slide and
/// notes persist references. The document holds up to three `SlideListWithText`
/// containers distinguished by `recInstance` (0 = slides, 1 = master, 2 =
/// notes); we read the slide list (instance 0) for slides and the notes list
/// (instance 2) for notes, plus any `NotesPersistAtom`s found.
fn read_slide_listing(stream: &[u8], doc: RecHeader) -> SlideListing {
    let mut listing = SlideListing::default();
    for_each_child(stream, doc.data_start, doc.data_end, |h| {
        if h.rec_type != RT_SLIDE_LIST_WITH_TEXT {
            return;
        }
        for_each_child(stream, h.data_start, h.data_end, |c| {
            if c.rec_type == RT_SLIDE_PERSIST_ATOM {
                if let Some(r) = read_slide_persist_atom(stream, *c) {
                    match h.rec_instance {
                        0 => listing.slides.push(r),
                        1 => listing.masters.push(r),
                        2 => listing.notes.push(r),
                        _ => {}
                    }
                }
            }
        });
    });
    listing
}

/// Parse a `SlidePersistAtom` (MS-PPT §2.5.4): `persistIdRef`(4) flags(4)
/// `cTexts`(4) `slideId`(4) `reserved`(4). For a notes-list entry the same
/// record shape is used by `NotesPersistAtom`; both expose a `persistIdRef`.
fn read_slide_persist_atom(stream: &[u8], h: RecHeader) -> Option<PersistRef> {
    let d = h.data(stream)?;
    if d.len() < 4 {
        return None;
    }
    let persist_id = u32_at(d, 0)?;
    let slide_number_id = u32_at(d, 12).unwrap_or(0);
    Some(PersistRef {
        persist_id,
        slide_number_id,
        slide_id: None,
    })
}

/// Read the `slideId` a `NotesContainer` belongs to, from its `NotesAtom`
/// (MS-PPT §2.5.6 — first field `slideIdRef`(4)).
fn notes_owner_slide(stream: &[u8], notes: &RecHeader) -> Option<u32> {
    let atom = find_child(stream, notes.data_start, notes.data_end, RT_NOTES_ATOM)?;
    let d = atom.data(stream)?;
    u32_at(d, 0)
}

// ──────────────────────────── drawing / text walk ────────────────────────────

/// Walk a slide/notes container's drawing for client-textbox text, invoking `f`
/// once per recovered [`TextRun`]. The path is `…Container → PPDrawing →
/// OfficeArtDgContainer → (spgr/sp)* → OfficeArtClientTextbox → text atoms`. The
/// walk recurses through escher group containers with a depth bound.
fn collect_drawing_text<F: FnMut(TextRun)>(
    stream: &[u8],
    container: &RecHeader,
    scheme: Option<&ColorScheme>,
    f: &mut F,
) {
    // Find the PPDrawing inside the slide/notes container.
    let Some(ppd) = find_child(
        stream,
        container.data_start,
        container.data_end,
        RT_PPDRAWING,
    ) else {
        return;
    };
    // PPDrawing wraps an OfficeArtDgContainer.
    let Some(dg) = find_child(stream, ppd.data_start, ppd.data_end, RT_DG_CONTAINER) else {
        return;
    };
    walk_escher(stream, dg.data_start, dg.data_end, 0, scheme, f);
}

fn child_anchor_frame(anchor: escher::ChildAnchor) -> Rect {
    Rect::new(
        anchor.x as f64 / 8.0,
        anchor.y as f64 / 8.0,
        (anchor.right - anchor.x).max(0) as f64 / 8.0,
        (anchor.bottom - anchor.y).max(0) as f64 / 8.0,
    )
}

fn slide_picture_blocks(
    stream: &[u8],
    container: &RecHeader,
    pictures: &[Vec<u8>],
    resources: &mut BTreeMap<u64, crate::model::ImageResource>,
) -> Vec<Block> {
    let Some(ppd) = find_child(
        stream,
        container.data_start,
        container.data_end,
        RT_PPDRAWING,
    ) else {
        return Vec::new();
    };
    let Some(dg) = find_child(stream, ppd.data_start, ppd.data_end, RT_DG_CONTAINER) else {
        return Vec::new();
    };
    let Some(data) = dg.data(stream) else {
        return Vec::new();
    };
    escher::picture_references(data)
        .into_iter()
        .filter_map(|reference| {
            let bytes = pictures.get(reference.picture_id.checked_sub(1)? as usize)?;
            let resource = super::office_import::intern_media_bytes(bytes, resources)?;
            let frame = child_anchor_frame(reference.anchor);
            (frame.w > 0.0 && frame.h > 0.0).then(|| Block {
                frame: Some(frame),
                kind: BlockKind::Image(ImageRef {
                    resource,
                    size_pt: Some((frame.w, frame.h)),
                    ..ImageRef::default()
                }),
                ..Block::default()
            })
        })
        .collect()
}

fn slide_shape_blocks(
    stream: &[u8],
    container: &RecHeader,
    scheme: Option<&ColorScheme>,
) -> Vec<Block> {
    let Some(ppd) = find_child(
        stream,
        container.data_start,
        container.data_end,
        RT_PPDRAWING,
    ) else {
        return Vec::new();
    };
    let Some(dg) = find_child(stream, ppd.data_start, ppd.data_end, RT_DG_CONTAINER) else {
        return Vec::new();
    };
    // The cell rectangles of detected table groups belong to the native
    // `Table` block, not to the free-floating shape list: filter them out of
    // the flattened escher walk by their (deterministic) anchors.
    let cell_anchors = table_cell_anchors(stream, &dg);
    let Some(data) = dg.data(stream) else {
        return Vec::new();
    };
    escher::shape_references(data)
        .into_iter()
        .filter(|reference| !cell_anchors.contains(&reference.anchor))
        .filter_map(|reference| {
            let frame = child_anchor_frame(reference.anchor);
            if frame.w < 0.0 || frame.h < 0.0 || (frame.w == 0.0 && frame.h == 0.0) {
                return None;
            }
            let segments = match reference.shape_type {
                3 => ellipse_segments(frame.w, frame.h),
                20 => vec![PathSeg::Move(0.0, 0.0), PathSeg::Line(frame.w, frame.h)],
                _ => rectangle_segments(frame.w, frame.h),
            };
            let fill = reference.fill.and_then(|c| colorref_to_rgb(c, scheme));
            let stroke = if reference.has_text {
                None
            } else {
                reference.stroke.and_then(|c| colorref_to_rgb(c, scheme))
            };
            if fill.is_none() && stroke.is_none() {
                return None;
            }
            Some(Block {
                frame: Some(frame),
                kind: BlockKind::Shape(Shape {
                    segments,
                    fill,
                    stroke,
                    stroke_width: reference
                        .stroke_width_emu
                        .map(|width| width as f64 / 12700.0)
                        .unwrap_or(1.0),
                    ..Shape::default()
                }),
                ..Block::default()
            })
        })
        .collect()
}

/// Iterate the simple `(propertyId, value)` pairs of an OfficeArtFOPT data
/// slice (6 bytes each: opid `u16`, value `u32`; the opid's low 14 bits are the
/// property id). Complex-property payloads, when any, are ignored.
fn fopt_properties(data: &[u8]) -> impl Iterator<Item = (u16, u32)> + '_ {
    data.chunks_exact(6).map(|p| {
        (
            u16::from_le_bytes([p[0], p[1]]) & 0x3FFF,
            u32::from_le_bytes([p[2], p[3], p[4], p[5]]),
        )
    })
}

// ───────────────────── binary tables (group-of-cells) ────────────────────────
//
// MS-PPT has **no table record**: a PowerPoint 2002/2003 table is an
// `OfficeArtSpgrContainer` whose first `OfficeArtSpContainer` is the group
// header and whose remaining SpContainers are the cells — rectangles carrying
// their own fill/line FOPT properties, a `ChildAnchor`, and an
// `OfficeArtClientTextbox` with the cell text. The row/column structure is
// recoverable only from the cell geometry: the cells tile a rectangular grid
// with shared edges. We reconstruct that grid into a native [`Table`] when —
// and only when — the tiling is strict:
//
// * at least [`MIN_TABLE_CELLS`] anchored cell shapes (the group's own header
//   shape is never counted);
// * every cell spans exactly one column band and one row band (merged or
//   over-wide cells abort the detection);
// * the bands are completely covered, with no overlap — one cell per slot.
//
// Anything looser keeps the historical fallback (positioned shapes + text
// placeholders), so a merely decorative group can never be misread as a table.

/// Two candidate edge coordinates closer than this (in master units, i.e.
/// 1/576 inch) snap to the same grid line. PowerPoint writes table cells with
/// exactly shared edges; 16 units = 2pt of slack.
const TABLE_EDGE_TOL: i32 = 16;

/// Below this cell count a tiling group is too ambiguous to call a table.
const MIN_TABLE_CELLS: usize = 4;

/// The geometry and paint of one candidate table-cell shape inside a group.
#[derive(Debug, Clone, Copy)]
struct GroupCell {
    /// The cell's `OfficeArtSpContainer` header (for text decoding).
    sp: RecHeader,
    anchor: escher::ChildAnchor,
    fill: Option<u32>,
    stroke: Option<u32>,
    stroke_width_emu: Option<u32>,
    anchor_text: Option<u32>,
}

/// Collect the anchored child shapes of a group container, skipping the
/// group's own header shape (the first SpContainer, by MS-ODRAW construction).
/// Bounded by the record walker; children without an anchor are not cells.
fn collect_group_cells(stream: &[u8], spgr: &RecHeader) -> Vec<GroupCell> {
    let mut cells = Vec::new();
    let mut header_skipped = false;
    for_each_child(stream, spgr.data_start, spgr.data_end, |h| {
        if h.rec_type != RT_SP_CONTAINER {
            return;
        }
        if !header_skipped {
            header_skipped = true;
            return;
        }
        let Some(anchor) = h.data(stream).and_then(escher::slide_anchor) else {
            return;
        };
        let mut cell = GroupCell {
            sp: *h,
            anchor,
            fill: None,
            stroke: None,
            stroke_width_emu: None,
            anchor_text: None,
        };
        for_each_child(stream, h.data_start, h.data_end, |r| {
            if r.rec_type != RT_FOPT {
                return;
            }
            let Some(d) = r.data(stream) else {
                return;
            };
            for (id, value) in fopt_properties(d) {
                match id {
                    0x0181 => cell.fill = Some(value),             // fillColor
                    0x01C0 => cell.stroke = Some(value),           // lineColor
                    0x01CB => cell.stroke_width_emu = Some(value), // lineWidth (EMU)
                    0x0087 => cell.anchor_text = Some(value),      // anchorText (v-align)
                    _ => {}
                }
            }
        });
        cells.push(cell);
    });
    cells
}

/// A recovered grid: column/row edge positions (master units) plus each cell's
/// `(row, col)` slot, in the cells' original order.
struct TableGrid {
    col_edges: Vec<i32>,
    row_edges: Vec<i32>,
    placement: Vec<(usize, usize)>,
}

/// Cluster sorted candidate coordinates into grid edges, snapping values
/// within [`TABLE_EDGE_TOL`] of the running edge.
fn cluster_edges(mut values: Vec<i32>) -> Vec<i32> {
    values.sort_unstable();
    let mut edges: Vec<i32> = Vec::new();
    for v in values {
        match edges.last() {
            Some(&e) if v - e <= TABLE_EDGE_TOL => {}
            _ => edges.push(v),
        }
    }
    edges
}

/// The index of the edge `v` snaps to, if any.
fn edge_index(edges: &[i32], v: i32) -> Option<usize> {
    edges.iter().position(|&e| (v - e).abs() <= TABLE_EDGE_TOL)
}

/// Try to read `cells` as a strict rectangular grid (see the section comment
/// above). `None` — with no side effects — when the geometry is not a table.
fn grid_layout(cells: &[GroupCell]) -> Option<TableGrid> {
    if cells.len() < MIN_TABLE_CELLS {
        return None;
    }
    let mut xs = Vec::with_capacity(cells.len() * 2);
    let mut ys = Vec::with_capacity(cells.len() * 2);
    for c in cells {
        let a = &c.anchor;
        if a.right <= a.x || a.bottom <= a.y {
            return None;
        }
        xs.push(a.x);
        xs.push(a.right);
        ys.push(a.y);
        ys.push(a.bottom);
    }
    let col_edges = cluster_edges(xs);
    let row_edges = cluster_edges(ys);
    let cols = col_edges.len().checked_sub(1)?;
    let rows = row_edges.len().checked_sub(1)?;
    if cols == 0 || rows == 0 || rows.checked_mul(cols)? != cells.len() {
        return None;
    }
    let mut placement = Vec::with_capacity(cells.len());
    let mut seen = vec![false; cells.len()];
    for c in cells {
        let c0 = edge_index(&col_edges, c.anchor.x)?;
        let c1 = edge_index(&col_edges, c.anchor.right)?;
        let r0 = edge_index(&row_edges, c.anchor.y)?;
        let r1 = edge_index(&row_edges, c.anchor.bottom)?;
        // Span-1 cells only: a merged/over-wide cell breaks the strict grid.
        if c1 != c0 + 1 || r1 != r0 + 1 {
            return None;
        }
        let slot = r0 * cols + c0;
        if seen[slot] {
            return None; // two cells claim one slot ⇒ overlap, not a table
        }
        seen[slot] = true;
        placement.push((r0, c0));
    }
    Some(TableGrid {
        col_edges,
        row_edges,
        placement,
    })
}

/// Whether `spgr` is a table group (strict grid of anchored cell shapes).
fn is_table_group(stream: &[u8], spgr: &RecHeader) -> bool {
    grid_layout(&collect_group_cells(stream, spgr)).is_some()
}

/// Build the native [`Table`] block for a detected table group: column widths,
/// row heights and frame from the grid edges (master units → points), cell
/// text (with run styling) from each cell's client textbox, cell shading from
/// the cell fill, per-cell borders from the cell line colour/width, and the
/// vertical anchor from the cell's `anchorText` property.
fn build_table_block(
    stream: &[u8],
    spgr: &RecHeader,
    scheme: Option<&ColorScheme>,
) -> Option<Block> {
    let cells = collect_group_cells(stream, spgr);
    let grid = grid_layout(&cells)?;
    let cols = grid.col_edges.len().checked_sub(1)?;
    let rows_n = grid.row_edges.len().checked_sub(1)?;

    let col_widths: Vec<f64> = grid
        .col_edges
        .windows(2)
        .map(|w| (w[1] - w[0]) as f64 / 8.0)
        .collect();
    let mut rows: Vec<Row> = (0..rows_n)
        .map(|r| Row {
            cells: vec![Cell::default(); cols],
            height: Some((grid.row_edges[r + 1] - grid.row_edges[r]) as f64 / 8.0),
            is_header: false,
        })
        .collect();

    for (cell, &(r, c)) in cells.iter().zip(&grid.placement) {
        let blocks = find_child(
            stream,
            cell.sp.data_start,
            cell.sp.data_end,
            RT_CLIENT_TEXTBOX,
        )
        .and_then(|tb| decode_client_textbox(stream, &tb, scheme))
        .map(|tr| paras_to_blocks(&tr.paragraphs))
        .unwrap_or_default();
        let shading = cell.fill.and_then(|f| colorref_to_rgb(f, scheme));
        let border = cell
            .stroke
            .and_then(|s| colorref_to_rgb(s, scheme))
            .map(|color| ParaBorder {
                width_pt: cell
                    .stroke_width_emu
                    .map(|w| w as f64 / 12700.0)
                    .unwrap_or(1.0),
                style: "solid".to_string(),
                color,
            });
        let borders = match border {
            Some(b) => [Some(b.clone()), Some(b.clone()), Some(b.clone()), Some(b)],
            None => [None, None, None, None],
        };
        // anchorText (MS-ODRAW): 0..=2 = top/middle/bottom, 3..=5 the same
        // with horizontal centring — the vertical third is `value % 3`.
        let vertical_align = cell.anchor_text.map(|v| match v % 3 {
            1 => CellVAlign::Middle,
            2 => CellVAlign::Bottom,
            _ => CellVAlign::Top,
        });
        rows[r].cells[c] = Cell {
            blocks,
            shading,
            vertical_align,
            borders,
            ..Cell::default()
        };
    }

    let min_x = *grid.col_edges.first()?;
    let min_y = *grid.row_edges.first()?;
    let frame = Rect::new(
        min_x as f64 / 8.0,
        min_y as f64 / 8.0,
        (*grid.col_edges.last()? - min_x) as f64 / 8.0,
        (*grid.row_edges.last()? - min_y) as f64 / 8.0,
    );
    Some(Block {
        frame: Some(frame),
        kind: BlockKind::Table(Table {
            rows,
            col_widths,
            border: BorderStyle::default(),
        }),
        ..Block::default()
    })
}

/// Collect every table group in a slide/master drawing as native [`Table`]
/// blocks. Groups that fail the strict detection are descended into (a nested
/// group may still be a table).
fn slide_table_blocks(
    stream: &[u8],
    container: &RecHeader,
    scheme: Option<&ColorScheme>,
) -> Vec<Block> {
    let Some(ppd) = find_child(
        stream,
        container.data_start,
        container.data_end,
        RT_PPDRAWING,
    ) else {
        return Vec::new();
    };
    let Some(dg) = find_child(stream, ppd.data_start, ppd.data_end, RT_DG_CONTAINER) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_table_blocks(stream, dg.data_start, dg.data_end, 0, scheme, &mut out);
    out
}

fn collect_table_blocks(
    stream: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    scheme: Option<&ColorScheme>,
    out: &mut Vec<Block>,
) {
    if depth > 64 {
        return;
    }
    for_each_child(stream, start, end, |h| match h.rec_type {
        RT_SPGR_CONTAINER => {
            if let Some(block) = build_table_block(stream, h, scheme) {
                out.push(block);
            } else {
                collect_table_blocks(stream, h.data_start, h.data_end, depth + 1, scheme, out);
            }
        }
        RT_DG_CONTAINER => {
            collect_table_blocks(stream, h.data_start, h.data_end, depth + 1, scheme, out);
        }
        _ => {}
    });
}

/// The anchors of every cell of every detected table group in the drawing —
/// used to keep cell rectangles out of the free-floating shape list.
fn table_cell_anchors(stream: &[u8], dg: &RecHeader) -> Vec<escher::ChildAnchor> {
    let mut out = Vec::new();
    collect_cell_anchors(stream, dg.data_start, dg.data_end, 0, &mut out);
    out
}

fn collect_cell_anchors(
    stream: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    out: &mut Vec<escher::ChildAnchor>,
) {
    if depth > 64 {
        return;
    }
    for_each_child(stream, start, end, |h| match h.rec_type {
        RT_SPGR_CONTAINER => {
            let cells = collect_group_cells(stream, h);
            if grid_layout(&cells).is_some() {
                out.extend(cells.iter().map(|c| c.anchor));
            } else {
                collect_cell_anchors(stream, h.data_start, h.data_end, depth + 1, out);
            }
        }
        RT_DG_CONTAINER => {
            collect_cell_anchors(stream, h.data_start, h.data_end, depth + 1, out);
        }
        _ => {}
    });
}

fn rectangle_segments(w: f64, h: f64) -> Vec<PathSeg> {
    vec![
        PathSeg::Move(0.0, 0.0),
        PathSeg::Line(w, 0.0),
        PathSeg::Line(w, h),
        PathSeg::Line(0.0, h),
        PathSeg::Close,
    ]
}

fn ellipse_segments(w: f64, h: f64) -> Vec<PathSeg> {
    let (cx, cy) = (w / 2.0, h / 2.0);
    let (rx, ry) = (w / 2.0, h / 2.0);
    const K: f64 = 0.552_284_749_830_793_4;
    let (ox, oy) = (rx * K, ry * K);
    vec![
        PathSeg::Move(cx + rx, cy),
        PathSeg::Cubic(cx + rx, cy + oy, cx + ox, cy + ry, cx, cy + ry),
        PathSeg::Cubic(cx - ox, cy + ry, cx - rx, cy + oy, cx - rx, cy),
        PathSeg::Cubic(cx - rx, cy - oy, cx - ox, cy - ry, cx, cy - ry),
        PathSeg::Cubic(cx + ox, cy - ry, cx + rx, cy - oy, cx + rx, cy),
        PathSeg::Close,
    ]
}

/// Recursively walk an escher container range, descending into shape-group
/// (`SpgrContainer`) and shape (`SpContainer`) containers, and decoding any
/// `OfficeArtClientTextbox` into a [`TextRun`]. `depth` is bounded to stop a
/// pathological nesting.
fn shape_is_placeholder(stream: &[u8], shape: &RecHeader) -> bool {
    let mut placeholder = false;
    for_each_child(stream, shape.data_start, shape.data_end, |record| {
        if record.rec_type != RT_FOPT {
            return;
        }
        let Some(data) = record.data(stream) else {
            return;
        };
        for property in data.chunks_exact(6).take(record.rec_instance as usize) {
            let id = u16::from_le_bytes([property[0], property[1]]) & 0x3FFF;
            let value = u32::from_le_bytes([property[2], property[3], property[4], property[5]]);
            if id == 0x0301 || (id == 0x0201 && value & 0x2 != 0) {
                placeholder = true;
            }
        }
    });
    placeholder
}

fn walk_escher<F: FnMut(TextRun)>(
    stream: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    scheme: Option<&ColorScheme>,
    f: &mut F,
) {
    if depth > 64 {
        return;
    }
    for_each_child(stream, start, end, |h| match h.rec_type {
        RT_SPGR_CONTAINER => {
            // A detected table group is imported as a native `Table` block by
            // `slide_table_blocks`; its cell textboxes must not also leak into
            // the slide's placeholders.
            if !is_table_group(stream, h) {
                walk_escher(stream, h.data_start, h.data_end, depth + 1, scheme, f);
            }
        }
        RT_DG_CONTAINER => {
            walk_escher(stream, h.data_start, h.data_end, depth + 1, scheme, f);
        }
        RT_SP_CONTAINER => {
            // A shape carries at most one client-textbox as a direct child; decode
            // it. We do NOT recurse into the sp container — a shape does not nest
            // further shapes, and recursing would re-find and double-count the same
            // client-textbox.
            if let Some(tb) = find_child(stream, h.data_start, h.data_end, RT_CLIENT_TEXTBOX) {
                if let Some(mut tr) = decode_client_textbox(stream, &tb, scheme) {
                    tr.frame = h
                        .data(stream)
                        .and_then(escher::slide_anchor)
                        .map(child_anchor_frame);
                    tr.is_placeholder = shape_is_placeholder(stream, h);
                    f(tr);
                }
            }
        }
        RT_CLIENT_TEXTBOX => {
            if let Some(tr) = decode_client_textbox(stream, h, scheme) {
                f(tr);
            }
        }
        _ => {}
    });
}

/// Decode one `OfficeArtClientTextbox`'s text records into a [`TextRun`]: its
/// `TextHeaderAtom` (placeholder kind), the `TextCharsAtom`/`TextBytesAtom`
/// payload, and an optional `StyleTextPropAtom` for per-run formatting. Returns
/// `None` if it holds no text atom.
fn decode_client_textbox(
    stream: &[u8],
    tb: &RecHeader,
    scheme: Option<&ColorScheme>,
) -> Option<TextRun> {
    let mut kind: Option<TextType> = None;
    let mut raw_text: Option<String> = None;
    let mut style_data: Option<Vec<u8>> = None;

    for_each_child(stream, tb.data_start, tb.data_end, |h| match h.rec_type {
        RT_TEXT_HEADER_ATOM => {
            if let Some(d) = h.data(stream) {
                let code = u32_at(d, 0).unwrap_or(99);
                kind = Some(TextType::from_code(code));
            }
        }
        RT_TEXT_CHARS_ATOM => {
            if raw_text.is_none() {
                if let Some(d) = h.data(stream) {
                    raw_text = Some(decode_utf16le(d));
                }
            }
        }
        RT_TEXT_BYTES_ATOM => {
            if raw_text.is_none() {
                if let Some(d) = h.data(stream) {
                    raw_text = Some(decode_cp1252(d));
                }
            }
        }
        RT_STYLE_TEXT_PROP_ATOM => {
            if style_data.is_none() {
                if let Some(d) = h.data(stream) {
                    style_data = Some(d.to_vec());
                }
            }
        }
        _ => {}
    });

    let text = raw_text?;
    if text.is_empty() {
        return Some(TextRun {
            kind,
            paragraphs: Vec::new(),
            ..TextRun::default()
        });
    }
    let paragraphs = build_paragraphs(&text, style_data.as_deref(), scheme);
    Some(TextRun {
        kind,
        paragraphs,
        ..TextRun::default()
    })
}

// ─────────────────────────── text → paragraphs/runs ──────────────────────────

/// Split a text-atom string into model paragraphs and apply (best-effort)
/// `StyleTextPropAtom` formatting. Paragraph breaks are `\r` (0x0D); a
/// vertical-tab (0x0B) becomes a soft line break within the paragraph. Runs are
/// styled from the style atom's character-run table when present.
fn build_paragraphs(
    text: &str,
    style: Option<&[u8]>,
    scheme: Option<&ColorScheme>,
) -> Vec<ModelPara> {
    // Character-run styling: a flat list of `(run_char_count, CharStyle)` and a
    // flat list of `(para_char_count, Align)`, both covering the text in order.
    let parsed = style.map(|d| parse_style_text_prop(d, char_count(text), scheme));

    let mut paras: Vec<ModelPara> = Vec::new();
    let mut cur_runs: Vec<Inline> = Vec::new();
    let mut cur = String::new();
    // Running character index (in chars, matching the style table units).
    let mut char_idx = 0usize;
    let mut cur_style = style_at(&parsed, char_idx);

    // Flush the accumulated text span into a styled run.
    let push_span = |runs: &mut Vec<Inline>, buf: &mut String, st: &CharStyle| {
        if !buf.is_empty() {
            runs.push(Inline::Run(InlineRun {
                text: std::mem::take(buf),
                style: st.clone(),
                source_index: None,
                width_pt: None,
            }));
        }
    };

    for ch in text.chars() {
        match ch {
            '\r' => {
                // End of paragraph.
                push_span(&mut cur_runs, &mut cur, &cur_style);
                let align = para_align_at(&parsed, char_idx);
                paras.push(ModelPara {
                    runs: std::mem::take(&mut cur_runs),
                    align,
                });
            }
            '\u{000B}' => {
                // Vertical tab ⇒ soft line break.
                push_span(&mut cur_runs, &mut cur, &cur_style);
                cur_runs.push(Inline::LineBreak);
            }
            '\n' => {} // PPT uses \r; ignore stray \n
            _ => {
                // Style may change at this character boundary; flush first.
                let st = style_at(&parsed, char_idx);
                if st != cur_style {
                    push_span(&mut cur_runs, &mut cur, &cur_style);
                    cur_style = st;
                }
                cur.push(ch);
            }
        }
        char_idx += 1;
    }
    // Trailing paragraph (text not terminated by a final \r).
    push_span(&mut cur_runs, &mut cur, &cur_style);
    if !cur_runs.is_empty() {
        let align = para_align_at(&parsed, char_idx.saturating_sub(1));
        paras.push(ModelPara {
            runs: cur_runs,
            align,
        });
    }
    paras
}

/// Look up the [`CharStyle`] covering character index `idx` in the parsed style
/// table, or the default style when there is none.
fn style_at(parsed: &Option<ParsedStyle>, idx: usize) -> CharStyle {
    match parsed {
        Some(p) => p.char_style_at(idx),
        None => CharStyle::default(),
    }
}

/// Look up the paragraph [`Align`] covering character index `idx`.
fn para_align_at(parsed: &Option<ParsedStyle>, idx: usize) -> Align {
    match parsed {
        Some(p) => p.align_at(idx),
        None => Align::default(),
    }
}

/// A parsed `StyleTextPropAtom`: run-length-coded character and paragraph
/// property spans over the text (in character units).
#[derive(Debug, Default)]
struct ParsedStyle {
    /// `(cumulative_end_char, style)` character-run spans.
    char_runs: Vec<(usize, CharStyle)>,
    /// `(cumulative_end_char, align)` paragraph spans.
    para_runs: Vec<(usize, Align)>,
}

impl ParsedStyle {
    fn char_style_at(&self, idx: usize) -> CharStyle {
        for (end, st) in &self.char_runs {
            if idx < *end {
                return st.clone();
            }
        }
        CharStyle::default()
    }

    fn align_at(&self, idx: usize) -> Align {
        for (end, al) in &self.para_runs {
            if idx < *end {
                return *al;
            }
        }
        Align::default()
    }
}

/// Parse a `StyleTextPropAtom` (MS-PPT §2.9.43). The body is a paragraph-run
/// table followed by a character-run table, each entry: `count`(u32) +
/// (paragraph: `paragraphStyleMask`(u32) + masked fields) / (character:
/// `characterStyleMask`(u32) + masked fields). Run counts sum to `text_len + 1`
/// (the trailing paragraph mark). We decode alignment from the paragraph mask
/// and bold/italic/underline/size/colour from the character mask; unknown masks
/// are length-skipped so the table stays in sync. Best-effort and fully bounded.
fn parse_style_text_prop(
    data: &[u8],
    text_len: usize,
    scheme: Option<&ColorScheme>,
) -> ParsedStyle {
    let target = text_len.saturating_add(1);
    let mut para_runs = Vec::new();
    let mut budget = 16_384usize;
    let Some(char_runs) =
        parse_style_tables(data, 0, 0, target, &mut para_runs, &mut budget, 0, scheme)
    else {
        return ParsedStyle::default();
    };
    ParsedStyle {
        char_runs,
        para_runs,
    }
}

fn parse_character_runs(
    data: &[u8],
    mut pos: usize,
    target: usize,
    scheme: Option<&ColorScheme>,
) -> Option<Vec<(usize, CharStyle)>> {
    let mut covered = 0usize;
    let mut out = Vec::new();
    while covered < target {
        let count = u32_at(data, pos)? as usize;
        if count == 0 || count > target - covered {
            return None;
        }
        let mask = u32_at(data, pos + 4)?;
        let (style, consumed) = decode_character_props(data, pos + 8, mask, scheme);
        pos = pos.checked_add(8)?.checked_add(consumed)?;
        if pos > data.len() {
            return None;
        }
        covered += count;
        out.push((covered, style));
    }
    (pos == data.len()).then_some(out)
}

#[allow(clippy::too_many_arguments)]
fn parse_style_tables(
    data: &[u8],
    pos: usize,
    covered: usize,
    target: usize,
    para_runs: &mut Vec<(usize, Align)>,
    budget: &mut usize,
    depth: usize,
    scheme: Option<&ColorScheme>,
) -> Option<Vec<(usize, CharStyle)>> {
    if covered == target {
        return parse_character_runs(data, pos, target, scheme);
    }
    if depth > 256 || pos + 8 > data.len() {
        return None;
    }
    let count = u32_at(data, pos)? as usize;
    if count == 0 || count > target - covered {
        return None;
    }
    let mask = u32_at(data, pos + 4)?;
    let (align, consumed) = decode_paragraph_props(data, pos + 8, mask);
    let minimum = pos.checked_add(8)?.checked_add(consumed)?;
    let next_covered = covered + count;
    para_runs.push((next_covered, align));
    for next in minimum..=data.len().saturating_sub(8) {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        if next_covered < target {
            let next_count = u32_at(data, next).unwrap_or(0) as usize;
            if next_count == 0 || next_count > target - next_covered {
                continue;
            }
        }
        if let Some(char_runs) = parse_style_tables(
            data,
            next,
            next_covered,
            target,
            para_runs,
            budget,
            depth + 1,
            scheme,
        ) {
            return Some(char_runs);
        }
    }
    para_runs.pop();
    None
}

/// Decode paragraph fields in `PFMasks` order (MS-PPT `TextPFException`).
/// Unknown extension tails are located by the bounded table validator above.
fn decode_paragraph_props(data: &[u8], start: usize, mask: u32) -> (Align, usize) {
    let mut pos = start;
    let mut align = Align::default();
    if mask & 0x0000_000F != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0000_0010 != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0000_0020 != 0 {
        pos = skip_u32(pos);
    }
    if mask & 0x0000_0040 != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0000_0080 != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0000_0100 != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0000_0400 != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0000_0800 != 0 {
        if let Some(v) = u16_at(data, pos) {
            align = align_from_code(v);
        }
        pos = skip_u16(pos);
    }
    for bit in [
        0x0000_1000,
        0x0000_2000,
        0x0000_4000,
        0x0000_8000,
        0x0001_0000,
    ] {
        if mask & bit != 0 {
            pos = skip_u16(pos);
        }
    }
    if mask & 0x000E_0000 != 0 {
        pos = skip_u16(pos);
    }
    if mask & 0x0010_0000 != 0 {
        let count = u16_at(data, pos).unwrap_or(0) as usize;
        pos = skip_u16(pos).saturating_add(count.saturating_mul(4));
    }
    if mask & 0x0020_0000 != 0 {
        pos = skip_u16(pos);
    }
    (align, pos.saturating_sub(start))
}

/// Decode bold/italic/underline/size/colour from a character property mask,
/// returning `(style, bytes_consumed)`. Field order follows the
/// `CharFormatFlags`/`TextCFException` layout (MS-PPT §2.9.13/§2.9.17). Unknown
/// trailing fields are skipped by width so the run table stays aligned.
fn decode_character_props(
    data: &[u8],
    start: usize,
    mask: u32,
    scheme: Option<&ColorScheme>,
) -> (CharStyle, usize) {
    let mut st = CharStyle::default();
    let mut pos = start;

    // styleFlags (bits 0..=15) present iff any of bits 0..=15 set ⇒ a u16 of the
    // bold/italic/underline/… flags.
    if mask & 0x0000_FFFF != 0 {
        if let Some(flags) = u16_at(data, pos) {
            st.bold = flags & 0x0001 != 0;
            st.italic = flags & 0x0002 != 0;
            st.underline = flags & 0x0004 != 0;
            st.strike = flags & 0x0100 != 0;
        }
        pos = skip_u16(pos);
    }
    if mask & 0x0001_0000 != 0 {
        // typeface (font index, u16) — no family table resolved here.
        pos = skip_u16(pos);
    }
    if mask & 0x0002_0000 != 0 {
        // fontSize (u16, points) — CFMasks.size
        if let Some(sz) = u16_at(data, pos) {
            st.size_pt = sz as f64;
        }
        pos = skip_u16(pos);
    }
    if mask & 0x0004_0000 != 0 {
        // color (u32 — OfficeArtCOLORREF: r,g,b,flags) — CFMasks.color
        if let Some(c) = u32_at(data, pos) {
            st.color = colorref_to_rgb(c, scheme);
        }
        pos = skip_u32(pos);
    }
    if mask & 0x0008_0000 != 0 {
        // position (superscript/subscript, i16) — CFMasks.position
        pos = skip_u16(pos);
    }
    if mask & 0x0010_0000 != 0 {
        // pp10runid (4 bits) + unused (28 bits) — CFMasks.pp10ext
        pos = skip_u32(pos);
    }
    if mask & 0x0020_0000 != 0 {
        // oldEAFontRef (u16) — CFMasks.oldEATypeface
        pos = skip_u16(pos);
    }
    if mask & 0x0040_0000 != 0 {
        // ansiFontRef (u16) — CFMasks.ansiTypeface
        pos = skip_u16(pos);
    }
    if mask & 0x0080_0000 != 0 {
        // symbolFontRef (u16) — CFMasks.symbolTypeface
        pos = skip_u16(pos);
    }
    if mask & 0x0100_0000 != 0 {
        // newEAFontRef (u16) — TextCFException10
        pos = skip_u16(pos);
    }
    if mask & 0x0200_0000 != 0 {
        // csFontRef (u16) — TextCFException10
        pos = skip_u16(pos);
    }
    if mask & 0x0400_0000 != 0 {
        // pp11ext (u32) — TextCFException10
        pos = skip_u32(pos);
    }
    (st, pos.saturating_sub(start))
}

/// Map a PPT alignment code (MS-PPT §2.9.4 `TextAlignmentEnum`) to a model
/// [`Align`]. `0` = left, `1` = center, `2` = right, `3`/`4` = justify-like.
fn align_from_code(v: u16) -> Align {
    match v {
        1 => Align::Center,
        2 => Align::Right,
        3..=6 => Align::Justify, // justify / distributed / thai-distributed
        _ => Align::Left,
    }
}

/// The document's colour scheme, parsed from the `ColorSchemeAtom` (MS-PPT
/// §2.8.26) that is a direct child of the `DocumentContainer`: eight consecutive
/// `OfficeArtCOLORREF`s — background, textAndLines, shadows, titleText, fills,
/// accent, accentAndHyperlink, accentAndFollowedHyperlink.
#[derive(Debug, Clone, Copy)]
struct ColorScheme([u32; 8]);

/// Read the `ColorSchemeAtom` of the `DocumentContainer` `doc`. Returns `None`
/// when the atom is absent or shorter than 8 × 4 bytes; reads are
/// length-checked, so a truncated atom is simply ignored.
fn read_color_scheme(stream: &[u8], doc: RecHeader) -> Option<ColorScheme> {
    let atom = find_child(stream, doc.data_start, doc.data_end, RT_COLOR_SCHEME_ATOM)?;
    let data = atom.data(stream)?;
    let mut colors = [0u32; 8];
    for (i, slot) in colors.iter_mut().enumerate() {
        *slot = u32_at(data, i * 4)?;
    }
    Some(ColorScheme(colors))
}

/// Convert an `OfficeArtCOLORREF` (`r`,`g`,`b` in the low three bytes, flags in
/// the high byte) to RGB `0.0..=1.0`. A scheme-index colour (the "is index"
/// flag set, bit 0x01000000) holds its colour-scheme index in the low 16 bits
/// and resolves through the document [`ColorScheme`] when one was parsed; with
/// no scheme, or an out-of-range index, it yields `None`.
fn colorref_to_rgb(c: u32, scheme: Option<&ColorScheme>) -> Option<[f64; 3]> {
    // Bit 0 of the flags byte (0x01 << 24) marks a colour-scheme index, not a
    // literal RGB.
    if c & 0x0100_0000 != 0 {
        let index = (c & 0xFFFF) as usize;
        let raw = *scheme?.0.get(index)?;
        // The scheme entry is itself a literal COLORREF; resolve it without a
        // scheme so a (malformed) nested index can never recurse.
        return colorref_to_rgb(raw, None);
    }
    let r = (c & 0xFF) as f64 / 255.0;
    let g = ((c >> 8) & 0xFF) as f64 / 255.0;
    let b = ((c >> 16) & 0xFF) as f64 / 255.0;
    Some([r, g, b])
}

// ───────────────────────────── model assembly ────────────────────────────────

/// Map a [`TextType`] to a model [`PlaceholderRole`].
fn role_of(kind: Option<TextType>) -> PlaceholderRole {
    match kind {
        Some(TextType::Title) => PlaceholderRole::Title,
        Some(TextType::Notes) => PlaceholderRole::Other("notes".to_string()),
        Some(TextType::Body) | Some(TextType::Other) | None => PlaceholderRole::Body,
    }
}

/// Build model [`Block`]s (one paragraph per [`ModelPara`]) from decoded text.
fn paras_to_blocks(paras: &[ModelPara]) -> Vec<Block> {
    let mut blocks = Vec::new();
    for p in paras {
        if p.runs.is_empty() {
            continue;
        }
        blocks.push(Block {
            kind: BlockKind::Paragraph(Paragraph {
                style: ParagraphStyle {
                    align: p.align,
                    ..ParagraphStyle::default()
                },
                runs: p.runs.clone(),
                ..Paragraph::default()
            }),
            ..Block::default()
        });
    }
    blocks
}

/// Wrap paragraph blocks in a [`TextBox`] [`Block`] (the placeholder body).
fn textbox_block(blocks: Vec<Block>, frame: Option<Rect>) -> Block {
    Block {
        frame,
        kind: BlockKind::TextBox(TextBox {
            blocks,
            paint: None,
        }),
        ..Block::default()
    }
}

/// Build the final [`Document`]: a single absolute page holding one
/// [`BlockKind::Slide`] block with all slides. Geometry is the 16:9 default
/// (960 × 540 pt) used by the rest of the slide pipeline. Constructed via
/// `..Default::default()` so concurrent additions to the model structs do not
/// break this call site.
fn slide_document(slides: Vec<Slide>) -> Document {
    let geometry = slides
        .first()
        .map(|slide| slide.geometry.clone())
        .unwrap_or_else(slide_geometry);
    let block = Block {
        kind: BlockKind::Slide(SlideBlock { slides }),
        ..Block::default()
    };
    Document {
        sections: vec![Section {
            geometry,
            pages: vec![Page {
                blocks: vec![block],
                absolute: false,
            }],
            ..Section::default()
        }],
        ..Document::default()
    }
}

/// The slide page geometry: 16:9 (960 × 540 pt = 10in × 7.5in at 96 dpi-ish),
/// matching the engine's slide fallback. Built from the model default with width
/// and height overridden.
fn slide_geometry() -> PageGeometry {
    PageGeometry {
        width: 960.0,
        height: 540.0,
        column_count: 1,
        ..PageGeometry::default()
    }
}

// ──────────────────────────── decode / read helpers ──────────────────────────

/// Count the `char`s in `s` (the unit the style-prop run tables use). This
/// matches how we index the text while applying styles.
fn char_count(s: &str) -> usize {
    s.chars().count()
}

/// Decode a UTF-16LE byte slice into a `String`, dropping the trailing record
/// padding and any embedded NULs. Lone surrogates are skipped. Used for
/// `TextCharsAtom`.
fn decode_utf16le(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() / 2);
    let mut i = 0usize;
    while i + 1 < data.len() {
        let cu = u16::from_le_bytes([data[i], data[i + 1]]);
        i += 2;
        if cu == 0x0000 {
            continue; // skip NUL padding
        }
        // Handle a surrogate pair if present; otherwise map the BMP unit.
        if (0xD800..=0xDBFF).contains(&cu) {
            if i + 1 < data.len() {
                let lo = u16::from_le_bytes([data[i], data[i + 1]]);
                if (0xDC00..=0xDFFF).contains(&lo) {
                    i += 2;
                    let c = 0x1_0000 + (((cu as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00));
                    if let Some(ch) = char::from_u32(c) {
                        out.push(ch);
                    }
                    continue;
                }
            }
            continue; // unpaired high surrogate ⇒ drop
        }
        if (0xDC00..=0xDFFF).contains(&cu) {
            continue; // unpaired low surrogate ⇒ drop
        }
        if let Some(ch) = char::from_u32(cu as u32) {
            out.push(ch);
        }
    }
    out
}

/// Decode a CP1252 (Windows-1252) byte slice into a `String`, mapping the
/// 0x80..=0x9F band through the standard Windows-1252 table. Used for
/// `TextBytesAtom`. NUL bytes are skipped.
fn decode_cp1252(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    for &b in data {
        if b == 0 {
            continue;
        }
        let ch = if (0x80..=0x9F).contains(&b) {
            // The only band that differs from ISO-8859-1.
            CP1252_HIGH[(b - 0x80) as usize]
        } else {
            // ASCII and the upper Latin-1 band map 1:1 to U+0000..U+00FF.
            b as char
        };
        out.push(ch);
    }
    out
}

/// Windows-1252 mapping for the 0x80..=0x9F band (the only bytes that differ
/// from ISO-8859-1). `\u{FFFD}` marks the five undefined positions.
const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
];

/// Read a little-endian `u16` at `off` in `bytes`, or `None` past the end.
fn read_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    let s = bytes.get(off..end)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

/// Read a little-endian `u32` at `off` in `bytes`, or `None` past the end.
fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let s = bytes.get(off..end)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Read a little-endian `u16` at `off` within a record-data slice.
fn u16_at(data: &[u8], off: usize) -> Option<u16> {
    read_u16(data, off)
}

/// Read a little-endian `u32` at `off` within a record-data slice.
fn u32_at(data: &[u8], off: usize) -> Option<u32> {
    read_u32(data, off)
}

/// Advance a cursor past a `u16` field (saturating).
fn skip_u16(pos: usize) -> usize {
    pos.saturating_add(2)
}

/// Advance a cursor past a `u32` field (saturating).
fn skip_u32(pos: usize) -> usize {
    pos.saturating_add(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A minimal-but-valid `.ppt` builder. It writes a CFB compound file holding a
    // `Current User` stream and a `PowerPoint Document` stream whose record tree
    // is: UserEditAtom → PersistDirectoryAtom → DocumentContainer (with a
    // SlideListWithText of SlidePersistAtoms) → SlideContainer(s) (each with a
    // PPDrawing → DgContainer → SpContainer → ClientTextbox → text atom).
    //
    // To keep the CFB layout trivial we make both streams ≥ the 4096 mini-cutoff
    // so they live in the regular FAT, and lay sectors out explicitly.

    /// Append an 8-byte record header for `(rec_ver, rec_instance, rec_type,
    /// data_len)` to `buf`.
    fn rec_header(buf: &mut Vec<u8>, rec_ver: u16, rec_instance: u16, rec_type: u16, len: u32) {
        let ver_inst = (rec_ver & 0x0F) | (rec_instance << 4);
        buf.extend_from_slice(&ver_inst.to_le_bytes());
        buf.extend_from_slice(&rec_type.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
    }

    /// Build a `TextBytesAtom` (CP1252) record for `text`.
    fn text_bytes_atom(text: &str) -> Vec<u8> {
        let body: Vec<u8> = text.bytes().collect();
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_TEXT_BYTES_ATOM, body.len() as u32);
        r.extend_from_slice(&body);
        r
    }

    /// Build a `TextCharsAtom` (UTF-16LE) record for `text`.
    fn text_chars_atom(text: &str) -> Vec<u8> {
        let mut body = Vec::new();
        for u in text.encode_utf16() {
            body.extend_from_slice(&u.to_le_bytes());
        }
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_TEXT_CHARS_ATOM, body.len() as u32);
        r.extend_from_slice(&body);
        r
    }

    /// Build a `TextHeaderAtom` carrying the placeholder kind `code`.
    fn text_header_atom(code: u32) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_TEXT_HEADER_ATOM, 4);
        r.extend_from_slice(&code.to_le_bytes());
        r
    }

    /// Wrap `inner` records in a container record of `rec_type`/`rec_instance`.
    fn container(rec_type: u16, rec_instance: u16, inner: Vec<u8>) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(
            &mut r,
            REC_VER_CONTAINER,
            rec_instance,
            rec_type,
            inner.len() as u32,
        );
        r.extend_from_slice(&inner);
        r
    }

    /// A ClientTextbox holding a text-header + a text atom (bytes or chars).
    fn client_textbox(kind: u32, atom: Vec<u8>) -> Vec<u8> {
        let mut inner = text_header_atom(kind);
        inner.extend_from_slice(&atom);
        container(RT_CLIENT_TEXTBOX, 0, inner)
    }

    /// An SpContainer wrapping a ClientTextbox.
    fn sp_with_text(kind: u32, atom: Vec<u8>) -> Vec<u8> {
        container(RT_SP_CONTAINER, 0, client_textbox(kind, atom))
    }

    /// Build a `StyleTextPropAtom` covering a text of `text_len` chars with a
    /// single paragraph run (no properties) and a single character run whose
    /// only property is `CFMasks.color` set to `colorref`.
    fn style_atom_with_color(text_len: usize, colorref: u32) -> Vec<u8> {
        let count = (text_len + 1) as u32; // runs cover the trailing ¶ mark
        let mut body = Vec::new();
        body.extend_from_slice(&count.to_le_bytes()); // paragraph run count
        body.extend_from_slice(&0u32.to_le_bytes()); // PFMasks: none
        body.extend_from_slice(&count.to_le_bytes()); // character run count
        body.extend_from_slice(&0x0004_0000u32.to_le_bytes()); // CFMasks.color
        body.extend_from_slice(&colorref.to_le_bytes());
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_STYLE_TEXT_PROP_ATOM, body.len() as u32);
        r.extend_from_slice(&body);
        r
    }

    /// A ClientTextbox holding a text-header + a text atom + a style atom.
    fn styled_client_textbox(kind: u32, atom: Vec<u8>, style: Vec<u8>) -> Vec<u8> {
        let mut inner = text_header_atom(kind);
        inner.extend_from_slice(&atom);
        inner.extend_from_slice(&style);
        container(RT_CLIENT_TEXTBOX, 0, inner)
    }

    /// A `ColorSchemeAtom` record (record type 0x07F0) of 8 raw COLORREFs.
    fn color_scheme_atom(colors: [u32; 8]) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_COLOR_SCHEME_ATOM, 32);
        for c in colors {
            r.extend_from_slice(&c.to_le_bytes());
        }
        r
    }

    /// A slide's drawing: PPDrawing → DgContainer → (sp containers).
    fn drawing(sp_records: Vec<u8>) -> Vec<u8> {
        let dg = container(RT_DG_CONTAINER, 0, sp_records);
        container(RT_PPDRAWING, 0, dg)
    }

    /// A SlideContainer holding a drawing with the given sp records.
    fn slide_container(sp_records: Vec<u8>) -> Vec<u8> {
        container(RT_SLIDE, 0, drawing(sp_records))
    }

    /// A NotesContainer with a NotesAtom (owning slide id) + a notes drawing.
    fn notes_container(owner_slide_id: u32, sp_records: Vec<u8>) -> Vec<u8> {
        let mut inner = Vec::new();
        // NotesAtom: slideIdRef(4) + flags(2) + reserved(2) — 8 bytes minimum.
        rec_header(&mut inner, 0, 0, RT_NOTES_ATOM, 8);
        inner.extend_from_slice(&owner_slide_id.to_le_bytes());
        inner.extend_from_slice(&0u32.to_le_bytes());
        inner.extend_from_slice(&drawing(sp_records));
        container(RT_NOTES, 0, inner)
    }

    /// A SlidePersistAtom: persistIdRef(4) flags(4) cTexts(4) slideId(4) res(4).
    fn slide_persist_atom(persist_id: u32, slide_id: u32) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_SLIDE_PERSIST_ATOM, 20);
        r.extend_from_slice(&persist_id.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes()); // flags
        r.extend_from_slice(&0u32.to_le_bytes()); // cTexts
        r.extend_from_slice(&slide_id.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes()); // reserved
        r
    }

    /// Assemble a `PowerPoint Document` stream. `slides` is a list of
    /// `(persist_id, slide_id, sp_records)`; `notes` a list of `(notes_persist_id,
    /// owner_slide_id, sp_records)`. Returns the stream bytes plus the byte
    /// offsets needed to wire up the persist directory and the UserEditAtom.
    struct DocStream {
        bytes: Vec<u8>,
        /// (persist_id → offset) for every container we placed.
        offsets: Vec<(u32, u32)>,
        doc_persist_id: u32,
        offset_persist_dir: u32,
        offset_user_edit: u32,
    }

    fn build_doc_stream(
        slides: &[(u32, u32, Vec<u8>)],
        notes: &[(u32, u32, Vec<u8>)],
    ) -> DocStream {
        build_doc_stream_with_master(slides, notes, None)
    }

    fn build_doc_stream_with_master(
        slides: &[(u32, u32, Vec<u8>)],
        notes: &[(u32, u32, Vec<u8>)],
        master: Option<(u32, Vec<u8>)>,
    ) -> DocStream {
        build_doc_stream_full(slides, notes, master, None)
    }

    /// Like [`build_doc_stream_with_master`], additionally embedding
    /// `color_scheme` (a `ColorSchemeAtom` record) in the `DocumentContainer`.
    fn build_doc_stream_full(
        slides: &[(u32, u32, Vec<u8>)],
        notes: &[(u32, u32, Vec<u8>)],
        master: Option<(u32, Vec<u8>)>,
        color_scheme: Option<Vec<u8>>,
    ) -> DocStream {
        let mut stream = Vec::new();
        let mut offsets: Vec<(u32, u32)> = Vec::new();

        if let Some((pid, sp)) = &master {
            offsets.push((*pid, stream.len() as u32));
            stream.extend_from_slice(&container(0x03F8, 0, drawing(sp.clone())));
        }

        // 1) Each SlideContainer first; record its offset under its persist id.
        for (pid, sid, sp) in slides {
            offsets.push((*pid, stream.len() as u32));
            let _ = sid;
            stream.extend_from_slice(&slide_container(sp.clone()));
        }
        // 2) Each NotesContainer.
        for (pid, owner, sp) in notes {
            offsets.push((*pid, stream.len() as u32));
            stream.extend_from_slice(&notes_container(*owner, sp.clone()));
        }

        // 3) DocumentContainer: holds a SlideListWithText (instance 0) of
        //    SlidePersistAtoms, and (if any notes) a notes list (instance 2).
        let doc_persist_id = 1000u32;
        let doc_offset;
        {
            // Slides list (instance 0).
            let mut slist_inner = Vec::new();
            for (pid, sid, _) in slides {
                slist_inner.extend_from_slice(&slide_persist_atom(*pid, *sid));
            }
            let slides_list = container(RT_SLIDE_LIST_WITH_TEXT, 0, slist_inner);

            let mut doc_inner = slides_list;
            if let Some(scheme) = color_scheme {
                doc_inner.extend_from_slice(&scheme);
            }
            if let Some((pid, _)) = &master {
                doc_inner.extend_from_slice(&container(
                    RT_SLIDE_LIST_WITH_TEXT,
                    1,
                    slide_persist_atom(*pid, 0),
                ));
            }

            if !notes.is_empty() {
                let mut nlist_inner = Vec::new();
                for (pid, _owner, _) in notes {
                    nlist_inner.extend_from_slice(&slide_persist_atom(*pid, 0));
                }
                let notes_list = container(RT_SLIDE_LIST_WITH_TEXT, 2, nlist_inner);
                doc_inner.extend_from_slice(&notes_list);
            }

            doc_offset = stream.len() as u32;
            offsets.push((doc_persist_id, doc_offset));
            stream.extend_from_slice(&container(RT_DOCUMENT, 0, doc_inner));
        }

        // 4) PersistDirectoryAtom mapping every persist id → offset. Build one
        //    PersistDirectoryEntry per id (cPersist = 1) for simplicity.
        let offset_persist_dir = stream.len() as u32;
        {
            let mut pd_body = Vec::new();
            for (id, off) in &offsets {
                let field = (*id & 0x000F_FFFF) | (1u32 << 20); // cPersist = 1
                pd_body.extend_from_slice(&field.to_le_bytes());
                pd_body.extend_from_slice(&off.to_le_bytes());
            }
            rec_header(
                &mut stream,
                0,
                0,
                RT_PERSIST_DIRECTORY_ATOM,
                pd_body.len() as u32,
            );
            stream.extend_from_slice(&pd_body);
        }

        // 5) UserEditAtom: lastSlideIdRef(4) version(2) minor(1) major(1)
        //    offsetLastEdit(4) offsetPersistDirectory(4) docPersistIdRef(4)
        //    persistIdSeed(4) … — 24 bytes is enough for the reader.
        let offset_user_edit = stream.len() as u32;
        {
            rec_header(&mut stream, 0, 0, RT_USER_EDIT_ATOM, 28);
            stream.extend_from_slice(&0u32.to_le_bytes()); // lastSlideIdRef
            stream.extend_from_slice(&0u16.to_le_bytes()); // version
            stream.push(0); // minorVersion
            stream.push(0); // majorVersion
            stream.extend_from_slice(&0u32.to_le_bytes()); // offsetLastEdit (none)
            stream.extend_from_slice(&offset_persist_dir.to_le_bytes());
            stream.extend_from_slice(&doc_persist_id.to_le_bytes());
            stream.extend_from_slice(&0u32.to_le_bytes()); // persistIdSeed
            stream.extend_from_slice(&0u32.to_le_bytes()); // padding
        }

        DocStream {
            bytes: stream,
            offsets,
            doc_persist_id,
            offset_persist_dir,
            offset_user_edit,
        }
    }

    /// Build a `Current User` stream pointing at `offset_user_edit`.
    fn current_user_stream(offset_user_edit: u32) -> Vec<u8> {
        let mut s = Vec::new();
        s.extend_from_slice(&0x14u32.to_le_bytes()); // size
        s.extend_from_slice(&0xE391_C05Fu32.to_le_bytes()); // headerToken (not enc)
        s.extend_from_slice(&offset_user_edit.to_le_bytes()); // offsetToCurrentEdit
        s.extend_from_slice(&0u16.to_le_bytes()); // lenUserName
        s.extend_from_slice(&0u16.to_le_bytes()); // docFileVersion
        s.push(0); // majorVersion
        s.push(0); // minorVersion
        s.extend_from_slice(&0u16.to_le_bytes()); // unused
        s
    }

    // ── Minimal CFB writer (v3, 512-byte sectors) ──
    //
    // Lays out: FAT (sector 0), directory (sector 1), then two big streams in
    // consecutive FAT-chained sectors. Both streams are ≥ 4096 bytes so they use
    // the regular FAT (no mini-stream needed).

    const SIG: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    const FREESECT: u32 = 0xFFFF_FFFF;
    const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
    const FATSECT: u32 = 0xFFFF_FFFD;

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

    /// Build a CFB holding `Current User` and `PowerPoint Document` streams.
    fn build_ppt_cfb(current_user: &[u8], pp_doc: &[u8]) -> Vec<u8> {
        // Pad each stream up to a whole number of 512-byte sectors and ensure
        // each is ≥ 4096 bytes (regular FAT).
        let pad = |data: &[u8]| -> Vec<u8> {
            let min = 4096usize;
            let want = data.len().max(min);
            let secs = want.div_ceil(512);
            let mut v = vec![0u8; secs * 512];
            v[..data.len()].copy_from_slice(data);
            v
        };
        let cu = pad(current_user);
        let pd = pad(pp_doc);
        let cu_sectors = cu.len() / 512;
        let pd_sectors = pd.len() / 512;

        // Sector layout:
        //   0           : FAT
        //   1           : directory
        //   2..         : Current User stream
        //   ..          : PowerPoint Document stream
        let cu_first = 2u32;
        let pd_first = cu_first + cu_sectors as u32;
        let total = 2 + cu_sectors + pd_sectors;

        let mut sectors = vec![[0u8; 512]; total];

        // FAT (sector 0).
        {
            let fat = &mut sectors[0];
            put_u32(fat, 0, FATSECT); // sector 0 = FAT
            put_u32(fat, 4, ENDOFCHAIN); // sector 1 = directory
            for k in 0..cu_sectors {
                let sec = cu_first as usize + k;
                let next = if k + 1 < cu_sectors {
                    sec as u32 + 1
                } else {
                    ENDOFCHAIN
                };
                put_u32(fat, sec * 4, next);
            }
            for k in 0..pd_sectors {
                let sec = pd_first as usize + k;
                let next = if k + 1 < pd_sectors {
                    sec as u32 + 1
                } else {
                    ENDOFCHAIN
                };
                put_u32(fat, sec * 4, next);
            }
            for sec in total..(512 / 4) {
                put_u32(fat, sec * 4, FREESECT);
            }
        }

        // Directory (sector 1): Root + the two streams as its children.
        {
            let dir = &mut sectors[1];
            // Root: child → slot 1 (stream tree root). Root needs a non-empty
            // mini-stream start; we have none, so start = ENDOFCHAIN, size 0.
            dir_entry(
                dir,
                0,
                "Root Entry",
                5,
                FREESECT,
                FREESECT,
                1,
                ENDOFCHAIN,
                0,
            );
            // Slot 1: "Current User" (right → slot 2). The declared size is the
            // padded length (≥ 4096) so the reader routes through the regular
            // FAT, not the (absent) mini-stream; trailing zero padding lies past
            // every real record and is harmless to the reader/parser.
            dir_entry(
                dir,
                1,
                "Current User",
                2,
                FREESECT,
                2,
                FREESECT,
                cu_first,
                cu.len() as u64,
            );
            // Slot 2: "PowerPoint Document" (same padded-size rationale).
            dir_entry(
                dir,
                2,
                "PowerPoint Document",
                2,
                FREESECT,
                FREESECT,
                FREESECT,
                pd_first,
                pd.len() as u64,
            );
        }

        // Stream payloads.
        for k in 0..cu_sectors {
            sectors[cu_first as usize + k].copy_from_slice(&cu[k * 512..(k + 1) * 512]);
        }
        for k in 0..pd_sectors {
            sectors[pd_first as usize + k].copy_from_slice(&pd[k * 512..(k + 1) * 512]);
        }

        // Assemble file: 512-byte header + sectors.
        let mut bytes = vec![0u8; 512 + total * 512];
        for (i, sec) in sectors.iter().enumerate() {
            bytes[512 + i * 512..512 + (i + 1) * 512].copy_from_slice(sec);
        }
        bytes[0..8].copy_from_slice(&SIG);
        put_u16(&mut bytes, 24, 0x0003); // major version 3
        put_u16(&mut bytes, 26, 0x003E);
        put_u16(&mut bytes, 28, 0xFFFE); // byte order
        put_u16(&mut bytes, 30, 0x0009); // 512-byte sectors
        put_u16(&mut bytes, 32, 0x0006); // 64-byte mini-sectors
        put_u32(&mut bytes, 44, 1); // num FAT sectors
        put_u32(&mut bytes, 48, 1); // dir start sector
        put_u32(&mut bytes, 56, 4096); // mini cutoff
        put_u32(&mut bytes, 60, ENDOFCHAIN); // mini-FAT start (none)
        put_u32(&mut bytes, 64, 0); // num mini-FAT
        put_u32(&mut bytes, 68, ENDOFCHAIN); // DIFAT start
        put_u32(&mut bytes, 72, 0); // num DIFAT
        put_u32(&mut bytes, 76, 0); // inline DIFAT[0] = FAT in sector 0
        for k in 1..109 {
            put_u32(&mut bytes, 76 + k * 4, FREESECT);
        }
        bytes
    }

    /// Build a complete `.ppt` for the given slides/notes specs.
    fn build_ppt(slides: &[(u32, u32, Vec<u8>)], notes: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
        let doc = build_doc_stream(slides, notes);
        let cu = current_user_stream(doc.offset_user_edit);
        // Sanity: the persist directory carries every container offset.
        assert!(
            !doc.offsets.is_empty(),
            "persist directory must be populated"
        );
        assert!(doc.offset_persist_dir > 0, "persist dir offset must be set");
        assert_eq!(
            doc.doc_persist_id, 1000,
            "document persist id fixed in builder"
        );
        build_ppt_cfb(&cu, &doc.bytes)
    }

    #[test]
    fn slide_inherits_only_non_placeholder_master_content() {
        let slide = sp_with_text(0, text_chars_atom("Titre"));
        let mut instruction_shape = Vec::new();
        rec_header(&mut instruction_shape, 0, 1, 0xF00B, 6);
        instruction_shape.extend_from_slice(&0x0201u16.to_le_bytes());
        instruction_shape.extend_from_slice(&2u32.to_le_bytes());
        instruction_shape.extend_from_slice(&client_textbox(0, text_chars_atom("Instruction")));
        let master = [
            container(RT_SP_CONTAINER, 0, instruction_shape),
            sp_with_text(8, text_chars_atom("MASQUE")),
        ]
        .concat();
        let doc_stream = build_doc_stream_with_master(&[(4, 256, slide)], &[], Some((2, master)));
        let bytes = build_ppt_cfb(
            &current_user_stream(doc_stream.offset_user_edit),
            &doc_stream.bytes,
        );
        let doc = ppt_to_model(&bytes).expect("PPT with master");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1);
        let text = slide_text(&slides[0]);
        assert!(text.contains("MASQUE"), "master text inherited: {text}");
        assert!(
            !text.contains("Instruction"),
            "placeholder prompt excluded: {text}"
        );
    }

    #[test]
    fn current_user_atom_record_header_is_supported() {
        let body = current_user_stream(42);
        let mut stream = Vec::new();
        rec_header(&mut stream, 0, 0, 0x0FF6, body.len() as u32);
        stream.extend_from_slice(&body);
        assert_eq!(current_edit_offset(&stream), Some(42));
    }

    #[test]
    fn single_slide_title_via_text_bytes() {
        let sp = sp_with_text(0, text_bytes_atom("Slide Title"));
        let bytes = build_ppt(&[(2, 256, sp)], &[]);
        let doc = ppt_to_model(&bytes).expect("one slide must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1, "exactly one slide");
        let text = slide_text(&slides[0]);
        assert!(
            text.contains("Slide Title"),
            "title text recovered: {text:?}"
        );
    }

    #[test]
    fn single_slide_title_via_text_chars() {
        // UTF-16 path with a non-ASCII char to prove decoding.
        let sp = sp_with_text(0, text_chars_atom("Résumé Title"));
        let bytes = build_ppt(&[(2, 256, sp)], &[]);
        let doc = ppt_to_model(&bytes).expect("one slide must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1, "exactly one slide");
        assert!(
            slide_text(&slides[0]).contains("Résumé Title"),
            "utf16 decoded"
        );
    }

    #[test]
    fn two_slide_deck_in_order() {
        let sp1 = sp_with_text(0, text_bytes_atom("First Slide"));
        let sp2 = sp_with_text(0, text_bytes_atom("Second Slide"));
        let bytes = build_ppt(&[(2, 256, sp1), (3, 257, sp2)], &[]);
        let doc = ppt_to_model(&bytes).expect("two slides must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 2, "two slides in order");
        assert!(
            slide_text(&slides[0]).contains("First Slide"),
            "slide 1 text"
        );
        assert!(
            slide_text(&slides[1]).contains("Second Slide"),
            "slide 2 text"
        );
    }

    #[test]
    fn title_then_body_order() {
        // A body placeholder then a title in the drawing; the title must lead.
        let mut sp = sp_with_text(1, text_bytes_atom("Body Content"));
        sp.extend_from_slice(&sp_with_text(0, text_bytes_atom("The Title")));
        let bytes = build_ppt(&[(2, 256, sp)], &[]);
        let doc = ppt_to_model(&bytes).expect("slide must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1, "one slide");
        let roles: Vec<&PlaceholderRole> = slides[0].placeholders.iter().map(|p| &p.role).collect();
        assert_eq!(roles.first(), Some(&&PlaceholderRole::Title), "title leads");
        assert!(
            slide_text(&slides[0]).contains("Body Content"),
            "body present"
        );
    }

    #[test]
    fn paragraph_breaks_split_on_cr() {
        let sp = sp_with_text(1, text_bytes_atom("Line one\rLine two\rLine three"));
        let bytes = build_ppt(&[(2, 256, sp)], &[]);
        let doc = ppt_to_model(&bytes).expect("slide must parse");
        let slides = collect_slides(&doc);
        // The body placeholder's TextBox should hold three paragraph blocks.
        let para_count = body_paragraph_count(&slides[0]);
        assert_eq!(para_count, 3, "three paragraphs split on \\r");
    }

    #[test]
    fn notes_text_attaches_to_slide() {
        let slide_sp = sp_with_text(0, text_bytes_atom("Deck Title"));
        let notes_sp = sp_with_text(2, text_bytes_atom("Speaker note here"));
        // Notes owner slideId = 256 (matches the slide's slide_id).
        let bytes = build_ppt(&[(2, 256, slide_sp)], &[(5, 256, notes_sp)]);
        let doc = ppt_to_model(&bytes).expect("slide+notes must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1, "one slide");
        let notes = slides[0].notes.as_ref().expect("notes present");
        let text = blocks_text(notes);
        assert!(
            text.contains("Speaker note here"),
            "notes text recovered: {text:?}"
        );
    }

    #[test]
    fn garbage_is_none_no_panic() {
        assert!(ppt_to_model(b"").is_none(), "empty ⇒ None");
        assert!(
            ppt_to_model(b"not a ppt file at all").is_none(),
            "garbage ⇒ None"
        );
        // CFB signature but no real container.
        let mut sig = SIG.to_vec();
        sig.extend_from_slice(&[0u8; 600]);
        assert!(ppt_to_model(&sig).is_none(), "sig only ⇒ None");
    }

    #[test]
    fn truncated_ppt_is_none_or_safe() {
        let sp = sp_with_text(0, text_bytes_atom("Slide Title"));
        let bytes = build_ppt(&[(2, 256, sp)], &[]);
        // Truncating anywhere must never panic; result is None or a safe doc.
        for cut in [16, 64, 600, bytes.len() / 2, bytes.len().saturating_sub(8)] {
            let cut = cut.min(bytes.len());
            let _ = ppt_to_model(&bytes[..cut]);
        }
    }

    #[test]
    fn cyclic_user_edit_chain_terminates() {
        // Hand-build a document stream whose UserEditAtom points its
        // offsetLastEdit back at itself; resolution must not loop.
        let sp = sp_with_text(0, text_bytes_atom("Cycle"));
        let mut doc = build_doc_stream(&[(2, 256, sp)], &[]);
        // Patch offsetLastEdit (data byte 8 of the UserEditAtom) to point at the
        // UserEditAtom's own header — a self-cycle.
        let ue = doc.offset_user_edit as usize;
        let self_off = doc.offset_user_edit;
        // data starts 8 bytes after the header; offsetLastEdit is data[8..12].
        let field = ue + 8 + 8;
        doc.bytes[field..field + 4].copy_from_slice(&self_off.to_le_bytes());
        let cu = current_user_stream(doc.offset_user_edit);
        let bytes = build_ppt_cfb(&cu, &doc.bytes);
        // Must terminate and still recover the slide (the self-edit is visited once).
        let _ = ppt_to_model(&bytes);
    }

    // ── test helpers to read the produced model ──

    fn collect_slides(doc: &Document) -> Vec<Slide> {
        let mut out = Vec::new();
        for sec in &doc.sections {
            for page in &sec.pages {
                for block in &page.blocks {
                    if let BlockKind::Slide(sb) = &block.kind {
                        out.extend(sb.slides.clone());
                    }
                }
            }
        }
        out
    }

    fn slide_text(slide: &Slide) -> String {
        let mut s = String::new();
        for ph in &slide.placeholders {
            collect_block_text(&ph.block, &mut s);
        }
        s
    }

    fn body_paragraph_count(slide: &Slide) -> usize {
        let mut n = 0;
        for ph in &slide.placeholders {
            if let BlockKind::TextBox(tb) = &ph.block.kind {
                for b in &tb.blocks {
                    if matches!(b.kind, BlockKind::Paragraph(_)) {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    #[test]
    fn document_atom_drives_slide_geometry() {
        let mut atom = Vec::new();
        rec_header(&mut atom, 1, 0, RT_DOCUMENT_ATOM, 40);
        atom.extend_from_slice(&7680u32.to_le_bytes());
        atom.extend_from_slice(&4320u32.to_le_bytes());
        atom.resize(48, 0);
        let stream = container(RT_DOCUMENT, 0, atom);
        let doc = read_header(&stream, 0).expect("document container");
        let geometry = document_slide_geometry(&stream, doc).expect("slide size");
        assert_eq!((geometry.width, geometry.height), (960.0, 540.0));
    }

    #[test]
    fn child_anchor_positions_a_slide_textbox() {
        let mut anchor_body = Vec::new();
        for value in [80i32, 160, 2480, 1440] {
            anchor_body.extend_from_slice(&value.to_le_bytes());
        }
        let mut anchor = Vec::new();
        rec_header(&mut anchor, 0, 0, 0xF00F, 16);
        anchor.extend_from_slice(&anchor_body);
        anchor.extend_from_slice(&client_textbox(0, text_bytes_atom("Anchored title")));
        let bytes = build_ppt(&[(2, 256, container(RT_SP_CONTAINER, 0, anchor))], &[]);
        let doc = ppt_to_model(&bytes).expect("anchored slide must parse");
        let slides = collect_slides(&doc);
        let frame = slides[0].placeholders[0].block.frame;
        assert_eq!(frame, Some(Rect::new(10.0, 20.0, 300.0, 160.0)));
    }

    #[test]
    fn picture_shape_is_interned_and_positioned() {
        let png = crate::raster::encode_png(1, 1, &[8, 127, 91, 255]);
        let mut blip_body = vec![0x55; 17];
        blip_body.extend_from_slice(&png);
        let mut blip = Vec::new();
        rec_header(&mut blip, 2, 0, 0xF01E, blip_body.len() as u32);
        blip.extend_from_slice(&blip_body);
        let pictures = escher::collect_blips(&blip);

        let mut shape = Vec::new();
        rec_header(&mut shape, 0, 1, 0xF00B, 6);
        shape.extend_from_slice(&0x0104u16.to_le_bytes());
        shape.extend_from_slice(&1u32.to_le_bytes());
        let mut anchor_body = Vec::new();
        for value in [80i32, 160, 2480, 1440] {
            anchor_body.extend_from_slice(&value.to_le_bytes());
        }
        rec_header(&mut shape, 0, 0, 0xF00F, 16);
        shape.extend_from_slice(&anchor_body);
        let stream = slide_container(container(RT_SP_CONTAINER, 0, shape));
        let slide = read_header(&stream, 0).expect("slide container");
        let mut resources = BTreeMap::new();
        let blocks = slide_picture_blocks(&stream, &slide, &pictures, &mut resources);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].frame, Some(Rect::new(10.0, 20.0, 300.0, 160.0)));
        let BlockKind::Image(image) = &blocks[0].kind else {
            panic!("picture shape must become an image");
        };
        assert_eq!(
            resources.get(&image.resource).map(|r| r.bytes.as_slice()),
            Some(png.as_slice())
        );
    }

    #[test]
    fn ppt_ellipse_becomes_a_painted_vector_shape() {
        let mut shape = Vec::new();
        rec_header(&mut shape, 2, 3, 0xF00A, 8);
        shape.extend_from_slice(&[0; 8]);
        rec_header(&mut shape, 0, 3, 0xF00B, 18);
        for (id, value) in [
            (0x0181u16, 0x0097C920u32),
            (0x01C0, 0x00BB7E4A),
            (0x01CB, 12700),
        ] {
            shape.extend_from_slice(&id.to_le_bytes());
            shape.extend_from_slice(&value.to_le_bytes());
        }
        rec_header(&mut shape, 0, 0, 0xF010, 8);
        for value in [1152u16, 5069, 6221, 2304] {
            shape.extend_from_slice(&value.to_le_bytes());
        }
        let stream = slide_container(container(RT_SP_CONTAINER, 0, shape));
        let slide = read_header(&stream, 0).expect("slide container");
        let blocks = slide_shape_blocks(&stream, &slide, None);
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].frame,
            Some(Rect::new(633.625, 144.0, 144.0, 144.0))
        );
        let BlockKind::Shape(vector) = &blocks[0].kind else {
            panic!("ellipse must become a vector shape");
        };
        assert_eq!(vector.fill, colorref_to_rgb(0x0097C920, None));
        assert_eq!(vector.stroke, colorref_to_rgb(0x00BB7E4A, None));
        assert_eq!(vector.stroke_width, 1.0);
        assert!(vector
            .segments
            .iter()
            .any(|segment| matches!(segment, crate::content::vector::PathSeg::Cubic(..))));
    }

    #[test]
    fn style_atom_recovers_character_runs_after_paragraph_extensions() {
        let data = [
            0x19, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x78, 0x2a, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x64, 0x00, 0xff, 0xff, 0xff, 0xff, 0x05, 0x00, 0x00, 0x00, 0x19, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x0f, 0x00, 0x01, 0x00, 0x01, 0x00, 0x24, 0x00, 0x08, 0x7f, 0x5b, 0xfe,
            0x00, 0x00,
        ];
        let parsed = parse_style_text_prop(&data, 24, None);
        let style = parsed.char_style_at(0);
        assert!(style.bold);
        assert_eq!(style.size_pt, 36.0);
        assert_eq!(style.color, colorref_to_rgb(0xfe5b7f08, None));
    }

    #[test]
    fn character_mask_reads_size_colour_and_position_in_spec_order() {
        let data = [
            0x01, 0x00, // bold
            0x01, 0x00, // typeface
            0x24, 0x00, // 36pt
            0x08, 0x7f, 0x5b, 0xfe, // literal RGB #087F5B
            0x00, 0x00, // baseline position
        ];
        let (style, consumed) = decode_character_props(&data, 0, 0x000f_0001, None);
        assert!(style.bold);
        assert_eq!(style.size_pt, 36.0);
        let color = style.color.expect("literal colour");
        assert_eq!(color, [8.0 / 255.0, 127.0 / 255.0, 91.0 / 255.0]);
        assert_eq!(consumed, data.len());
    }

    fn blocks_text(blocks: &[Block]) -> String {
        let mut s = String::new();
        for b in blocks {
            collect_block_text(b, &mut s);
        }
        s
    }

    fn collect_block_text(block: &Block, out: &mut String) {
        match &block.kind {
            BlockKind::Paragraph(p) => {
                for r in &p.runs {
                    if let Inline::Run(run) = r {
                        out.push_str(&run.text);
                        out.push(' ');
                    }
                }
            }
            BlockKind::TextBox(tb) => {
                for b in &tb.blocks {
                    collect_block_text(b, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn colorref_scheme_index_bounds_and_literal_rgb() {
        let scheme = ColorScheme([0x0001_0203; 8]);
        // In-range scheme index resolves to the scheme entry's literal RGB.
        assert_eq!(
            colorref_to_rgb(0x0100_0003, Some(&scheme)),
            Some([3.0 / 255.0, 2.0 / 255.0, 1.0 / 255.0])
        );
        // Out-of-range index and missing scheme both stay unresolved.
        assert_eq!(colorref_to_rgb(0x0100_0008, Some(&scheme)), None);
        assert_eq!(colorref_to_rgb(0x0100_0000, None), None);
        // Literal RGB is unaffected by the presence of a scheme.
        assert_eq!(
            colorref_to_rgb(0x00A0_B0C0, Some(&scheme)),
            Some([
                0xC0 as f64 / 255.0,
                0xB0 as f64 / 255.0,
                0xA0 as f64 / 255.0
            ])
        );
    }

    /// The first inline run found in a slide's placeholder text boxes.
    fn first_run(slide: &Slide) -> Option<InlineRun> {
        for ph in &slide.placeholders {
            if let BlockKind::TextBox(tb) = &ph.block.kind {
                for b in &tb.blocks {
                    if let BlockKind::Paragraph(p) = &b.kind {
                        for r in &p.runs {
                            if let Inline::Run(run) = r {
                                return Some(run.clone());
                            }
                        }
                    }
                }
            }
        }
        None
    }

    #[test]
    fn scheme_indexed_color_resolves_through_color_scheme_atom() {
        // StyleTextPropAtom with CFMasks.color = 0x01_00_00_02: fSchemeIndex
        // flag set, index 2 ⇒ the third ColorSchemeAtom entry.
        let style = style_atom_with_color(2, 0x0100_0002);
        let tb = styled_client_textbox(0, text_bytes_atom("Hi"), style);
        let sp = container(RT_SP_CONTAINER, 0, tb);
        let mut colors = [0u32; 8];
        for (i, c) in colors.iter_mut().enumerate() {
            *c = i as u32; // distinct, recognisable entries
        }
        colors[2] = 0x00BB_7E4A; // third scheme entry: r=0x4A g=0x7E b=0xBB
        let doc_stream =
            build_doc_stream_full(&[(2, 256, sp)], &[], None, Some(color_scheme_atom(colors)));
        let bytes = build_ppt_cfb(
            &current_user_stream(doc_stream.offset_user_edit),
            &doc_stream.bytes,
        );
        let doc = ppt_to_model(&bytes).expect("slide must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1, "one slide");
        let run = first_run(&slides[0]).expect("a styled run");
        assert_eq!(run.text, "Hi");
        assert_eq!(
            run.style.color,
            Some([
                0x4A as f64 / 255.0,
                0x7E as f64 / 255.0,
                0xBB as f64 / 255.0
            ]),
            "scheme index 2 resolves to the third ColorSchemeAtom colour"
        );
    }

    #[test]
    fn scheme_indexed_color_without_color_scheme_atom_yields_no_color() {
        // Same scheme-index colour but no ColorSchemeAtom in the document:
        // the run must safely keep no colour rather than mis-resolve.
        let style = style_atom_with_color(2, 0x0100_0002);
        let tb = styled_client_textbox(0, text_bytes_atom("Hi"), style);
        let sp = container(RT_SP_CONTAINER, 0, tb);
        let bytes = build_ppt(&[(2, 256, sp)], &[]);
        let doc = ppt_to_model(&bytes).expect("slide must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1, "one slide");
        let run = first_run(&slides[0]).expect("a styled run");
        assert_eq!(run.text, "Hi");
        assert_eq!(
            run.style.color, None,
            "no ColorSchemeAtom ⇒ scheme index left unresolved"
        );
    }

    // ── binary table (Escher group of cell rectangles) fixtures ──
    //
    // MS-PPT has no table record: a PowerPoint 2002/2003 table is an
    // `OfficeArtSpgrContainer` whose first `OfficeArtSpContainer` is the group
    // header and whose remaining SpContainers are the cells — rectangles with
    // their own fill/line FOPT properties, a ChildAnchor, and an
    // OfficeArtClientTextbox holding the cell text. Row/column structure is
    // recoverable only from the cell geometry.

    /// An OfficeArtFsp record for a shape of `shape_type` (1 = rectangle).
    fn fsp(shape_type: u16) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(&mut r, 2, shape_type, 0xF00A, 8);
        r.extend_from_slice(&[0; 8]); // spid(4) + flags(4)
        r
    }

    /// An OfficeArtFOPT carrying the given simple `(propertyId, value)` pairs.
    fn fopt(props: &[(u16, u32)]) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(
            &mut r,
            0,
            props.len() as u16,
            0xF00B,
            (props.len() * 6) as u32,
        );
        for (id, value) in props {
            r.extend_from_slice(&id.to_le_bytes());
            r.extend_from_slice(&value.to_le_bytes());
        }
        r
    }

    /// An OfficeArtChildAnchor (0xF00F): x, y, right, bottom in master units.
    fn child_anchor(x: i32, y: i32, right: i32, bottom: i32) -> Vec<u8> {
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, 0xF00F, 16);
        for v in [x, y, right, bottom] {
            r.extend_from_slice(&v.to_le_bytes());
        }
        r
    }

    /// A table-cell shape: rectangle + FOPT paint + anchor + optional text.
    fn table_cell(
        x: i32,
        y: i32,
        right: i32,
        bottom: i32,
        textbox: Option<Vec<u8>>,
        props: &[(u16, u32)],
    ) -> Vec<u8> {
        let mut inner = fsp(1);
        inner.extend_from_slice(&fopt(props));
        inner.extend_from_slice(&child_anchor(x, y, right, bottom));
        if let Some(tb) = textbox {
            inner.extend_from_slice(&tb);
        }
        container(RT_SP_CONTAINER, 0, inner)
    }

    /// A cell textbox with plain text (TextHeaderAtom kind 4 = Other).
    fn cell_textbox(text: &str) -> Vec<u8> {
        client_textbox(4, text_chars_atom(text))
    }

    /// The group header SpContainer (OfficeArtSpgr bounds + group Fsp).
    fn group_header_sp() -> Vec<u8> {
        let mut inner = Vec::new();
        rec_header(&mut inner, 1, 0, 0xF009, 16); // OfficeArtSpgr
        inner.extend_from_slice(&[0; 16]); // rcgBounds
        inner.extend_from_slice(&fsp(0)); // the group shape itself
        container(RT_SP_CONTAINER, 0, inner)
    }

    /// Wrap cell shapes in an OfficeArtSpgrContainer (a shape group).
    fn shape_group(cells: Vec<Vec<u8>>) -> Vec<u8> {
        let mut inner = group_header_sp();
        for c in cells {
            inner.extend_from_slice(&c);
        }
        container(RT_SPGR_CONTAINER, 0, inner)
    }

    /// The fill COLORREF used across the table fixtures (literal, r=EE g=FF b=C0).
    const CELL_FILL: (u16, u32) = (0x0181, 0x00C0_FFEE);

    /// A 2x2 table group; column edges x = 800/2000/3200, row edges
    /// y = 400/1120/1840 (master units; /8 = points). `order` scrambles the
    /// file order of the cells to prove placement is geometric.
    fn table_group_2x2(scramble: bool) -> Vec<u8> {
        let mut cells = vec![
            table_cell(800, 400, 2000, 1120, Some(cell_textbox("A1")), &[CELL_FILL]),
            table_cell(
                2000,
                400,
                3200,
                1120,
                Some(cell_textbox("B1")),
                &[CELL_FILL],
            ),
            table_cell(
                800,
                1120,
                2000,
                1840,
                Some(cell_textbox("A2")),
                &[CELL_FILL],
            ),
            table_cell(
                2000,
                1120,
                3200,
                1840,
                Some(cell_textbox("B2")),
                &[CELL_FILL],
            ),
        ];
        if scramble {
            cells.swap(0, 3);
            cells.swap(1, 2);
        }
        shape_group(cells)
    }

    /// Find the first native table in a slide's shape blocks.
    fn slide_table(slide: &Slide) -> Option<&crate::model::Table> {
        slide.shapes.iter().find_map(|b| match &b.kind {
            BlockKind::Table(t) => Some(t),
            _ => None,
        })
    }

    #[test]
    fn table_group_is_reconstructed_as_native_table() {
        let bytes = build_ppt(&[(2, 256, table_group_2x2(false))], &[]);
        let doc = ppt_to_model(&bytes).expect("table slide must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1);
        let block = slides[0]
            .shapes
            .iter()
            .find(|b| matches!(b.kind, BlockKind::Table(_)))
            .expect("a native table block");
        assert_eq!(
            block.frame,
            Some(Rect::new(100.0, 50.0, 300.0, 180.0)),
            "table frame = union of the cell anchors, in points"
        );
        let BlockKind::Table(table) = &block.kind else {
            unreachable!()
        };
        assert_eq!(table.col_widths, vec![150.0, 150.0], "two 150pt columns");
        assert_eq!(table.rows.len(), 2, "two rows");
        assert_eq!(table.rows[0].height, Some(90.0));
        assert_eq!(table.rows[1].height, Some(90.0));
        assert_eq!(table.rows[0].cells.len(), 2);
        assert_eq!(table.rows[1].cells.len(), 2);
        assert!(blocks_text(&table.rows[0].cells[0].blocks).contains("A1"));
        assert!(blocks_text(&table.rows[0].cells[1].blocks).contains("B1"));
        assert!(blocks_text(&table.rows[1].cells[0].blocks).contains("A2"));
        assert!(blocks_text(&table.rows[1].cells[1].blocks).contains("B2"));
        // The cell fill becomes the cell shading.
        let expect_fill = colorref_to_rgb(CELL_FILL.1, None);
        assert_eq!(table.rows[0].cells[0].shading, expect_fill);
        assert_eq!(table.rows[1].cells[1].shading, expect_fill);
    }

    #[test]
    fn table_cells_are_placed_by_geometry_not_file_order() {
        let bytes = build_ppt(&[(2, 256, table_group_2x2(true))], &[]);
        let doc = ppt_to_model(&bytes).expect("table slide must parse");
        let slides = collect_slides(&doc);
        let table = slide_table(&slides[0]).expect("a native table");
        assert!(blocks_text(&table.rows[0].cells[0].blocks).contains("A1"));
        assert!(blocks_text(&table.rows[0].cells[1].blocks).contains("B1"));
        assert!(blocks_text(&table.rows[1].cells[0].blocks).contains("A2"));
        assert!(blocks_text(&table.rows[1].cells[1].blocks).contains("B2"));
    }

    #[test]
    fn table_cells_leave_no_shape_or_placeholder_duplicates() {
        let bytes = build_ppt(&[(2, 256, table_group_2x2(false))], &[]);
        let doc = ppt_to_model(&bytes).expect("table slide must parse");
        let slides = collect_slides(&doc);
        let slide = &slides[0];
        assert_eq!(
            slide.shapes.len(),
            1,
            "only the table block remains — the four cell rectangles are gone"
        );
        assert!(matches!(slide.shapes[0].kind, BlockKind::Table(_)));
        let text = slide_text(slide);
        for cell in ["A1", "B1", "A2", "B2"] {
            assert!(
                !text.contains(cell),
                "cell text {cell} must not leak into placeholders: {text}"
            );
        }
    }

    /// A `StyleTextPropAtom` marking the whole text bold (single runs).
    fn style_atom_bold(text_len: usize) -> Vec<u8> {
        let count = (text_len + 1) as u32; // runs cover the trailing ¶ mark
        let mut body = Vec::new();
        body.extend_from_slice(&count.to_le_bytes()); // paragraph run count
        body.extend_from_slice(&0u32.to_le_bytes()); // PFMasks: none
        body.extend_from_slice(&count.to_le_bytes()); // character run count
        body.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // CFMasks.styleFlags
        body.extend_from_slice(&0x0001u16.to_le_bytes()); // bold
        let mut r = Vec::new();
        rec_header(&mut r, 0, 0, RT_STYLE_TEXT_PROP_ATOM, body.len() as u32);
        r.extend_from_slice(&body);
        r
    }

    #[test]
    fn table_cell_styles_and_borders_survive() {
        let stroke = (0x01C0, 0x0000_8000u32); // literal green-ish line colour
        let width = (0x01CB, 25_400u32); // 2pt in EMU
        let styled = styled_client_textbox(4, text_chars_atom("A1"), style_atom_bold(2));
        let group = shape_group(vec![
            table_cell(
                800,
                400,
                2000,
                1120,
                Some(styled),
                &[CELL_FILL, stroke, width],
            ),
            table_cell(
                2000,
                400,
                3200,
                1120,
                Some(cell_textbox("B1")),
                &[CELL_FILL],
            ),
            table_cell(
                800,
                1120,
                2000,
                1840,
                Some(cell_textbox("A2")),
                &[CELL_FILL],
            ),
            table_cell(
                2000,
                1120,
                3200,
                1840,
                Some(cell_textbox("B2")),
                &[CELL_FILL],
            ),
        ]);
        let bytes = build_ppt(&[(2, 256, group)], &[]);
        let doc = ppt_to_model(&bytes).expect("table slide must parse");
        let slides = collect_slides(&doc);
        let table = slide_table(&slides[0]).expect("a native table");
        let cell = &table.rows[0].cells[0];
        // Character style (bold) survives inside the cell's paragraph runs.
        let BlockKind::Paragraph(p) = &cell.blocks[0].kind else {
            panic!("cell content must stay paragraphs");
        };
        let Some(Inline::Run(run)) = p.runs.first() else {
            panic!("a styled run");
        };
        assert!(run.style.bold, "bold from StyleTextPropAtom");
        // The cell's line colour/width becomes per-cell borders on all sides.
        let stroke_rgb = colorref_to_rgb(stroke.1, None).expect("literal colour");
        for side in &cell.borders {
            let border = side.as_ref().expect("every side bordered");
            assert_eq!(border.width_pt, 2.0);
            assert_eq!(border.color, stroke_rgb);
        }
        // An unstroked cell declares no border regime of its own.
        assert!(!table.rows[0].cells[1].has_borders());
    }

    #[test]
    fn non_tiling_group_falls_back_to_shapes_and_text() {
        // Four rectangles, but the last is shifted: the cells no longer tile a
        // complete grid, so the group must NOT become a table — the historical
        // shapes + text-placeholders behaviour applies instead.
        let group = shape_group(vec![
            table_cell(800, 400, 2000, 1120, Some(cell_textbox("A1")), &[CELL_FILL]),
            table_cell(
                2000,
                400,
                3200,
                1120,
                Some(cell_textbox("B1")),
                &[CELL_FILL],
            ),
            table_cell(
                800,
                1120,
                2000,
                1840,
                Some(cell_textbox("A2")),
                &[CELL_FILL],
            ),
            table_cell(
                2040,
                1120,
                3240,
                1840,
                Some(cell_textbox("B2")),
                &[CELL_FILL],
            ),
        ]);
        let bytes = build_ppt(&[(2, 256, group)], &[]);
        let doc = ppt_to_model(&bytes).expect("slide must parse");
        let slides = collect_slides(&doc);
        assert!(slide_table(&slides[0]).is_none(), "no native table");
        let text = slide_text(&slides[0]);
        for cell in ["A1", "B1", "A2", "B2"] {
            assert!(text.contains(cell), "cell text kept as placeholder: {cell}");
        }
    }

    #[test]
    fn undersized_group_is_not_a_table() {
        // Only two aligned cells: below the 4-cell minimum, stays shapes+text.
        let group = shape_group(vec![
            table_cell(800, 400, 2000, 1120, Some(cell_textbox("L")), &[CELL_FILL]),
            table_cell(2000, 400, 3200, 1120, Some(cell_textbox("R")), &[CELL_FILL]),
        ]);
        let bytes = build_ppt(&[(2, 256, group)], &[]);
        let doc = ppt_to_model(&bytes).expect("slide must parse");
        let slides = collect_slides(&doc);
        assert!(slide_table(&slides[0]).is_none(), "2 cells ⇒ no table");
        assert!(slide_text(&slides[0]).contains("L"));
    }

    #[test]
    fn table_coexists_with_title_notes_and_master_text() {
        let mut sp = sp_with_text(0, text_bytes_atom("Deck Title"));
        sp.extend_from_slice(&table_group_2x2(false));
        let notes_sp = sp_with_text(2, text_bytes_atom("note body"));
        let master = sp_with_text(8, text_chars_atom("MASQUE"));
        let doc_stream =
            build_doc_stream_with_master(&[(4, 256, sp)], &[(5, 256, notes_sp)], Some((2, master)));
        let bytes = build_ppt_cfb(
            &current_user_stream(doc_stream.offset_user_edit),
            &doc_stream.bytes,
        );
        let doc = ppt_to_model(&bytes).expect("deck must parse");
        let slides = collect_slides(&doc);
        assert_eq!(slides.len(), 1);
        // The table is there, positioned, and the rest of the deck survived.
        assert!(slide_table(&slides[0]).is_some(), "table present");
        let text = slide_text(&slides[0]);
        assert!(text.contains("Deck Title"), "title kept");
        assert!(text.contains("MASQUE"), "master text kept");
        let notes = slides[0].notes.as_ref().expect("notes kept");
        assert!(blocks_text(notes).contains("note body"));
    }

    #[test]
    fn truncated_table_input_never_panics() {
        let bytes = build_ppt(&[(2, 256, table_group_2x2(false))], &[]);
        for cut in [
            16,
            600,
            bytes.len() / 4,
            bytes.len() / 2,
            bytes.len().saturating_sub(16),
        ] {
            let cut = cut.min(bytes.len());
            let _ = ppt_to_model(&bytes[..cut]);
        }
    }
}
