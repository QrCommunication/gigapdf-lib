# Changelog

All notable changes to **gigapdf-lib** (the Rust engine + the
`@qrcommunication/gigapdf-lib` TypeScript SDK) are documented here. The format
follows [Keep a Changelog](https://keepachangelog.com/) and the project adheres
to [Semantic Versioning](https://semver.org/).

The per-release SDK detail also lives in [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md).

## [0.127.65] - 2027-01-02

### Fixed

- `DeviceGray`/`DeviceRgb` (and the `ICCBased` `/N` fallback in
  `device_by_n`) clamp each component to `[0, 1]` in `to_rgb_f`, as
  `DeviceCmyk`/`Lab`/`CalGray`/`CalRgb` already did, so an out-of-range
  component saturates instead of leaking past the documented `0..=1`
  float contract (masked by `to_byte`'s final clamp, but visible to
  callers storing the floats directly).

## [0.127.64] - 2027-01-02

### Fixed

- `sample_function_rgb`'s 4-output (CMYK) arity fallback clamps each
  component to `[0, 1]` before the `(1 − c) · (1 − k)` product (as
  `colorspace::cmyk` and `render::cmyk_to_rgb` already did), so an
  out-of-range component saturates instead of extrapolating past the
  endpoint.

## [0.127.63] - 2027-01-02

### Fixed

- `ColorSpace::DeviceCmyk` clamps each component to `[0, 1]` before the
  subtractive conversion (as `render::cmyk_to_rgb` already did), so an
  out-of-range component saturates instead of extrapolating the product
  `(1 − c) · (1 − k)` past the endpoint.

## [0.127.62] - 2027-01-02

### Fixed

- Mesh shadings honour `/BitsPerComponent` up to 32 (was capped at 16),
  so 24/32-bit mesh colour components decode with the correct stride
  instead of dropping the whole shading.

## [Unreleased]

### Fixed

- **Two words that meet inside a cell stay two words.** A number that meets a
  right-to-left word inside one cell is drawn so close that a reader of the
  *rendered* sheet — a `pdftotext` extraction, an index, a diff — reads
  `513637595תחילת` as a single word. No column width, indent, padding or
  ordinary space separates the two runs; measured on the bulletin de paie, only
  a wider one does (an en space leaves 35 glued tokens, an em space 29, an
  ideographic space 13, a forced line break 7). The single space at a direction
  boundary is therefore written as an ideographic space, in the render layout
  only — a cell that does not mix directions is untouched, a gap the source
  already left wide is left alone, and CSV is unaffected. Measured after a
  LibreOffice render: bulletin de paie XLSX **73,0 % → 71,4 % → 86,6 %** of the
  words (37 → 13 glued tokens, characters 100,0 % throughout), ODS 72,2 % →
  71,7 % → **82,6 %**; teum-mass XLSX 84,1 % → 85,0 % → **86,0 %**, ODS 84,6 % →
  85,5 % → **86,4 %**. The dossier d'inscription and pitch-deck workbooks are
  byte-identical to the previous build.
- **Measurement tools for the spreadsheet exports, under `tools/sheets/`**:
  `glued_check.py` (does a glued token span two cells? must stay at zero),
  `words_present.py` (is any source word absent from the render?),
  `reader_check.py` (does LibreOffice itself, not poppler, read the words
  apart?) and `absent_words.py` (how many source words are really absent, once
  the tokens the source extraction itself glues are counted as held).

## [0.127.61] - 2027-01-02

### Fixed

- **Exponential (type-2) functions default missing `/C1` components to
  1.0.** Per spec §7.10.3, a `/C1` array shorter than `/C0` pads with `1.0`;
  the code padded with `0.0`, so a 3-output function with `/C1 [1]` reached
  `(1, 0, 0)` (red) instead of `(1, 1, 1)` (white) at `t=1`.

## [0.127.60] - 2027-01-02

### Fixed

- **Exponential (type-2) functions reject non-positive `/N`.** `/N` must be
  > 0 (spec); a negative `/N` made `0.0.powf(-1)` = `inf` at `t=0` and
  painted the whole ramp white. Non-finite or non-positive `/N` now
  falls back to `1.0` (linear).

## [0.127.59] - 2027-01-02

### Fixed

- **Images honour `/BitsPerComponent` up to 32.** The image decode path
  clamped `/BitsPerComponent` to `1..=16` (and `read_bits`/`max_val` to
  31), so a 24/32-bit image was read with a 16-bit stride and came out
  garbled. All clamps now go to 32, the PDF maximum: `document.rs` image
  decode, `read_bits`, `sample_pixel_rgb`, inline-image length
  (`content/mod.rs`), and the JPX packing width (`filters/jpx.rs`).
  Covered by a 32-bit DeviceGray test (0.5 → mid gray, 1.0 → white).

## [0.127.58] - 2027-01-02

### Fixed

- **Type-1 shading representative colour now uses the grid centre.**
  `shading_representative_color_f` took `func_grid[len / 2]`, which in
  row-major order is column 0 of the middle row (the left edge, x≈0), not the
  centre. It now indexes `(grid_h / 2) * grid_w + grid_w / 2` with bounds
  validation, so a 2-D gradient's stand-in colour is sampled at the domain
  midpoint.

## [0.127.57] - 2027-01-02

### Fixed

- **Free-form mesh flag 1 shares the first two vertices.** `decode_free_form`
  built the flag-1 triangle from `(vb, vc)`; ISO 32000-1 Table 84 says flag 1
  reuses the previous triangle's first two vertices `(va, vb)`, flag 2 the
  first and third `(va, vc)`. The flag-1 triangle now reuses `(va, vb)`.

## [0.127.56] - 2027-01-02

### Fixed

- **CMYK→RGB conversion clamps each component to `[0, 1]` before converting.**
  `cmyk_to_rgb` (used by the `K`/`k` operators and the CMYK fallback of
  `resolve_set_color`) did not clamp, unlike `rgb`/`gray`: an out-of-range
  component (e.g. `c = 1.5`) pushed a channel negative, and the `as u8` cast
  wrapped it (`-127.5 → 129`) instead of saturating to 0.

## [0.127.55] - 2027-01-02

### Fixed

- **JPEG segment headers are bounds-checked before indexing.** `decode_jpeg`
  trusted each segment's declared length: a DHT whose counts ran past the
  buffer panicked on `data[o..o + 16]`, a DQT/SOS/DRI/DAC/COM length
  overrunning the buffer indexed past the end, and an SOS `Ns` larger than
  the header allowed walked past the segment. With `panic = "abort"` any
  such panic killed the whole page render. Every segment now validates
  `l >= 2` and `pos + l <= data.len()` (plus per-table `o + 16` / `o + count`
  / `o + need` and the SOS `Ns` header size) and returns `None` instead.

## [0.127.54] - 2027-01-02

### Fixed

- **Lattice mesh rows grow incrementally instead of pre-allocating
  `/VerticesPerRow`.** `decode_lattice` allocated
  `Vec::with_capacity(vpr)` before reading a single vertex, so a hostile
  or malformed `/VerticesPerRow` (e.g. `i64::MAX`) panicked on capacity
  overflow or allocated unbounded memory. The row now grows as vertices
  are read, so memory stays bounded by the stream actually present.

## [0.127.53] - 2027-01-02

### Fixed

- **Sampled functions validate `/BitsPerSample` before shifting.** A
  negative value panicked `1u64 << bps` (debug builds) and `0` divided by
  a zero max in both the 1-D and multi-input sampled-function paths.
  Values outside `1..=32` now bail to empty, falling back to the
  shading's background instead of crashing the render.

## [0.127.52] - 2027-01-01

### Fixed

- **Mesh `BitReader` clamps read width to 32 bits.** `read()` accumulated
  into a `u32` without bounding `n`; a `/BitsPerCoordinate` above 32
  silently dropped the high bits. Widths are now clamped to 32 (the
  spec's maximum).

## [0.127.51] - 2027-01-01

### Fixed

- **Coons/tensor patches reject flags > 3.** `decode_patches` treated any
  non-zero flag as a shared-edge patch; only `0..=3` are defined (ISO
  32000-1 Tables 85/86). An invalid flag now bails instead of
  desynchronising the patch stream.

## [0.127.50] - 2027-01-01

### Fixed

- **Free-form mesh triangles verify their vertex flags.** `decode_free_form`
  read the two vertices following a flag-0 triangle without checking their
  flags; a non-zero flag there desynchronised the stream and produced a
  malformed triangle. The flags are now verified and the decode bails on a
  mismatch.

## [0.127.49] - 2027-01-01

### Fixed

- **Axial/radial shadings without `/Function` paint `/Background`.**
  `read_shading` built a black ramp when `/Function` was absent; ISO
  32000-1 §8.7.4.5.3 defines `/Background` as the colour used in that
  case. It is now resolved through the shading's `/ColorSpace` (default
  `DeviceRGB`), falling back to black. Covered by a test with
  `/Background [1 0 0]`.

## [0.127.48] - 2027-01-01

### Fixed

- **Type-0 sampled functions clamp outputs to `/Range` after `/Decode`.**
  `eval_sampled_function` and `eval_sampled_function_multi` applied
  `/Decode` without clamping, so a `/Decode` pair wider than `/Range`
  extrapolated past it. Both paths now clamp, matching the type-2 and
  type-4 behaviour. Covered by a test with `/Range [0 0.5]` and
  `/Decode [0 2]`.

### Changed

- **Workspace formatted with `rustfmt`.** `cargo fmt --check` failed on 79
  files (examples, tests, sources); the whole workspace is now
  `rustfmt`-clean. Pure whitespace/line-break churn, no logic change.

## [0.127.47] - 2027-01-01

### Fixed

- **Type-0 sampled functions honour `/Encode`.** `eval_sampled_function`
  mapped the domain linearly onto the sample table and ignored `/Encode`;
  it now maps through the `/Encode` pair (default `0..n-1`), matching
  `eval_sampled_function_multi`. Covered by a new test with an inverted
  `/Encode [1 0]` (no `/Decode`), complementing the existing `/Decode`
  test and the type-3 stitching test.

## [0.127.46] - 2027-01-01

### Fixed

- **Shading functions honour `/Range`, `/Decode` and `/ColorSpace`.** Type-2
  (exponential) functions now clamp each output to its `/Range` pair instead of
  extrapolating past `C0`/`C1`; type-0 (sampled) functions apply `/Decode`
  instead of assuming the sample already lies in `/Range`; type-4 (PostScript)
  functions clamp inputs to `/Domain` before running, and `eval_function` now
  dispatches type 4 (previously only the multi-input path did, so axial/radial
  ramps rendered black). `sample_function_rgb` resolves the function's
  `/ColorSpace` when present instead of guessing from output arity, and
  type-1/mesh shadings fall back to the `/Function`'s `/ColorSpace`, then
  `DeviceRGB`, when the shading itself declares none.

## [0.127.45] - 2027-01-01

### Added

- **`composer.json` for Packagist** (`qrcommunication/gigapdf-lib`): the
  Rust/WASM engine is now discoverable from PHP consumers via
  `composer require qrcommunication/gigapdf-lib`. The package is metadata-only
  (no PHP code): it pins the release and points at the Rust crates plus the
  `@qrcommunication/gigapdf-lib` npm SDK.

## [0.127.44] - 2026-12-24

### Fixed

- **XLSX pagination now works in two axes.** The dominant absolute canvas is
  detected from the drawing rectangles, the no-wrap text is measured per sheet and
  combined with them, and a tile is only materialised when it intersects content
  horizontally **and** vertically — so no empty block is ever produced.
  `pitch.xlsx` now produces 28/28 pages, with its titles landing on the same pages
  as the reference, while `dossier.xlsx` is byte-identical to before. No matched
  word lost and no median error worsened across the 27-container corpus.

## [0.127.43] - 2026-12-24

### Fixed

- **A right-to-left spreadsheet row without an explicit height is measured from
  its content** instead of taking the fixed Latin row height: a row mixing Hebrew
  and digits needs the height of the fallback faces. `line-height` is now
  propagated to the `<td>`, because setting it on the `<tr>` never reached the
  engine's cells. The median error on `teum.xlsx` goes from 39,13 to **18,68 pt**,
  better than the 35,92 pt it had before this work, with no matched word lost and
  no median worsened anywhere in the 27-container corpus.

## [0.127.42] - 2026-12-24

### Fixed

- **An absolute-positioned XLSX image is no longer also written into its cell.**
  The image inflated the first row to 540 pt and pushed its bottom-aligned text
  ~535 pt down the page: `pitch.xlsx` goes from 102/257 to **254/257** matched
  words, with a median error of 434,01 → **6,72 pt**.
- **The spreadsheet grid and its horizontal pagination match the reference.** The
  default column is 47,2047 pt and the default row 13,778 pt (measured against
  LibreOffice), the generic HTML margin is gone, the grid extends to the right
  edge of the absolute images, and each image is clipped to its horizontal block.
- **An ODT frame no longer drops its paragraph style**: `text:p/@text:style-name`
  is applied, so a fragment declared at 30,6 pt is no longer rendered at 11 pt.
  `pitch.odt` goes from 597/802 to **800/802** words, with a p95 of 146,67 →
  **4,52 pt**.

## [0.127.41] - 2026-12-24

### Fixed

- **The UAX#9 bidi permutation survives the paint pipeline.** After the layout's
  reordering, splitting a fragment per font face let the writer reverse each RTL
  sub-run separately, losing the permutation of the whole fragment; and in
  `white-space:nowrap` a span holding only a space was dropped before the
  algorithm ran. Measured against Chrome on 14 cases, with and without
  `dir="rtl"`: the words Chrome renders but the engine lost go from 52 to 7 on
  `dossier-html` and from 11 to 7 on `teum-html`, with no regression on the other
  17 cases. The upstream permutation itself was already correct — 24 000 random
  Hebrew/digit/Latin cases show zero divergence with ICU.

## [0.127.40] - 2026-12-24

### Fixed

- **Two words that meet inside a spreadsheet cell stay two words.** A number
  meeting a right-to-left word inside one cell was drawn so close that a reader
  of the *rendered* sheet read them as one. The single space at a direction
  boundary is now written as an ideographic space: 13 glued tokens instead of 37
  on the pay slip, and 0 between cells everywhere.
- **A mixed Hebrew line is re-read by a Latin recognizer only where its digits
  are.** Lines are segmented into 8-connected components, grouped by gaps, and the
  digit-compatible zones are re-read and re-injected monotonically: the digits
  read on teum-mass go from 0,5312 to 0,6250, with no Hebrew word lost and six new
  segmentation/fusion tests.

## [0.127.39] - 2026-12-23

### Fixed

- **A simple font with a MacRoman subset and no `/ToUnicode` is read through its
  raw glyph codes**, as the rasteriser already did, instead of translating
  Unicode → MacRoman before the glyph lookup: the registration file's dot leaders
  no longer come out as `$`.
- **Text covered by an opaque shape no longer reappears on top of it.** Occluded
  runs, `Tr 3/7` runs and zero-alpha runs are emitted before the background image,
  so they stay invisible but extractible, and a partially occluded run restores
  its visible ink from the paint prefix that ends at the cover. The cover no
  longer overprints « École Or Atorah-Aviv » or « 2025/2026 ».
- **Arbitrarily rotated text stays extractible** instead of living only in the
  background image: the cover's phone number, email and circular stamp are now
  recovered by `pdftotext`.

Measured on the 21-page registration file: 96,7 % → **98,76 %** matched words,
with pages 2–21 at 99,63 % and a median error of 0,13 pt.

### Added

- The SC/TC/KR fallback is now **measured** with real Noto Sans SC/TC/KR subsets
  (SIL OFL, from the official `google/fonts` variable TTFs): 3/3 words each, no
  tofu, embedded as CID TrueType with `/ToUnicode`. The Japanese/Arabic corpus
  stays at 13/13 words.

## [0.127.38] - 2026-12-23

### Added

- **`HtmlRenderOptions.fitToPage` and `fitMinScale`**, forwarded through
  `htmlRenderWith()` and `htmlToPdf()` via the new `gp_html_render_opts_ex` ABI
  entry. The engine could already scale an overflowing document the way a
  browser's print does; the option was simply not reachable from the SDK.
  Defaults are unchanged: without these properties the historical
  `gp_html_render_opts` call is used and the output is byte-identical.
- **`uncoveredGlyphs(html, fonts)` and `gp_html_uncovered_glyphs`** — list the
  characters no available face carries, as a sorted, deduplicated JSON array,
  instead of losing them silently.

## [0.127.37] - 2026-12-23

### Fixed

- **The PAdES-B-T flow now signs incrementally too.** A second signature is
  appended as an incremental update, so the first signature's `/ByteRange` still
  covers its original revision instead of being invalidated. Measured with
  `gp_verify_signatures` on both signers: byte range, digest and signature all
  valid, the prefix unchanged, and the second signature covering the whole file.
- **An ODT page-anchored background survives past the first page.** The
  fixed-layout page walk never marked the page as opened, so no explicit page
  break was emitted after the first page and the following absolute images were
  painted about 540 cm off-page and clipped. `pitch.odt` now produces 14/14 pages
  with a pixel MAE of 8,97 instead of 182,89.
- **A merged XLSX cell that spans a page boundary repeats its anchor**, absolute
  drawings are positioned on their sheet, and the positioned text boxes of a
  legacy `.doc` are restored.

## [0.127.36] - 2026-12-23

### Added

- **Annotations whose appearance is synthesised by the reader are now drawn and
  baked**, so a flattened document renders identically to the original.

### Fixed

- **A tagged PDF keeps its structure through page operations.** Extraction and
  deletion prune the `/StructElem`, `/MCR`, `/OBJR` and `/ParentTree` entries of
  the removed pages; copying and repeated extraction duplicate the structure with
  fresh `/StructParents` keys, including `/StructParent` on annotations; merging
  imports a source tree into an untagged base, concatenates two tagged trees and
  remaps references and keys, including for a subset of pages.
- **Duplicating a page no longer lets it overwrite its first annotation** — the
  page object is reserved before the annotations'.
- **Empty `q Q` widget appearances with a `/BBox [0 0 0 0]` are now baked** instead
  of keeping those widgets alive indefinitely.
- **Compression detects the filters after dereferencing `/Contents`**, including a
  direct stream or an array of streams. A document that used to grow from 669 to
  74 555 bytes now compresses correctly, and watermarking 359 pages produces
  5,56 MB instead of a documented 25,4 MB regression, with `qpdf --check` clean.

## [0.127.35] - 2026-12-23

### Fixed

- **The flowing DOCX no longer combines absolute PDF indents with a column
  layout.** LibreOffice moved those paragraphs between columns and cut them at
  the page edge, sometimes in the middle of a word. `pitch-deck` goes from 88,1 %
  to **100 %** of its words rendered, and from 92,9 % to 100 % of its characters;
  the fixed-layout export is unchanged (99,7 % of words, median error 0,12 pt).
- **Annotation values are editable in the fixed-layout exports** instead of being
  painted only into the page background. The background is now produced without
  the annotation text (its non-text ink is kept) and the values are emitted once
  as positioned text: `with-forms.pdf` carries `John Doe` exactly once, and pages
  2, 3 and 4 of the registration file carry 100 % of their characters in both the
  XML and the rendered PDF.

## [0.127.34] - 2026-12-23

### Added

- **`fit_to_page` now applies to the model-driven paths too** (`pdf_from_model_rich`
  and `flow_to_pdf`): content wider than the sheet is scaled down the way a
  browser's print does, instead of losing the overflow. Measured: `dossier-md`
  goes from 35,2 % to 61,0 % matched words with 4 → 0 lost and 8 → 0 cut, and
  `dossier-csv` from 13,8 % to 54,7 % with 19 → 3 cut. A document that already
  fits stays byte-identical.
- **`RenderOptions::fit_min_scale`** lets a caller lower the browser's 2/3 floor
  (the default is unchanged). On a deck that needs 0,50 the recall goes from
  0,9425 to 0,9968.

### Fixed

- **A collapsed table border no longer counts twice.** With
  `border-collapse: collapse` a boundary between two rows costs one border, not
  two: the engine's line pitch was 23,0 pt where Chrome uses 20,2 pt.

## [0.127.33] - 2026-12-23

### Fixed

- **A spreadsheet prints on the page a spreadsheet application would choose.**
  XLSX `<pageSetup>` paper sizes (ECMA-376 `ST_PaperSize`) and margins are
  honoured, with A4 portrait as the default instead of a landscape "tabular"
  page: the same sheet used to come out as 44 pages instead of 188, with every
  word ~140 pt off.
- **A workbook keeps its horizontal pagination, its `nowrap` default and its
  merged cells.** Column blocks paginate across pages, `wrapText="1"` and
  `fo:wrap-option="wrap"` are respected, ODS `number-columns-spanned` and the
  covered cells are aligned, and drawings and charts are included in the used
  grid, even past the last cell.
- **`letter-spacing` paints simple scripts glyph by glyph at the measured
  positions**, and the width of a text decoration now includes the tracking;
  complex scripts keep going through the shaper.

Measured on the real corpus, at common pages: the pay slip goes from 41,0 % to
54,5 % matched words with a median error of 96,13 → 13,03 pt, `arc.pptx` from
1232/1438 to 1430/1438, `bulletin.pptx` is restored to 378/378, and
`pitch.pptx` reaches 801/801. No container loses matched words.


## [0.127.32] - 2026-12-23

### Added

- **Script coverage: a run falls back to a family that carries its script, and phase 1 asks for
  it.** The renderer resolved **one** face per style, so a document whose declared family has no
  CJK or Arabic glyph drew `.notdef`/`?` for every character of that script — and
  `needed_fonts()` only reported *declared* families, so a document declaring `sans-serif` asked
  the host for nothing at all and the words were lost. The font catalog now carries a
  **script → family** table (`catalog::SCRIPT_FAMILIES`, `font::script` classifies characters by
  Unicode block); `needed_fonts()` reports the catalog family of every script the text contains
  (Han follows the `lang` attribute: JP / SC / TC / KR); the measurer and the painter walk the
  **same** per-character candidate chain, so a mixed run is drawn exactly as it was measured
  (Latin in the declared family, CJK in the host's script face) instead of being measured on
  `.notdef` advances and painted with another face. Latin, Greek and Cyrillic stay on the bundled
  fallback and are never requested.

- **`uncovered_glyphs(html, fonts)` and an `/Info /GigaPDFUncoveredGlyphs` marker.** When no
  available face carries a character, the loss is no longer silent: phase 2 can list the exact
  characters, and the produced PDF records their code points (`U+XXXX …`) in its `/Info`
  dictionary. A fully covered document is byte-identical to before.

### Fixed

- **Positioned Arabic runs keep their visual order and full source text.** Runs carrying GPOS
  offsets are mirrored geometrically instead of being emitted in logical order; baseline glyphs
  stay grouped for bidi-aware readers, shaping clusters restore the source `/ToUnicode` entries,
  and `/ActualText` keeps a word whole across separately positioned marks.

- **`<body>` / `<html>` take part in the cascade, and the initial font size is 16px.** Layout used
  to start at the body's *children* against `Style::default()`, so neither an author rule nor the
  user-agent rule on `body`/`html` ever reached a descendant, and the initial `font-size` was 16pt
  instead of the CSS `medium` = 16px = 12pt. A document that sized nothing therefore rendered a
  third larger than a browser's — an 18-page report came out as 32. The root element is laid out
  as a real block now (its margin, padding, max-width and background shape the page), the initial
  size is 12pt, and an `em`/`%` `font-size` resolves against the **inherited** size instead of the
  element's own user-agent size. Measured against Chrome on an authored flow corpus: the
  18-page/32-page pagination gap closes.

- **A face the document never declared no longer shadows the engine's generic default.** The
  per-character chain prefers a declared family, then the catalog family for the character's
  script, then the bundled substitutes; "any provided face at all" is the last band, so a host
  that supplies only a CJK face for a `sans-serif` document no longer has its Latin text set in
  the CJK face.

## [0.127.31] - 2026-12-23

### Added

- **`rtfToPdfBytes(Uint8Array)` and the `gp_rtf_to_pdf_bytes` ABI entry** — turn
  an RTF file into PDF from its raw bytes instead of decoding it as UTF-8 first.
  A `\binN` payload holds arbitrary bytes: decoding corrupted the payload and
  shifted every offset after it, losing the rest of the document. Measured on a
  16-byte payload carrying non-UTF-8 bytes, `{`, `}`, a fake `\par` and a
  `}}XXXX` decoy: the byte entry skips exactly those 16 bytes, keeps the
  following text intact and leaks none of the payload into the PDF.
- **Host-provided fallback fonts** are honoured by the conversion path, so a host
  can supply the face a document needs instead of relying on the bundled set.

### Fixed

- **The shared-object hint table is anchored on the shared object section
  (part 8), not on the first page.** Header items 1/2 named `part6[0]` and an
  offset computed as if part 8 followed part 6 — but the other pages' private
  objects (part 7) sit between them — so a strict reader recomputing the table
  rejected it. Measured against `qpdf --linearize` on the same document
  (`qpdf --check` is the oracle): every other field already matched
  (`nobjects`, `page_len`, `nshared`, the per-page identifiers and the group
  lengths); only these two differed. `pitch-deck.pdf` now passes `qpdf --check`
  with **zero warnings** (it used to report four shared-table mismatches), and the
  shared-object regression test is no longer ignored.

- **A page no longer inherits its `/MediaBox` (or `/Resources`, `/CropBox`,
  `/Rotate`) from a page-tree node that lives in part 9.** A linearized file must
  let a viewer render page 1 from the first-page section alone; an attribute left
  on a `/Pages` node only arrives with the rest of the file, which qpdf's
  linearization check rejects (*"optimize detected an inheritable attribute when
  called in no-change mode"*). The inheritable attributes are now pushed down onto
  the page leaves before the partition. The 21-page registration file — whose
  `/Pages` root carries the `/MediaBox` — now passes `qpdf --check` with **zero
  warnings**; pitch-deck, teum-mass and the pay slip were already clean.

- **A malformed workbook range no longer underflows the cell collector.**
  `collect_ref_cells` computed `r1 - r0 + 1` on the caller-supplied bounds, so an
  inverted range (`A9:A1`) or a hostile `usize::MAX` bound panicked with
  *attempt to subtract with overflow* — an abort in a release WASM build. An
  inverted range now selects nothing and an unbounded span is refused (`None`),
  exactly as the function's contract already promised.

- **LZW decoding can no longer index out of bounds**, whatever the stream: the
  two table look-ups that used the previous code now resolve through checked
  accesses and report `invalid LZW code`. The invariant that made them safe is
  now enforced locally instead of globally (a boundary + 4 000-stream sweep
  proves it: `filters::lzw::tests::malformed_streams_never_panic`).

- **Malformed JBIG2 input can no longer panic or force an unbounded bitmap
  allocation.** Custom Huffman range/prefix lengths above 32 bits and
  oversubscribed prefix trees are rejected (`RANGELEN=64` previously overflowed a
  shift; a 255-bit prefix overflowed the decoder's length counter). Bitmap
  geometry is now limited to 67 108 864 pixels with checked multiplication,
  including striped-page growth and refinement dimensions. A declared
  1 048 576-square page previously tried to allocate 1 099 511 627 776 bytes and
  aborted the process; it now returns an error. A deterministic 4 003-stream
  sweep completes without a panic.

- **The reconstruction keeps the source's words.** An explicit space run is no
  longer dropped (`AVIV` + space + `ATORAH` became `AVIVATORAH`), a real word
  boundary is no longer mistaken for kerning (the join threshold goes from 0,18
  to 0,12 em), a neutral cell in a right-to-left table is read in reading order
  (`2026 / 001` instead of `001/2026`), and letter-spaced Hebrew runs are joined
  back into words. Measured against `pdftotext`: the registration file goes from
  4 750 to 4 782 matched words with 29 → 0 glued tokens, the pay slip from 326 to
  334, teum-mass from 185 to 187, and pitch-deck is unchanged.
## [0.127.30] - 2026-12-23

Everything below shipped after `v0.127.29` was tagged; the long-form write-ups of
the OCR, linearization, RTF and export work sit in the section that follows.

### Fixed

- **Linearization never traps on a dangling reference, and measures the trailer it
  actually writes.** A reference to an object the document does not contain is
  treated as the null it is (ISO 32000-1 §7.3.10) instead of panicking — under
  `panic = "abort"` that panic was a WASM `RuntimeError: unreachable`, which is
  what made `/api/pdf/compress?linearize=true` answer **500** on `pitch-deck.pdf`.
  The first-page trailer is measured with the `/Root` and `/Info` the file really
  carries, so the offsets no longer drift, and an object that only held a stream's
  `/Length` is no longer laid out.
- **RTF keeps its right-to-left flow, renders its comments, falls back per glyph
  and writes `\binN` byte-exactly.**
- **OCR reads a full-width block where it stands, and keeps 3- and 4-column pages
  column by column.** A box crossing a gutter (a title, a banner, a figure) is no
  longer folded into the leftmost column, and boxes much wider than a typical line
  are set aside when looking for the gutter, so a header and a footer can no
  longer hide it and drop the page back to row-major order.
- **A line of pure figures goes to a Latin-script recognizer.** When no candidate
  read its own script the line carries no letter at all, and the Latin-script
  recognizers are the ones trained on digits: measured on a Hebrew payslip, `en`
  reads 86 % of the figures where the Hebrew model reads 31 %. Word recall on the
  two Hebrew pages measured goes from 14.2 % to 14.6 % and from 31.9 % to 32.5 %;
  every other page measured is unchanged.
- **Hebrew training lines are rendered the way a scan shows them**, so image and
  label agree; `check_hebrew_labels.py` now fails when they do not.
- **A page is read column by column**, and a grid of cells (a table, a form) still
  reads row by row.
- **A page range past the end is clamped, and an appearance-less annotation stays
  live.**
- **A real table stays a real grid, a list stays a list, and a column is never
  narrower than the widest word it holds**, so no word is cut in two.

### Added

- **A second signature is appended as an incremental update** instead of
  overwriting the first one.
- **`docs/OCR_ARCHITECTURE.md` §8** records why two readings of a mixed
  right-to-left line are not merged.

### Changed

- **Clippy is clean again under `-D warnings`** — the page-operations audit
  harness, the table border helper, and the HTML painter's dead `face_covers_text`
  helper.

## [0.127.29] - 2026-12-23

### Fixed

- **Linearization no longer traps the WASM host on a document that references an
  object it does not contain.** `map_users` recorded a *user* for every indirect
  reference it met, including a dangling one, so the partition renumbered an
  object that was not there and the writer indexed it
  (`crates/core/src/serialize.rs`, `objects[id]` → `no entry found for key`). With
  the release profile's `panic = "abort"` that panic became a WASM
  `RuntimeError: unreachable` — a host request killed by an engine fault instead
  of a business error. Google Slides exports ship exactly this shape (a catalog
  `/Outlines 2 0 R` with object 2 gone), which is what made
  `/api/pdf/compress?linearize=true` answer **500** on `pitch-deck.pdf`. A
  reference to an undefined object is now treated as the null it is (ISO 32000-1
  §7.3.10): it is never placed, it is written as `null`, and a dead `/Kids` entry
  is dropped rather than emitted as a `null` kid (qpdf rejects the latter). The
  writer also refuses cleanly — `None`, never a panic — when a layout invariant
  cannot hold.

- **The linearized layout no longer drifts on a document whose trailer carries
  `/Info`.** The first-page trailer was measured with a placeholder `/Root` and no
  `/Info`, while the file wrote the real ones, so every offset derived from that
  measurement was short by the `/Info` entry — a `debug_assert` panic in debug
  builds, and **silently corrupt offsets in release** (the assertion is compiled
  out). `teum-mass.pdf`, `Bulletin_de_paie_mars_2026.pdf` and the 21-page
  registration file all panicked on it. The trailer is now measured with the
  values the file carries, and `/Root` names the catalog the writer resolved.

- **An object that only held a stream's `/Length` is no longer laid out.** Slides
  and word-processor exports write `/Length 41 0 R` (90 such objects in
  `pitch-deck.pdf`); the writer emits a direct `/Length`, so those objects end up
  referenced by nobody in the written file — yet they were still counted in their
  page's section, in the hint tables and in `/E`, which a strict reader
  recomputing from the output rejects. They are resolved before the partition and
  dropped.



### Added

- **`Document::to_linearized_strict()` / `to_linearized_strict_with_version()` and
  the `gp_to_linearized_strict` ABI entry** — linearize or report
  `EngineError::Unsupported` (a null pointer across the ABI) instead of silently
  falling back to the plain writer. The SDK's `toLinearized()` / `saveLinearized()`
  now use it and throw a `PDFLinearizeError` (`code:
  "PDF_LINEARIZE_UNSUPPORTED"`) a host can map to a 4xx; `{ fallback: true }`
  restores the previous silent-fallback behaviour.


- **Auto script selection no longer lets an out-of-domain recognizer hijack a page.** Each
  recognizer now reports a probability-scale confidence (a model whose output is not a
  distribution is softmaxed) and only competes when at least half the letters it read belong to
  its own script (`Script` in `REC_MODELS`). Measured on real scans, our Hebrew CRNN — reading
  Latin gibberish at a logit-scale score — used to win every line of a French page and take its
  word recall from 86 % down to 1.5 %. `Line::confidence` / the service's `confidence` field are
  now always a finite probability in `[0, 1]`, as the host contract documents. `REC_MODELS`
  entries carry a fifth `Script` field; `add_rec` / `add_rec_profiled` keep their signature and
  declare `Script::Any` (never gated), `add_rec_scripted` takes the script explicitly.

- **Hebrew OCR text is no longer served reversed.** The shipped Hebrew weights
  (`ronylicha/gigapdf-ocr-hebrew`) already emit logical order, so the manifest's `rtl: true`
  reversal returned visual-order text: 19 of the 51 lines of a real Israeli tax form matched the
  source better reversed. The entry is now `rtl: false` (a model retrained with the visual-order
  labels of `tools/train_hebrew.py` needs `true` again).

- **`toXlsx()` / `toOds()` no longer lose text when the workbook is rendered.**
  The synthesized sheets kept the engine's text but laid it out in a way a suite
  clips: a cell that does not wrap spills past its column and is cut at the
  sheet edge (on the *left* for right-to-left text), a row that pins its height
  cuts the lines its text needs, and a sheet wider than the page is sliced so
  that a merged cell straddling a slice boundary is dropped entirely. Every
  synthesized cell now wraps, no row pins a height, a flowing row spans the
  sheet width, the columns get widths that fit the page and never break a word,
  and a sheet wider than the page asks the suite to scale its print range to
  one page wide. Measured after a LibreOffice render, against the engine's own
  text extraction — words / characters, before → after:

  | document | XLSX | ODS |
  |---|---|---|
  | teum-mass (Hebrew form) | 41,1 % / 49,5 % → **84,1 % / 99,4 %** | 53,7 % / 63,8 % → **84,6 % / 99,8 %** |
  | bulletin de paie | 41,7 % / 61,8 % → **73,0 % / 100,0 %** | 54,2 % / 84,8 % → **72,2 % / 99,5 %** |
  | dossier d'inscription | 52,3 % / 53,7 % → **99,7 % / 100,0 %** | 52,6 % / 58,4 % → **99,5 % / 100,0 %** |
  | pitch-deck | 97,2 % / 97,0 % → **100,0 % / 100,0 %** | 96,6 % / 97,5 % → **100,0 % / 100,0 %** |

  The words the bench still counts as lost are re-tokenised, not missing: two
  adjacent cells are drawn with no gap, so the text read back from the render
  holds `513637595תחילת` where the source had two words. Searched for as
  substrings of the rendered sheet, every word of the source is present except
  the few the source extraction itself glues across runs (`זיכוי4000000`,
  `121110`, `ltablissement`…), which the sheet keeps as separate words, and the
  5 characters spelling `image` on teum-mass — the placeholder the text
  extraction prints for a picture, which every other export format omits too
  (the picture itself ships in the workbook as a drawing). Native
  `Block::Sheet` content (an imported workbook) keeps its own layout.


- **A real table stays a real grid, and a list stays a list.** The Table→Sheet
  and List→Sheet bridges dropped what a reconstructed PDF's tables and lists
  carry: a **row span** produced no merge at all *and* the rows it covers
  shifted left, so their cells landed in the wrong columns; a cell's alignment
  and the table's border were lost, leaving a table with no visible grid; and a
  list item's painted marker was regenerated from the list-wide scheme while a
  **nested sub-list was flattened into its parent's row**, markers and all. Row
  spans now become real two-row merges with the covered rows keeping their grid
  (on the bulletin de paie, 7 merges now span three rows and a row whose first
  column is covered starts in column J instead of A), a cell keeps its alignment
  and the table's border, and every list item is its own row carrying its own
  marker, indented by its nesting level, with a sub-list on its own rows.
- **A column is never narrower than the widest word it holds.** Widths were
  estimated on a flat per-character average, so an upper-case word
  (`RECOMMANDÉS`) did not fit its column and the suite cut it in two — a word
  split in two is a word a search, an index or a diff cannot find. Widths are
  now estimated per glyph, upper case and East Asian wide forms included.

  Measured after a LibreOffice render (words / characters): teum-mass XLSX
  84,1 % / 99,4 % → **85,0 % / 99,4 %**, ODS 84,6 % / 99,8 % → **85,5 % /
  99,8 %**; dossier d'inscription XLSX 99,7 % / 100,0 % unchanged (24 → 20 words
  in excess), ODS 99,5 % / 100,0 % → **99,6 % / 100,0 %**; pitch-deck
  **100,0 % / 100,0 %** both. The bulletin de paie loses 1,6 pt of words
  (73,0 % → 71,4 %, characters still 100,0 %) because correcting the grid put
  three more right-to-left runs on the same line as a number — `pdftotext` reads
  those back glued, and no column width, indent, padding or separator character
  separates them (only a forced line break does, which would break the layout).

- **A page is read column by column.** `reading_order` splits a page into columns when a vertical
  band that almost no box crosses separates groups of comparable size, and forms rows by vertical
  overlap instead of a fixed 10 px bucket. Measured on a real two-column paper, the old
  `(y0 / 10, x0)` order interleaved the columns: 24.7 % of line pairs were out of order and the
  reader switched column 79 times, against 1.0 % and 1 switch after the fix. A grid of cells
  (a table, a form) keeps reading row by row. Three and four columns are read the same way, and a
  box that crosses a gutter (a full-width title, a banner, a figure) is read where it stands —
  the columns above it, the box, then the columns below it — instead of being folded into the
  left column. Full-width blocks no longer hide the gutter they all cross.
- **Reversing a right-to-left line no longer mirrors its numbers and Latin words.** The bidi
  algorithm keeps left-to-right runs in their own order inside a right-to-left line, so the plain
  reversal returned `6202` for `2026` and `65.432,1` for `1,234.56`. `visual_to_logical` restores
  those runs first (UAX#9 W4/W7/N1) and then reverses the line. On Arabic scans the character
  error rate drops from 11.5 % to 8.9 % and from 10.1 % to 7.1 %, word recall from 16.4 % to
  20.9 % and from 26.9 % to 34.3 %.

- **Hebrew training lines are now rendered the way a scan shows them.** The trainer handed the
  rasteriser the already-visual string, so PIL re-ran the bidi algorithm and the image ended up
  showing the glyphs in logical order while the label stayed visual — image and label disagreed,
  and the recognizer had to learn a whole-line reversal instead of reading. The renderer
  (`crates/ocr-rten/tools/hebrew_render.py`) now draws the logical string with `direction="rtl"`,
  and `crates/ocr-rten/tools/check_hebrew_labels.py` fails when image and label disagree (it failed
  5/5 samples before the fix). A retrained model emits visual order and ships an
  `emission_order.txt` next to its weights, which `load_models_dir` reads; the shipped weights keep
  `rtl: false`.

- **A line of pure figures now goes to a Latin-script recognizer.** When no candidate read its own
  script the line carries no letter at all, and the Latin-script recognizers are the ones trained
  on digits: measured on a Hebrew payslip, `en` reads 86 % of the figures where the Hebrew model
  reads 31 %. On the two Hebrew pages measured this lifts word recall from 14.2 % to 14.6 % and
  from 31.9 % to 32.5 %; every other page measured is unchanged.

### Performance

- Publish `ocr-rten-v2`, built with speed optimization and RTen model-file support.
  On the dense 151-line DIETRICH scan, Latin OCR drops from 177.53 s to 6.66 s;
  the complete NDJSON output is identical, including boxes and confidences.

### Fixed

- **A protected PDF is readable again by every other reader.** A raw carriage
  return inside `/O`, `/U`, `/OE`, `/UE` or `/Perms` was written unescaped, and
  ISO 32000-1 §7.3.4.2 makes an unescaped end-of-line inside a literal string
  read as a single LF — corrupting the key. Measured with `qpdf` on 40 protected
  files: **16 of 40 AES-256 documents were unopenable with the correct
  password** (2 of 40 for RC4 and AES-128). All 40 open after the fix, a wrong
  password is still refused, and no plaintext leaks.
- **Signing a document that is already signed no longer corrupts it.** The new
  signature window was located from the first `/Contents <` occurrence, which on
  an already-signed file belongs to the *previous* signature: the new CMS
  overwrote it and the new window kept its placeholder. The window is now
  located from the end, and the new signature verifies.

### Added

- **Rotated text is editable text again in ODT and ODP.** It used to be painted
  into the page background because a rotated text box was drawn unrotated by
  LibreOffice. Measured on the 21-page registration file: words in place
  **88,5 % → 93,2 %** (ODT) and **87,9 % → 92,6 %** (ODP), pixels unchanged.
- **An RTF rendered to PDF keeps its running header and footer, and the space
  between right-to-left words.** `{\header}`/`{\footer}` were parsed and then
  dropped, and a right-to-left run's trailing space was emitted on the wrong side
  of the gap, gluing words together. Measured: a header/footer RTF goes from
  57 % to **100 %** of its words, and a Hebrew form from 88,9 % to **90,7 %**.


## [0.127.28] - 2026-12-23

### Fixed

- **The page rasteriser no longer drops glyphs from simple fonts.** Three links
  of the `code → glyph` chain ignored the font's real encoding: the base
  encoding was hard-coded to WinAnsi instead of reading `/Encoding`, the CFF
  charset was resolved by SID number (wrong for `quoteright` / `quoteleft`), and
  a TrueType subset without `/Encoding` went through `/ToUnicode` instead of its
  own codes. Measured on the reference registration file: the seal read
  « tablissement priv / de l  ducation nationale » and now reads
  « Établissement privé / de l'Éducation nationale »; page 20 was almost empty
  and now shows the full charter; the dotted leader lines came out as « É » and
  are now real dots. 20 of its 21 pages move closer to a `pdftoppm` render
  (−65 802 differing pixels); teum-mass, the pay slip, pitch-deck and DDD are
  byte-identical. 4 tests, 3841 core tests green.

## [0.127.27] - 2026-12-23

### Added

- **`toPptxFixed()` / `to_pptx_fixed()` — a PowerPoint export that renders the
  page 1:1.** One slide per page at the page's own size; the page's non-text
  layer as a background picture; every visible text run as an editable text box
  on the run's own box; the source fonts embedded. Measured on pitch-deck (14
  pages, LibreOffice render): matched words **81,6 % → 99,6 %**, median position
  error **11,8 pt → 0,10 pt**, p95 **180 pt → 1,7 pt**; teum-mass (Hebrew)
  **69,1 % → 97,2 %** and 27,5 pt → 0,61 pt. 14 tests (`pptx_fidelity`).
- **`toOdtFixed()` / `toOdpFixed()` — the same exact layout for OpenDocument.**
  Measured after: teum-mass → ODT **100 %** of the words in place, median
  **0,5 pt**, pixel MAE 8,48 → **0,87**; the 21-page registration file → ODT
  **96,7 %**; pitch-deck → ODP **99,6 %** and **0,48 pt** (from 89,3 % and
  10,1 pt). 26 tests (`fixed_layout_odf`).

### Fixed

- **A right-to-left page exported to ODT no longer mirrors its text layer.** The
  page rendered correctly but the text was stored in drawn order without the
  left-to-right override, so extracting or copying it gave reversed Hebrew
  (`לארשי` for `ישראל`) and only 27 % of the words could be matched. The ODF
  writer now sets the complex-script face and splits mixed-direction fragments
  the way the Word writer does: **27 % → 100 %** of the words matched on
  teum-mass, with the geometry unchanged.
- **A standard-14 font that omits `/Widths` is measured with its real AFM
  advances** instead of a 0.5-em estimate, so a base-14 page reports each run's
  true box.

## [0.127.26] - 2026-12-22

### Added

- **`toDocxFixed()` / `to_docx_fixed()` — a Word export that keeps the page.**
  `toDocx()` lowers the reconstructed model into flowing paragraphs, so Word
  recomputes where every word lands; measured on real files, that put 1.5 % to
  36 % of the words in place (median error 296 pt on a one-page form, 21 pages
  becoming 47 with a blank first page). The fixed export writes **one section
  per source page at the source size**, the page's graphics as a full-page
  background, and **one anchored text box per text fragment at its exact box** —
  so the text stays editable and the page stays where it was.
  Measured after: teum-mass **35,9 % → 99,5 %** of words in place, median error
  **295,6 pt → 0,49 pt**, 1 page → 1 page; pitch-deck **99,6 %** and 0,46 pt;
  the 21-page registration file **1,5 % → 95,0 %**, 269 pt → 0,13 pt, 21 → 21
  pages. 16 contract tests (`fixed_layout_docx`).
  Known limits, measured: rotated text is painted into the background instead of
  being emitted (LibreOffice draws rotated text unrotated whatever the markup);
  a page whose source text layer is itself wrong cannot be matched by a
  text-extraction benchmark even when its geometry is exact.

### Performance

- **`page_blocks` no longer decodes images it cannot keep.** That entry point is
  the structure-only one — the editor calls it per page to group paragraphs,
  headings, lists and tables, and passes no resource table because nothing it
  produces is retained. The image branch ignored that and decoded every image of
  the page to RGBA, re-encoded it to PNG, hashed it and cloned it into the cache
  before dropping all of it. On the 14-page reference deck: **263 s → 4,1 s**
  for the document, **151 s → 0,6 s** for its worst page. The image block keeps
  its placement and paint index; its resource key becomes the XObject name.
  `reconstruct_model` and every exporter are untouched. 5 tests
  (`page_blocks_structure_only`).

## [0.127.27] - 2026-12-22

### Added

- **`Document::to_pptx_fixed()` — a PDF → PowerPoint export that renders the
  source page 1:1.** One slide per page at the page's own size; the page's
  non-text layer (vectors, images, shadings, annotation appearances) as a
  background picture painted by the engine's own rasteriser; every visible text
  run as an editable DrawingML text box on the run's own box (pen origin, one
  em above the baseline, zero insets, no wrapping); the source fonts embedded
  (EOT, named so a renderer actually matches them). Text the rasteriser does not
  paint — invisible rendering mode, zero alpha, a layer covered by later opaque
  content — is kept **under** the background picture: present in the deck,
  never visible on the slide. A line drawn glyph by glyph is merged back into a
  single editable box, with letter spacing reproducing the PDF's own
  adjustments. `to_pptx()` is unchanged.
  Measured against the model-based export on pitch-deck (LibreOffice render,
  `score.py`): matched words **74.6 % → 99.6 %** (first 5 pages) and
  **81.6 % → 99.6 %** (14 pages), median position error **8.5 pt → 0.47 pt**
  (5 pages) / **11.8 pt → 0.1 pt** (14 pages), words within 2 pt **12.6 % →
  100 %** (5 pages) / **13.6 % → 98.9 %** (14 pages), pixel MAE **7.45 → 4.64**
  / **7.22 → 3.79**. teum-mass (Hebrew): 69.1 % → 97.2 %, median 27.5 pt →
  0.62 pt.
  Trade-off: shapes and images are pixel-exact pictures, not vector objects.
  Tests: `crates/core/tests/pptx_fidelity.rs`.

### Fixed

- **A standard-14 font that omits `/Widths` is measured with its real AFM
  advances** (Helvetica, Times and Courier in every style) instead of a 0.5-em
  estimate, so a base-14 page reports each run's true box. DDD.pdf (359 pages,
  all base-14) previously reported every glyph at half an em.
  Test: `font::afm::tests::*`.


## [0.127.25] - 2026-12-22

### Fixed

- **An exported package no longer stores the same picture several times.** A deck
  repeats one picture across slides, and every placement emitted its own part:
  measured on pitch-deck, the DOCX held two 4.27 MB copies of a single image and
  18.6 MB uncompressed for a 4.6 MB PDF. Identical bytes are now interned once
  in the DOCX, ODT and ODP writers, and the relationship id points at the shared
  part. Measured: pitch-deck's DOCX drops to **12.9 MB** uncompressed (−31 %).
  Test: `identical_image_bytes_are_interned_once`.

## [0.127.24] - 2026-12-22

### Fixed

- **A number inside a right-to-left run keeps its digit order.** A producer that
  lays a run out visually reverses the right-to-left text but never the digits —
  a renderer draws a number left to right even inside a right-to-left line. The
  visual→logical conversion reversed the whole character sequence, so those digits
  came back flipped: `טופס 0101` exported as `טופס 1010` and `טופס 801/101` as
  `טופס 101/108` (poppler reads the source as `0101` and `801/101`). The
  conversion now applies a **bidi reorder** instead of a plain reversal, the same
  treatment `recon::lines::unmirror_piece` already gave a piece it proves is
  mirrored. Measured on teum-mass: **93.5 % → 98.0 %** on DOCX, ODT and PPTX,
  with Bulletin de paie unchanged (97.3 / 96.9 / 94.6). Test:
  `visual_rtl_run_keeps_its_numbers_left_to_right`.

## [0.127.23] - 2026-12-22

### Removed

- **Reverts the 0.127.22 table fallback: it was dead code.** `build_table` has a
  single `return None`, guarded by `n_cols == 0 || n_rows == 0`, and both
  production planners refuse to emit a plan with fewer than two column or two
  row edges — so it never returns `None` for a planned table and the fallback
  could not run. 0.127.22 shipped it without a test precisely because no fixture
  triggered it; the reason was that no input can. The 3 732 tests, the clippy
  gate and the conformance gate are green.

## [0.127.22] - 2026-12-22

### Fixed

- **A planned table that cannot be built no longer swallows the lines it
  covers.** `reconstruct_page` `continue`d on the table's start line and skipped
  every other covered line as `is_consumed`, whether or not `build_table`
  succeeded — and it returns `None` when the plan has no row or no column, so
  that text simply vanished from the model and from every export. Those lines now
  fall back to the ordinary prose path. 3 732 tests green; this is a latent path
  (no fixture in the sweep triggers it today) so it carries no dedicated test.

## [0.127.21] - 2026-12-22

### Fixed

- **An XLSX export validates against ECMA-376 again.** An inline string was
  written as `<is><t xml:space="preserve">…</t></is>`, but `CT_Rst`'s `<t>` is an
  `ST_Xstring` and the schema allows **no attribute** — the whole worksheet failed
  XSD validation. The attribute is gone; Excel keeps an inline string verbatim
  without it. Test: `xlsx_inline_string_carries_no_xml_space_attribute`.
- **An ODS export validates against OASIS RelaxNG again.** ODF's `table:table`
  requires `table:table-column+` **before** any row, and a sheet with no sized
  column opened straight on `table:table-row` — `Expecting element
  table-column-group, got table-row`. The writer now declares the columns the data
  actually uses (styled where a width is known, bare otherwise). Test:
  `ods_table_always_declares_a_column`.

  Both violations had been fixed in 2026-06-25 and regressed; the conformance
  gate (XLSX OPC+XSD, ODS ODF+RNG) was red on every commit since.

## [0.127.20] - 2026-12-22

### Added

- **A run drawn by an annotation's appearance stream is flagged.** 0.127.19 made
  annotation appearances part of the page's extracted content, which is right for
  `to_text`, the model and every exporter — but a host editor that already renders
  AcroForm fields as its own overlay would now paint a filled widget's value
  twice. `TextElementInfo` (and the SDK's `TextElementInfo`) carry
  `from_annotation` / `fromAnnotation`, so such a host skips the runs its form
  overlay already draws. Annotation appearances are extracted as their own batch,
  so the flag is exact rather than inferred from geometry.

## [0.127.19] - 2026-12-22

### Fixed

- **An embedded DOCX font is now referenced from `document.xml.rels`.**
  `docx_rels` took a `fonts` flag and ignored it, so `word/fontTable.xml` and the
  obfuscated `word/fonts/*.odttf` parts were written but never declared — Word
  reads the font table through that relationship and can drop the embedded faces
  with it. The `fontTable` relationship is now emitted whenever faces are
  embedded. Test: `docx_rels_declares_the_embedded_font_table`.

### Changed

- Clippy is clean again under `-D warnings` (the gate had been red for several
  releases): a `#[allow(clippy::too_many_arguments)]` had drifted onto the wrong
  item after a blank line, `docx_rels`/`docx_content_types` were flagged, a
  manual `iter().any()` became `contains`, and two dead items — the unused
  `AnchorBox::abs_style` wrapper and `tag_office_pdf`, superseded by
  `tag_office_pdf_with_alts` — were removed.

## [0.127.18] - 2026-12-22

### Fixed

- **A filled form no longer exports blank.** An AcroForm field's value is painted
  by its widget's `/AP /N` appearance stream and lives nowhere else, so extraction
  — which stopped at the page content stream — never saw it: a filled cerfa came
  back with every field empty. Each visible annotation's normal appearance is now
  registered as a form XObject placed into its `/Rect` (BBox fitted, `/Matrix`
  and `/R` applied, `/AS` state honoured, Hidden/NoView skipped), so
  `page_text_elements`, `to_text`, the reconstructed model and every exporter
  carry the values. Measured on a filled cerfa (`s3705_puma`): the surnames, the
  NIR and the postal address come back, and DOCX, ODT and PPTX all contain them.

- **A CFF font with more than 8189 BMP code points no longer maps every glyph to
  `.notdef`.** `build_cmap` built the format 4 subtable's `segCountX2`,
  `searchRange`, `rangeShift` and its u16 `length` in u16 arithmetic; past that
  segment count the fields wrapped and the table came out corrupt, which strict
  shapers reject wholesale. Such a font is now published as a format 12 subtable
  alone — the only encoding that can describe the repertoire.

- **A text string written as UTF-8 with no byte-order mark is no longer read as
  WinAnsi.** `Résultat` came back as `RÃ©sultat` and Hebrew as `××××`.
  Valid UTF-8 carrying a non-ASCII scalar now decodes as UTF-8; a genuine WinAnsi
  string (invalid UTF-8) and a UTF-16BE string (BOM) are unchanged.

- **An image's alternate text survives the Office → PDF path.** `office_to_pdf`
  renders straight to HTML, so a figure's alt text was dropped and the tagged
  output carried the generic `Figure` placeholder. The container's alt texts are
  now stamped onto the tagged figures.

## [0.127.17] - 2026-12-22

### Fixed

- A right-to-left line no longer mirrors a run that is **already** logical.
  Producers disagree on the glyph order inside a run — some write it visually,
  some logically — and un-mirroring the whole line broke the second kind: the
  Bulletin de paie reads `מספר תאגיד` correctly in its runs and came back as
  `דיגאת רפסמ`. The pieces still reverse order on a right-to-left base, but each
  one is un-mirrored only when it proves it is mirrored — a word opening with a
  Hebrew final form (`ך ם ן ף ץ`), which never starts a word. Measured:
  Bulletin de paie **51.7 % → 98.0 %** (DOCX), 95.6 % (PPTX), 97.6 % (ODT), with
  teum-mass unchanged at 93.8 % / 94.2 % / 93.8 %.

## [0.127.16] - 2026-12-22

### Added

- **Liberation Serif and Liberation Mono are bundled** (SIL OFL 1.1, like the
  existing Sans), and both the layout measurer and the painter now pick the
  bundled substitute that matches a run's base-14 family. A Times-family
  document used to be measured and drawn with the sans fallback, whose wider
  glyphs re-wrapped every line: a table-of-contents page measured 976 pt of
  content against 534 pt with the metric-compatible face. `DDD.pdf` (PDF → DOCX →
  PDF, 20-page slice): **29 → 26 pages**.
- A DOCX export now **embeds its fonts** (`word/fonts/*.odttf`, ECMA-376
  obfuscation, `word/fontTable.xml` + relationships + content types), the DOCX
  counterpart of the PPTX `.fntdata` embedding. The importer already read them.

## [0.127.15] - 2026-12-21

### Fixed

- A DOCX paragraph that declares no `w:spacing` now lowers to **Word's own
  defaults** — no extra space before or after, single line spacing — instead of
  staying silent and letting the engine's UA stylesheet apply `p { margin: 8pt 0 }`
  and `body { line-height: 1.3 }`. An export that writes one paragraph per source
  line gained 8 pt between every pair of lines, which is what kept a converted
  document from fitting its pages. `DDD.pdf` (PDF → DOCX → PDF): **562 → 523
  pages** (source 359).

## [0.127.14] - 2026-12-21

### Fixed

- **A converted document keeps its page density.** Two export-side defects made
  every re-imported paragraph taller than the source: `LineHeight::Normal` (the
  font's own single spacing, 1.0×) was written as nothing at all, so the engine
  applied its 1.2× CSS default, and a page-scale gap before a paragraph was
  written verbatim as `w:before` — one paragraph of the reference book carried
  544 pt, a blank page on re-import. `Normal` now exports as
  `w:line="240" w:lineRule="auto"`, `w:before` is capped at 72 pt, and a
  single-line paragraph takes its prose group's measured leading.
  `DDD.pdf` (PDF → DOCX → PDF): **701 → 562 pages** (source 359).

## [0.127.13] - 2026-12-21

### Fixed

- A DOCX with several `footerN.xml` parts no longer stacks **every** footer on
  every page: the engine paints one running footer, so exactly one part becomes
  it — the one the body-level section references, falling back to the first part.
  A 359-page book exported with per-page footers drew five footers on each page.
- A `wp:anchor` whose `wp:positionV@relativeFrom` is `page` is now measured from
  the page edge: the offset loses the page margin before becoming CSS `top`,
  because the engine positions an absolute box against the page **content box**.
  Every anchored image and rule of a converted document landed one margin too
  low.

## [0.127.12] - 2026-12-21

### Fixed

- A paragraph whose only payload is an **anchored drawing** or a **VML shape**
  no longer reserves an in-flow line. The anchor already rides out of flow at its
  own coordinates (and this lowering path renders no VML shape at all), so the
  empty `<p>` bought nothing but height. `DDD.pdf` exports 15 665 such
  paragraphs, and the DOCX → PDF round trip went from **359 pages to 701**; it is
  now **610**. `DrawingResult::Empty` carries whether the drawing was anchored,
  so an anchor that resolved to no media is recognised too.

## [0.127.11] - 2026-12-21

### Fixed

- The **plain** (unshaped) text path now draws a right-to-left run in visual
  order, like the shaped path already did. A PPTX-backed render emitted logical
  letters inside visually ordered words, so un-mirroring the line came back
  half-mirrored. With both paths on the same convention, the RTL round trip
  reaches **94 %** word fidelity on `teum-mass.pdf` through DOCX, PPTX and ODT
  alike (19.8 % before 0.127.10).

## [0.127.10] - 2026-12-21

### Fixed

- **Right-to-left text now round-trips in reading order.** Two defects combined:
  the renderer emitted a right-to-left run in *logical* order (the shaper's own
  output, with negative advances), so every bidi-aware extractor read it
  mirrored; and text extraction itself never un-mirrored a line, so a source PDF
  read back as `לארשי תנידמ` instead of `מדינת ישראל`. A baseline RTL run is now
  emitted in **visual** order with positive advances — the convention producers
  write — and `ReconLine::text()` (plus the tagged marked-content spans)
  un-mirrors a line whose strong characters are all RTL. A run carrying placed
  marks keeps the logical emission: its offsets are relative to the logical pen
  and cannot be mirrored without re-anchoring every mark. Measured on
  `teum-mass.pdf` (PDF → DOCX → PDF): word fidelity **19.8 % → 93.8 %** through
  the engine's own extraction, 18 % → 72 % through poppler; the rendering is
  unchanged.

## [0.127.9] - 2026-12-21

### Fixed

- A complex-script run (Hebrew, Arabic) is now emitted as ONE text-showing
  operator when its glyphs sit on the baseline: the per-glyph `Td` + `Tj` pairs
  became a single `TJ` array whose numbers carry the advance differences. One
  `Tj` per glyph made every extractor see isolated characters, so a right-to-left
  word could no longer be reordered back into reading order — poppler returned
  `ןויסב` for `בסיון`, while the source PDF (one `Tj` per word) extracts
  correctly. A glyph that needs its own placement (a mark with an x/y offset)
  keeps its `Td` + `Tj` and breaks the group, so Arabic mark attachment is
  unchanged.

## [0.127.8] - 2026-12-21

### Fixed

- The served font no longer **fabricates** `Unicode → gid` claims. When a simple
  font's program carried no `cmap`, no `post` names and no `/Differences`, the
  wrapper union fell back to `gid = code` — on a subset font (arbitrary glyph
  order) that invented mappings which collided with the real glyphs and
  corrupted the served `cmap`, so a round-tripped PPTX/DOCX painted the wrong
  letters (`NOM ET PRENOM` came back as `#! ET $&E"#!`). A code with no evidence
  now contributes no claim at all.
- A Macintosh (platform 1) `cmap` subtable is read with **Mac OS Roman bytes**.
  `gid_for_unicode` looked the Unicode scalar up raw, so `é` (U+00E9) resolved to
  the glyph of Mac byte 0xE9 (`È`): every accented character of a Mac-only subset
  font painted the wrong letter.
- A program's `post` glyph names now resolve a character to its glyph when the
  program ships no `cmap` (AGL names and `gNN` subset placeholders included),
  which is what recovers the accents a stripped subset still carries.
- The HTML painter no longer draws a run with a provided face that lacks its
  glyphs — it picks a face that covers the run, else the bundled fallback — so
  characters can no longer silently land on `.notdef` and vanish.

## [0.127.7] - 2026-12-21

### Fixed

- Line assembly (`structured_text`) now keeps word spaces. The renderer emits
  the separator space in the run text (0.127.6), but `group_lines` trimmed every
  run and re-decided boundaries purely geometrically — and a normal space is
  about 0.25 em, exactly the threshold that classified a gap as intra-word
  kerning, so extracted lines still glued words together. A space carried by a
  run is now an explicit boundary and takes precedence.

## [0.127.6] - 2026-12-21

### Fixed

- Word spaces now survive text extraction in every rendered PDF. Each word is
  laid out as its own fragment and the inter-word gap was purely positional, so
  the emitted text runs carried no space: extraction (copy/paste, search,
  accessibility) glued words together — `Titulaire du compte` came back as
  `Titulaireducompte`, on Office → PDF and model → PDF alike. The separator
  space is now emitted in the run text; the glyph is invisible and the next word
  is still positioned absolutely, so the visual layout is unchanged.

## [0.127.4] - 2026-12-21

### Fixed

- Legacy XLS (Office 97-2003) references to the last sheet row no longer abort
  conversion. A defined name or area whose BIFF row is `0xFFFF` overflowed
  `rw + 1` — a Rust panic in debug and a WASM `unreachable` trap in release, so
  the whole workbook failed to convert. The row is now widened before the
  increment and renders as A1 row 65536, the last valid legacy row.

## [0.127.2] - 2026-12-21

### Fixed

- Reject non-finite and overflowing ODF lengths at the shared `parse_odf_pt`
  boundary. Invalid paragraph metrics, font sizes, column widths and border
  measurements retain their existing finite defaults instead of propagating
  invalid geometry or crashing direct-PDF conversion.

## [0.127.1] - 2026-12-21

### Fixed

- Reject non-finite DOCX TWIP values at the shared conversion boundary. Invalid
  page geometry, paragraph indents, spacing, tab stops and table measurements
  now retain their existing finite defaults instead of propagating invalid
  metrics or crashing direct-PDF conversion.

## [0.127.0] - 2026-12-20

### Fixed

- Reject non-finite Office EMU values at the shared conversion boundary and
  non-finite PPTX `a:xfrm@rot` rotations. Invalid positions, extents, child group
  coordinates and rotations now use their existing zero/flow fallbacks instead
  of propagating invalid model frames or dropping direct-PDF content.

## [0.126.99] - 2026-12-20

### Fixed

- Reject non-finite PPTX paragraph `marL`, `marR`, `indent`, `spcPts` and
  `spcPct` values. Invalid direct properties now fall back to shape, layout and
  master defaults instead of replacing finite indents, spacing or line heights
  in editable-model and direct-PDF imports.

## [0.126.98] - 2026-12-20

### Fixed

- Reject non-finite PPTX `a:rPr@spc`, `a:rPr@kern` and
  `a:normAutofit@fontScale` values. Invalid spacing and kerning overrides retain
  their inherited values, while invalid autofit scales leave font size and
  baseline displacement unchanged in editable-model and direct-PDF imports.

## [0.126.97] - 2026-12-20

### Fixed

- Reject non-finite PPTX `a:rPr@sz` values instead of allowing NaN or infinity to
  contaminate run geometry. Invalid overrides retain the inherited font size and
  exact baseline displacement, including through `normAutofit`, in both editable
  model and direct-PDF imports.

## [0.126.96] - 2026-12-20

### Fixed

- Preserve `baseline_shift_pt` through semantic `modelToHtml()` and
  `modelToPdf()`, with categorical super/subscript fallbacks when no precise
  offset exists. `htmlToModel()` now retains point and percentage
  `vertical-align` values as signed point displacements, closing the editable
  model → HTML → model round-trip.

## [0.126.95] - 2026-12-20

### Fixed

- Preserve exact numeric ODF `style:text-position` percentages in ODT/ODP exports
  instead of replacing a point-precise `baseline_shift_pt` with `super 58%` or
  `sub 58%`. ODF imports resolve the numeric percentage against the run font size
  so editable ODT/ODP round-trips retain the displacement without shrinking text.

## [0.126.94] - 2026-12-20

### Fixed

- Preserve PPTX `a:rPr@baseline` magnitude as `CharStyle.baseline_shift_pt`, not
  only its super/subscript sign. Inherited font-size overrides and `normAutofit`
  rescale the point displacement; direct HTML paints the exact `vertical-align`
  without shrinking the authored font, and model-based PPTX/DOCX exports re-emit
  the displacement without stacking categorical and precise DOCX offsets.

## [0.126.93] - 2026-12-20

### Fixed

- Preserve PPTX `a:rPr@kern` hundredths-of-a-point as `CharStyle.kern_min_pt`
  through run, paragraph and shape default cascades. Model-based PPTX/DOCX
  exports re-emit the threshold, enabling lossless editable round-trips.

## [0.126.92] - 2026-12-20

### Fixed

- Render PPTX `dblStrike` as two actual vector rules in direct PDF output instead
  of the single-line fallback. HTML `text-decoration: line-through double` and
  `text-decoration-style: double` are inherited and painted as two separated
  rules; HTML-to-model import also recovers `CharStyle.dstrike`.

## [0.126.91] - 2026-12-20

### Fixed

- Preserve PPTX `a:rPr@strike="dblStrike"` as both `CharStyle.dstrike` and the
  single-strike fallback, including through default/run inheritance. Model-based
  PPTX/DOCX exports can now re-emit the double strike instead of losing it; the
  direct HTML/PDF path retains its existing single-line visual fallback.

## [0.126.90] - 2026-12-20

### Fixed

- Apply PPTX shape-level `a:lstStyle/a:lvlNpPr/a:defRPr` character defaults in
  editable-model and direct-PDF imports. The cascade is now shape → paragraph →
  run, with field-level overrides, theme-resolved fills/typefaces and support for
  self-closing default-property entries.

## [0.126.89] - 2026-12-20

### Fixed

- Apply PPTX paragraph `a:pPr/a:defRPr` character defaults in editable-model and
  direct-PDF imports. Runs without `a:rPr` start from those defaults instead of
  stale state; partial run properties override only declared fields, including
  explicit false booleans, while colour, highlight, typeface, spacing and cap
  settings survive. Resolved default sizes receive the body autofit scale once.

## [0.126.88] - 2026-12-20

### Fixed

- Merge PPTX layout and master paragraph properties field by field instead of
  replacing the whole master entry with a sparse layout override. Master
  `p:txStyles` now fills remaining fields even when a placeholder style exists,
  and self-closing layout/master `a:lvlNpPr` entries are parsed.

## [0.126.87] - 2026-12-20

### Fixed

- Inherit PPTX placeholder paragraph formatting from layout/master `a:lstStyle`
  entries and master `p:txStyles` fallbacks in editable-model and direct-PDF
  imports. Alignment, indents, spacing, leading and RTL use the existing layout
  priority and idx/type matching; direct and shape declarations remain ahead.

## [0.126.86] - 2026-12-20

### Fixed

- Inherit PPTX paragraph formatting from the shape's own `p:txBody/a:lstStyle`
  in both editable-model and direct-PDF imports: alignment, all three indents,
  point spacing, leading and RTL direction. Direct `a:pPr` values override only
  the fields they declare; bullet/layout/master resolution remains unchanged.
  Self-closing `a:lvlNpPr` entries are now parsed as well.

## [0.126.85] - 2026-12-20

### Fixed

- Preserve PPTX `a:pPr@marR` as `ParagraphStyle.indent_right_pt` and as
  `margin-right` in direct HTML/PDF output. The editable model and direct
  renderer now retain the same authored right indent instead of resetting it to 0.

## [0.126.84] - 2026-12-20

### Fixed

- Preserve direct PPTX `a:pPr` paragraph formatting in the direct HTML/PDF path:
  alignment, left/first-line indents, point spacing, proportional or fixed
  leading, and right-to-left direction now match the editable model. Bullet
  marker indents are added to authored indents instead of replacing them.

## [0.126.83] - 2026-12-20

### Fixed

- Preserve PPTX `a:buAutoNum@startAt` through direct, shape, layout and master
  declarations. Editable lists carry the authored `List.start`, direct PDF
  counters emit the correct decimal/alpha/roman ordinals, and a new explicit
  start restarts numbering while an omitted value continues it. Accepted starts
  are bounded to 1…1,000,000 to prevent pathological marker expansion.

## [0.126.82] - 2026-12-20

### Fixed

- Honor a PPTX shape's own `p:txBody/a:lstStyle` before layout/master inheritance
  in both editable-model and direct-PDF imports. The complete order is paragraph
  properties → shape list style → layout placeholder → master placeholder/text
  style, with explicit `buNone` still suppressing every inherited marker.

## [0.126.81] - 2026-12-20

### Fixed

- Apply inherited layout/master placeholder geometry in the direct PPTX HTML/PDF
  renderer when the slide shape has no usable transform of its own. The editable
  model and direct output now use the same absolute box; explicit slide geometry
  remains authoritative.

## [0.126.80] - 2026-12-20

### Fixed

- Resolve missing PPTX bullet declarations through the slide → layout → master
  placeholder chain for all nine levels. Layout entries win before index/type
  specificity, master title/body/other text styles provide fallbacks, and direct
  declarations or `buNone` remain authoritative.
- Emit explicit and inherited bullet/auto-number markers in the direct PPTX
  HTML/PDF path, with continuous per-level counters and literal custom glyphs.
  Plain paragraphs and all other slide content retain their previous output.

## [0.126.79] - 2026-12-20

### Security

- Pin the SDK development server to Vite 8.3.7 with the patched Rolldown
  resolver, closing the network-exposed development-server remote-code-execution
  vulnerability (GHSA-p4f5-76q4-ffq7). The public SDK and document-engine behavior
  are unchanged; the package audit reports zero vulnerabilities.

## [0.126.78] - 2026-12-20

### Added

- Decode PowerPoint `.fntdata` EOT containers protected by XOR obfuscation or
  compressed with MicroType Express. Reconstruct valid sfnt/CTF font programs,
  `glyf`/`loca` outlines, control values and checksums, preserving original
  glyphs and metrics through Office → model → PDF without a network fallback.

### Security

- Fail closed on malformed EOT structures and bound run-length expansion to
  256 MiB. Retain the MPL-2.0 notices for the ported eotrs/libeot decoder and
  include the license text in the npm package.

## [0.126.77] - 2026-12-20

### Fixed

- Carry embedded model font programs through standard PresentationML
  `embeddedFontLst` relationships and raw `.fntdata` parts. PDF → PPTX → PDF and
  Office → model round-trips now retain original glyphs and metrics offline,
  including regular/bold/italic variants.
- Prevent large PDF-sourced headings (20 pt and above) from acquiring new line
  breaks when their original font metrics are restored. Smaller labels and body
  paragraphs retain normal Office wrapping; the importer maps the title-only
  `wrap="none"` marker to CSS `nowrap`.

## [0.126.76] - 2026-12-20

### Fixed

- Reconstruct angle-only DrawingML linear-gradient axes from the anchor
  rectangle's minimum/maximum projected corners, accounting for its aspect ratio.
  Diagonal PPTX gradients no longer use a shortened centred SVG axis; explicit
  PDF shading axes and gradient stops remain unchanged.

## [0.126.75] - 2026-12-20

### Fixed

- Preserve PDF source paint order in the PPTX page fallback when every
  positioned block carries `paint_order`. Full-slide background images now stay
  behind titles painted later, while incomplete-key and authored-slide order is
  unchanged. On the real 14-page pitch deck, page 4's significantly changed
  pixel area drops from 28.69% to 4.33%; pages 2, 11, 12 and 14 match the
  Poppler source render exactly at the comparison resolution.
- Decode Inter's documented private-use `.case` punctuation and single-arrow
  aliases as their base Unicode characters. PDF text extraction and Office
  conversion now emit `+`, `(`, `:`, `>` and `→` instead of private-use tofu;
  private-use mappings for every other font remain unchanged. Rebuilt Web-font
  cmaps expose both the legacy private-use slot and its normalized alias.
- Map Material Icons `trending_down`, `trending_flat` and `trending_up` to the
  readable Unicode fallbacks `↘`, `→` and `↗` when no Material font is available.
  Web-font cmaps retain the original icon slots alongside those aliases.

## [0.126.74] - 2026-12-20

### Performance

- Skip figure-model reconstruction for untagged image placements with no
  session-authored alternate text. Tagged documents and authored alts retain the
  batched resolver; image bytes, bounds and `alt=null` results are unchanged.

## [0.126.73] - 2026-12-18

### Added

- Honour `c:showLegendKey` on native scatter data labels through the same shared
  renderer as line charts. The 5 pt series-colour square follows the final label
  frame; point markers, key-free defaults and the public SDK API remain unchanged.

## [0.126.72] - 2026-12-18

### Added

- Honour `c:showLegendKey` on native line-chart data labels with a 5 pt square in
  the series colour beside the final de-collided text frame. Disabled, omitted and
  text-free settings emit no key; other chart types and the SDK API stay unchanged.

## [0.126.71] - 2026-12-18

### Fixed

- Restrict native area-chart `c:dLblPos` handling to Office's supported `ctr`
  placement. Omitted and unsupported positions retain the above-point fallback;
  line charts keep all existing positions, and geometry and the SDK API stay stable.

## [0.126.70] - 2026-12-18

### Added

- Honour `c:dLblPos val="ctr"` on native radar charts by centring each data label
  on its plotted point. Omitted and unsupported positions retain the previous
  above-point default; radar geometry and the public SDK API remain unchanged.

## [0.126.69] - 2026-12-18

### Added

- Honour `c:showLeaderLines` on native 2D pie charts with `outEnd` data labels.
  Each connector starts at the slice rim and ends at the label's final frame after
  collision handling. Disabled, omitted, interior and doughnut labels remain
  line-free; chart geometry and the public SDK API are otherwise unchanged.

## [0.126.68] - 2026-12-18

### Added

- Honour `c:dLblPos` values `bestFit`, `inEnd`, `outEnd` and `ctr` on native 2D
  pie charts. Best-fit and inside-end labels move just inside the rim, outside-end
  labels clear the circle, and centred/default output keeps its previous placement.
  Doughnut labels remain centred in their ring; geometry and the SDK API are stable.

## [0.126.67] - 2026-12-18

### Added

- Honour `c:dLblPos` values `inEnd`, `inBase` and `ctr` on native stacked 2D bars
  and columns in both orientations. Omitted, centred and unsupported outside-end
  placement retain the previous segment-centred default; geometry and the public
  SDK API remain unchanged.

## [0.126.66] - 2026-12-18

### Added

- Honour `c:dLblPos` values `outEnd`, `inEnd`, `inBase` and `ctr` on native
  unstacked 2D bars and columns in both orientations. Explicit and omitted
  `outEnd` preserve the previous placement; stacked labels, other chart types,
  geometry and the public SDK API remain unchanged.

## [0.126.65] - 2026-12-18

### Added

- Honour `c:dLblPos` values `t`, `b`, `l`, `r` and `ctr` on native bubble charts.
  Exterior positions clear the actual bubble radius plus the shared 4 pt gap;
  `ctr` centres the label and default/top output remains unchanged. Line, area,
  scatter and public SDK behavior stay compatible.

## [0.126.64] - 2026-12-18

### Added

- Honour `c:dLblPos` values `t`, `b`, `l`, `r` and `ctr` on native scatter charts.
  Share the coordinate calculation with line/area charts, preserve the existing
  top/default placement, and keep point overrides, geometry and the public SDK
  API compatible.

## [0.126.63] - 2026-12-17

### Added

- Honour `c:dLblPos` values `t`, `b`, `l`, `r` and `ctr` on native line and area
  charts, at series/group level and as per-point overrides. Explicit and omitted
  top positions preserve the previous placement; other chart types, geometry and
  the public SDK API remain unchanged.

## [0.126.62] - 2026-12-17

### Added

- Render native radar-chart data labels above series vertices after the polygon,
  using shared label composition, effective separators, number formats and
  de-collision. Radar geometry, grids, unlabeled charts and the public SDK API
  remain unchanged.

## [0.126.61] - 2026-12-17

### Added

- Render native scatter-chart data labels above their point markers. Labels use
  the shared series/category/value/percentage composition, effective separators,
  number formats and de-collision behavior. Scatter geometry, axes, unlabeled
  charts and the public SDK API remain unchanged.

## [0.126.60] - 2026-12-17

### Added

- Render native bubble-chart data labels and honour `c:showBubbleSize`. Labels
  sit above their bubbles, use the shared de-collision pass, and can combine
  values and sizes with group or point separators and number formats. Charts
  without `c:dLbls`, bubble geometry and the public SDK API are unchanged.

## [0.126.59] - 2026-12-17

### Added

- Honour per-point `c:dLbl/c:separator` overrides in native chart data labels.
  A point separator takes precedence over its series or chart-group separator,
  while other points and omitted separators retain the existing fallbacks.
  Label visibility, flags, number formats and the public SDK API are unchanged.

## [0.126.58] - 2026-12-17

### Added

- Honour custom `c:dLbls/c:separator` text between series, category, value and
  percentage parts of data labels. Apply series-level and chart-group-level
  separators with their original whitespace, while an omitted separator retains
  the default `", "`. Point overrides and number formats are unchanged; the
  public SDK API is unchanged.

## [0.126.57] - 2026-12-17

### Added

- Honour `c:valAx/c:majorTickMark` values `in`, `out` and `cross` on native
  single-axis 2D bars, columns, lines and areas. Draw ticks at every numeric
  value tick in both bar orientations without changing grids, labels or data.
  `none`, deleted axes, multi-axis and combination charts retain their previous
  rendering. An omitted element remains tick-free and a missing `val` uses the
  Office `out` default. The public SDK API is unchanged.

## [0.126.56] - 2026-12-17

### Fixed

- Follow Office when `c:majorTickMark` is present without its `val` attribute:
  use outer ticks instead of the XML schema's `cross` default. Omitting the
  element entirely still preserves the previous no-tick rendering. Explicit
  `in`, `out`, `cross` and `none` behavior is unchanged; the public SDK API is
  unchanged.

## [0.126.55] - 2026-12-17

### Added

- Honour explicit `c:majorTickMark val="in"` and `cross` on native single-axis
  2D bars, columns, lines and areas. Draw 3 pt inward or 6 pt axis-crossing ticks
  in both bar orientations, with the same `tickMarkSkip` intervals as outer ticks.
  Existing `out`, `none`, omitted, deleted-axis, multi-axis and combination
  behavior is preserved; the public SDK API is unchanged.

## [0.126.54] - 2026-12-17

### Added

- Honour explicit `c:majorTickMark val="out"` and positive `c:tickMarkSkip` on
  native single-axis 2D bars, columns, lines and areas. Draw outward ticks at
  every Nth category boundary starting with the first while preserving labels
  and all other geometry. Invalid intervals use the default 1; explicit `none`,
  deleted axes, multi-axis and combination charts remain unchanged. Omitted or
  other tick-mark modes preserve the previous rendering. The SDK API is unchanged.

## [0.126.53] - 2026-12-17

### Added

- Honour valid `c:catAx/c:lblOffset` percentages (0–1000, default 100) on native
  single-axis 2D bars, columns, lines and areas. Scale only the category labels'
  distance from their axis in both bar orientations, preserving value labels and
  vector geometry. Invalid values, multi-axis and combination charts retain the
  default placement; the public SDK API is unchanged.

## [0.126.52] - 2026-12-17

### Added

- Honour `c:tickLblPos val="none"` on value and category axes of native
  single-axis 2D bars, columns and lines. Suppress only the corresponding tick
  labels while preserving axis strokes, titles, grid lines and plotted data.
  Multi-axis and combination charts retain their existing labels; the public SDK
  API is unchanged.

## [0.126.51] - 2026-12-17

### Added

- Honour positive `c:catAx/c:tickLblSkip` values in native 2D bar, column, line
  and area charts. Draw every Nth category label starting with the first while
  preserving all category slots and vector geometry. Invalid values, multi-axis
  and combination charts retain every label; the public SDK API is unchanged.

## [0.126.50] - 2026-12-17

### Added

- Honour positive finite `c:valAx/c:majorUnit` values in native 2D line and area
  charts in addition to bars and columns. Reuse the existing bounded tick
  generation and magnitude-aware minimum steps. Invalid values, multi-axis and
  combination charts retain automatic tick spacing; the public SDK API is
  unchanged.

## [0.126.49] - 2026-12-17

### Fixed

- Honour `c:catAx/c:delete` in native single-axis 2D bar, column and line chart
  rendering. Deleted category axes no longer emit category labels, an axis
  stroke or an axis title, while value ticks, grid lines and plotted data remain
  visible. The default `delete` value of true is supported. Explicit `delete=0`,
  multi-axis charts and combinations retain their previous rendering; the public
  SDK API is unchanged.

## [0.126.48] - 2026-12-17

### Performance

- Resolve every `imageElements(page)` alternate text in one reconstruction pass.
  Previously each image triggered another image extraction plus a block rebuild
  of every document page. The batched resolver shares the same target list and
  stops at the requested page, which cannot alter global figure numbering.
  Image bytes, geometry, alternate texts and the public SDK API are unchanged.
  On the real 14-page pitch deck, page 1 extraction drops from 15.6 s to 0.86 s
  with identical JPEG payloads and metadata.

## [0.126.47] - 2026-12-17

### Fixed

- Honour `c:valAx/c:delete` in native single-axis 2D chart rendering. Deleted
  value axes no longer emit tick labels, an axis stroke or an axis title, while
  grid lines, category labels and plotted data remain visible. The default
  `delete` value of true is supported. Explicit `delete=0`, multi-axis charts and
  combinations retain their previous rendering; the public SDK API is unchanged.

## [0.126.46] - 2026-12-17

### Fixed

- Keep exact minimum/maximum ticks when fractional accumulation lands a few ULPs
  beyond a bounded chart axis. A tolerance bounded by both step and span replaces
  the absolute `f64::EPSILON` check in both orientations, restoring e.g. the `3`
  tick for `0..3` with `majorUnit=0.2` without admitting visibly out-of-range
  grid lines. Unbounded automatic ticks and the public SDK API are unchanged.

## [0.126.45] - 2026-12-17

### Added

- Honour positive finite `c:valAx/c:majorUnit` values in native 2D bar and
  column charts, in both orientations and with automatic or explicit bounds.
  Keep every tick inside the plot and bound tick generation with `span/1000`
  and magnitude-aware minimum steps that guarantee floating-point progress.
  Invalid values, multi-axis and combination charts retain automatic tick
  spacing; charts without `majorUnit` and every other chart type are unchanged.

## [0.126.44] - 2026-12-17

### Added

- Honour finite `c:valAx/c:scaling/c:min` and `c:max` bounds in native 2D bar
  and column charts, including stacked plots. Values outside the explicit range
  are clipped at the plot edges in both orientations. Reversed, degenerate,
  malformed or multi-axis scaling retains the automatic range; column+line
  combinations and every other chart type keep their existing scaling behavior.

## [0.126.43] - 2026-12-17

### Fixed

- Retain the documented default `gapWidth` and `gapDepth` when OOXML supplies
  `NaN` or infinite values. Native 3D bars, stock candles and volume columns
  now produce exactly the same geometry as charts with those options omitted
  instead of admitting non-finite coordinates or silently changing bar widths.
  Valid spacing, rendering and the public TypeScript SDK API are unchanged.

## [0.126.42] - 2026-12-17

### Fixed

- Apply the existing zero fallback to non-finite cached chart values, X values
  and bubble sizes instead of admitting NaN or infinity into scales and tables.
  Skip SmartArt shapes whose offsets or extents are non-finite, just like shapes
  without a usable transform. Canonical stock charts with non-finite prices keep
  their explicit named fallback instead of drawing NaN geometry. Valid data,
  layout and the public SDK are unchanged.

## [0.126.41] - 2026-12-17

### Fixed

- Reject non-finite `firstSliceAng`, `holeSize`, `splitPos` and `secondPieSize`
  values in OOXML charts. Pie 3D, doughnut and pie/bar-of-pie figures now retain
  their documented defaults instead of emitting NaN geometry or selecting a
  different split. Valid options and the public TypeScript SDK API are unchanged.

## [0.126.40] - 2026-12-17

### Fixed

- Reject non-finite OOXML 3D camera fields instead of allowing NaN coordinates
  throughout chart walls, axes and labels. `rotX`, `rotY`, `hPercent`,
  `depthPercent` and `perspective` now retain their ECMA defaults for `NaN` and
  infinite values, with geometry identical to an omitted field. Valid views and
  the public TypeScript SDK API are unchanged.

## [0.126.39] - 2026-12-16

### Fixed

- Apply OOXML `c:overlap` and legacy BIFF `pcOverlap` to clustered 3D bars.
  Positive values bring series depth rows together, with 100% sharing one row;
  negative values separate them further. `gapDepth`, the physical plot bounds,
  horizontal bars, stacked/percent-stacked groups and the default zero-overlap
  geometry retain their behavior. Public TypeScript SDK API unchanged.

## [0.126.38] - 2026-12-16

### Fixed

- Paint zero-length "on" dash elements as filled circles when round line caps
  are active, including the initial `[0 …] 0 d` element. Preserve positive dash
  phases without rewinding to a leading zero-length dash, and normalise only
  floating-point roundoff at later subpath-segment boundaries so dotted curves
  do not lose points. Butt/projecting-square caps, nonzero dashes, solid strokes
  and an exact path endpoint retain their reference behavior. Public TypeScript
  SDK API unchanged.

## [0.126.37] - 2026-12-16

### Fixed

- Honour JPEG `DRI`/`RST` restart intervals in baseline Huffman scans. The
  decoder now aligns to the next byte, validates the cyclic `RST0`–`RST7`
  markers and resets every DC predictor at each interval instead of returning
  no image or losing synchronisation. JPEGs without restart markers and the
  progressive/arithmetic paths are unchanged. Public TypeScript SDK API
  unchanged.

## [0.126.36] - 2026-12-16

### Fixed

- Perform every COLRv1 `PaintComposite` and every multi-layer `PaintColrLayers`
  colour calculation in linear light, including `SRC_OVER`, Porter-Duff modes,
  separable/non-separable blends and simple layer alpha blending. Route these
  graphs through the bounded raster instead of native encoded-sRGB PDF alpha
  compositing; a single solid fill remains native. Nonzero `firstLayerIndex`
  ranges are covered. Public TypeScript SDK API unchanged.

## [0.126.35] - 2026-12-16

### Fixed

- Render every non-empty COLRv1 linear, radial and sweep gradient with the
  OpenType-required linear-light interpolation of premultiplied-alpha stops.
  Native PDF shadings no longer approximate these gradients in encoded sRGB.
  Resolved stops are stably sorted after variations, duplicate offsets select the
  last stop at that position and empty ColorLines emit nothing. Public
  TypeScript SDK API unchanged.

## [0.126.34] - 2026-12-16

### Fixed

- Implement the complete COLRv1 paint-graph boundedness rules, including every
  `PaintComposite` mode. Solids and gradients without an enclosing `PaintGlyph`
  now render across an already bounded frame when a composite or root `ClipBox`
  supplies the bounds; genuinely unbounded glyphs render nothing. Empty-outline
  graphs no longer emit transparent rasters. Public TypeScript SDK API unchanged.

## [0.126.33] - 2026-12-16

### Security

- Bound COLRv1 `DeltaSetIndexMap` allocation and iteration by the number of
  complete entries actually present in the table. A truncated or hostile
  `mapCount` can no longer reserve gigabytes before parsing stops. Complete maps
  produce exactly the same entries and capacity as before. Public TypeScript SDK
  API unchanged.

## [0.126.32] - 2026-12-16

### Fixed

- Follow OpenType `DeltaSetIndexMap` fallback rules for COLRv1 variable paints:
  an index greater than or equal to `mapCount` now uses the last logical mapping
  entry instead of a zero delta. Valid indices, identity mapping and default
  instances are unchanged. Public TypeScript SDK API unchanged.

## [0.126.31] - 2026-12-16

### Fixed

- Honour COLRv1 `ClipList` and `ClipBox` formats 1 and 2, including inclusive
  glyph ranges and Var deltas rounded outward. Root clips retain native PDF
  vectors and define the raster drawing surface; degenerate boxes render nothing.
  Clip lookup is binary, referenced `PaintColrGlyph` graphs stay native unless
  their paints require rasterization, and malformed offsets are ignored safely.
  Public TypeScript SDK API unchanged.

## [0.126.30] - 2026-12-16

### Fixed

- Restrict native COLRv1 pad shadings to monotonic stops contained in a
  zero-to-one domain, uniform alpha and radial gradients with zero inner radius
  and a focus strictly inside the outer circle. All other geometries use exact
  per-pixel sampling, with Var deltas resolved through the same leaf parser as
  rendering. Public TypeScript SDK API unchanged.

## [0.126.29] - 2026-12-16

### Fixed

- Sample every COLRv1 sweep gradient and every varying-alpha linear/radial
  gradient per pixel, including pad ColorLines. This replaces the sweep sector
  fan and the mean-alpha approximation with exact stop interpolation. Uniform-
  alpha pad linear/radial gradients retain native PDF shadings. If the bounded
  raster path refuses a glyph, no approximate native fallback is emitted. Public
  TypeScript SDK API unchanged.

## [0.126.28] - 2026-12-16

### Fixed

- Honour `Repeat` and `Reflect` for COLRv1 sweep gradients as well as linear and
  radial gradients. Partial arcs retain the raw angular parameter outside their
  range before applying the actual ColorLine interval and extend mode. The phase
  uses absolute angles, and equal-angle repeat/reflect sweeps paint nothing. Pad
  sweep output and full-turn behavior remain unchanged. Public TypeScript SDK API
  unchanged.

## [0.126.27] - 2026-12-16

### Fixed

- Honour COLRv1 `ColorLine` extend modes for linear and radial gradients.
  `Repeat` wraps the raw gradient parameter over the actual first/last-stop
  interval and `Reflect` folds it over twice that interval, including negative
  positions. Non-pad gradients use the bounded raster sampler; radial points
  outside the painted cone remain transparent. Pad gradients retain their native
  vector path.
  Sweep gradients retain pad behavior in this release. Public TypeScript SDK API
  unchanged.

## [0.126.26] - 2026-12-16

### Fixed

- Preserve COLRv1 composite-group semantics instead of flattening unsupported
  graphs onto the page. Every non-source-over `PaintComposite`, including
  Porter-Duff and PDF blend modes, now renders through isolated straight-alpha
  raster groups. Solid, linear, radial and sweep paints are sampled per pixel,
  including per-stop alpha. Native vector output remains for source-over and
  non-composite graphs.
- Bound paint traversal and raster allocation: 4096 visited nodes, 2048 pixels
  per axis and a 256 MiB allocation budget, with bounded resolution retries.
  Malformed or adversarial fonts fail closed without exponential revisits or
  unbounded buffers. Public TypeScript SDK API unchanged.

## [0.126.25] - 2026-12-16

### Fixed

- Map COLRv1 `PaintComposite` values with the complete OpenType `CompositeMode`
  table: separable modes start at 13 (`Screen`) through 23 (`Multiply`), while
  24–27 now emit the PDF non-separable `Hue`, `Saturation`, `Color` and
  `Luminosity` ExtGState blend modes. Porter-Duff values 0–12 retain the
  `Normal` fallback. Public TypeScript SDK API unchanged.

## [0.126.24] - 2026-12-16

### Fixed

- Apply ExtGState resources cumulatively: an absent `/BM` now preserves the
  current blend mode and an absent `/SMask` preserves the current soft mask.
  An explicit `/SMask /None` still clears it. The document resolver transports
  these absent/explicit states distinctly instead of collapsing them to `Normal`
  or no mask. A present `/BM` array with no recognized entries explicitly selects
  `Normal`; only an absent `/BM` preserves the previous mode. Public TypeScript
  SDK API unchanged.

## [0.126.23] - 2026-12-16

### Fixed

- Parse ExtGState `/BM` arrays by selecting the first blend-mode name supported
  by the engine instead of inspecting only the first array item, and resolve
  indirect names. Raster rendering and editable graphics-state extraction share
  the same selection logic, while an explicit `Normal` entry remains supported.
  Public SDK API unchanged.

## [0.126.22] - 2026-12-16

### Fixed

- Honour the invoking graphics state's blend mode when painting form XObjects,
  instead of resetting their content to `Normal`. The nested renderer starts
  from a fresh state seeded only with the active blend mode and the form's
  already computed clip; form-local colours and other parameters, resources and
  outer alpha remain unchanged. Public SDK API unchanged.

## [0.126.21] - 2026-12-15

### Fixed

- Implement the four non-separable PDF blend modes (`Hue`, `Saturation`, `Color`
  and `Luminosity`) instead of falling back to `Normal`. The shared RGB canvas
  now applies the ISO 32000 luminosity/saturation and colour-clipping functions
  before the same alpha/coverage compositing used by every other paint path.
  Public SDK API unchanged.

## [0.126.20] - 2026-12-15

### Fixed

- Honour the invoking graphics state's blend mode when painting tiling patterns,
  instead of resetting every tile to `Normal`. Each tile starts from a fresh
  graphics state seeded only with the active blend mode and its already computed
  clip; tile-local colours and other parameters remain independent, while outer
  alpha continues through the existing global-alpha path. Public SDK API
  unchanged.

## [0.126.19] - 2026-12-15

### Fixed

- Always rasterize Type 3 `d1` pattern-coloured glyphs through the glyph coverage
  mask, even when the invoking graphics state is opaque. A tiling pattern's own
  transparency now composites once across overlapping charproc marks instead of
  darkening repeatedly; outer alpha still combines with intrinsic alpha. Pattern
  mapping stays in glyph space, matching the direct rendering path. Opaque
  solid-colour glyphs retain the direct rendering path. Public SDK API unchanged.

## [0.126.18] - 2026-12-15

### Fixed

- Apply Type 3 `d1` shading and tiling patterns through the glyph coverage mask
  when outer transparency, blending or clipping requires compositing. Overlapping
  charproc marks no longer apply the pattern and outer alpha multiple times. The
  ordinary path-pattern renderer now shares the same precomputed-coverage entry
  point, preserving its existing behavior. Public SDK API unchanged.

## [0.126.17] - 2026-12-15

### Fixed

- Bound recursive Type 3 font-resource construction with the same depth limit as
  recursive content rendering. Cyclic `/Resources` graphs (for example Type 3 A
  referencing B referencing A) no longer overflow the process stack and abort
  rendering. Ordinary nested Type 3 fonts retain their existing behavior within
  the engine's documented recursion budget. Public SDK API unchanged.

## [0.126.16] - 2026-12-15

### Fixed

- Type 3 fonts without their own `/Resources` now use the page's font and image
  resources as required by ISO 32000-1 §9.6.5. Charprocs can therefore resolve
  `/ImageMask` stencils and nested text fonts instead of painting nothing. The
  fallback is filtered to the names actually referenced by `Tf` and `Do`, avoiding
  copies of unrelated page fonts and decoded image buffers. Public SDK API
  unchanged.

## [0.126.15] - 2026-12-15

### Fixed

- Type 3 charprocs now inherit the graphics state of the text-showing operator,
  apart from the CTM, instead of restarting with opaque black. `d0` glyphs use
  inherited colours unless their own colour operators override them. `d1` glyphs
  ignore internal colour operators and colour-related ExtGStates, including for
  `/ImageMask` stencils, and paint with the current text colour.
- Translucent, blended or clipped `d1` glyphs are rasterized through a coverage
  mask and composited once, so overlapping charproc marks cannot accumulate the
  outer opacity. Opaque solid-colour glyphs retain the direct rendering path.
  Public SDK API unchanged.

## [0.126.14] - 2026-12-15

### Fixed

- Implement text clipping for outline-font rendering modes 4..7. Glyph outlines
  accumulate across every show operator in a `BT`/`ET` object and intersect the
  active clip at `ET`, including existing `W`/`W*` clips and `q`/`Q` restoration.
  `skip_text` suppresses glyph paint but preserves text clipping for subsequent
  non-text paints. Type 3 text now follows the special ISO rule that only mode 3
  suppresses its charproc; modes 4..7 paint like mode 0 and create no text clip.

## [0.126.13] - 2026-12-15

### Fixed

- Reset inherited character/word spacing, horizontal scale and text rise at the
  start of both WinAnsi and Unicode `addTextLayer` blocks. OCR text added after
  a stream leaving `15 Tz`, non-zero spacing or rise active now keeps the same
  extraction bounds and baselines as on a clean page. Existing `3 Tr` semantics
  and the original content remain unchanged. Public SDK API unchanged.

## [0.126.12] - 2026-12-15

### Fixed

- Normal embedded-font, base-14 and shaped `add_text` runs, and baked
  header/footer lines, now explicitly write `0 Tr` instead of inheriting a
  preceding invisible OCR text state. Visible replacements added after a `3 Tr`
  content stream remain visible and extract as rendering mode 0. Faux-bold keeps
  `2 Tr` on every path, including the base-14 reference branches of `add_text`
  and shaped runs (3%-of-size stroke width in the fill colour, as on embedded
  faces); plain `add_text_standard` stays `0 Tr`. Public SDK API unchanged.
- The same standalone writers also reset the run-independent text state an OCR
  stream can leave active past `ET`: `100 Tz`, `0 Tc`, `0 Tw`, `0 Ts` alongside
  the explicit `Tr`. A QDF v2 layer ending with `15 Tz` no longer shrinks an
  added run to 15 % width (88.02 pt → 13.203 pt) or shifts its baseline with the
  inherited rise; width and baseline match a clean-state document exactly.

## [0.126.11] - 2026-12-15

### Fixed

- Implement PDF text rendering modes in the rasterizer. `Tr` is clamped to
  0..7, persists across `BT`/`ET`, and is saved/restored with the rest of the
  text state by `q`/`Q`. Outline fonts now paint fill-only (0), stroke-only (1),
  fill+stroke/faux-bold (2), and invisible OCR text (3) correctly. Invisible
  text preserves pen advance in `Tj`, `'`, `"` and `TJ`; Type 3 charprocs honour
  modes 3/7 too. Modes 4..7 currently honour their fill/stroke/invisible bits,
  but text-clip accumulation remains a documented limitation, as does external
  stroke restyling of Type 3 charprocs. Public SDK API unchanged.

## [0.126.10] - 2026-12-15

### Fixed

- Save and restore the complete raster text state with `q`/`Q`: font reference
  and size, leading, character/word spacing, horizontal scale and text rise.
  Scoped `Tf`, `TL`, `Tc`, `Tw`, `Tz` and `Ts` changes no longer leak into text
  painted after `Q`. Text and line matrices (`Tm`/`Tlm`) remain text-object
  state and are deliberately not saved, matching the specification and the
  editable-element interpreter.

## [0.126.9] - 2026-12-15

### Fixed

- Honour non-stroking constant alpha (`/ca`) for the `sh` operator. Direct
  function/axial/radial/mesh shading paints now multiply the caller alpha by the
  graphics state's fill alpha, matching paths, images and shading patterns
  instead of rendering opaque gradients.
- Preserve text rise (`Ts`) across `BT`/`ET` as required for text state, and
  apply it to Type 3 glyph procedures as well as outline fonts. Raster glyphs
  and extracted editable-element bounds keep the same baseline offset without
  changing pen advance; `q`/`Q` save and restore the value in both interpreters.

## [0.126.8] - 2026-12-15

### Fixed

- Stroke the closing segment of closed PDF paths. `re` now behaves as the
  specified `m l l l h`, `h` closes the current subpath and restores its starting
  point, `s` performs `h S`, and `b`/`b*` close before filling and stroking.
  Construction after `re`/`h` starts a fresh subpath, resetting caps and dash
  phase. Rectangles, table/form/annotation borders and explicit closepaths no
  longer lose their final edge; closed-path joins and dash continuity apply to
  that segment too.
- Carry rounded XLSX fractional digits into the grouped integer part. Common
  formats such as `#,##0.00` now display `999.999` as `1,000.00` instead of
  `999.100`, including currency and negative values. Grouped formats with no
  decimals now round instead of truncating, matching the non-grouped path. A
  fallback for scaled values beyond `u64` preserves large integers such as
  `1e18` instead of saturating them.

## [0.126.7] - 2026-12-12

### Added

- Raw RGBA raster output for host-side display. `render_page_no_text_rgba`
  (core), `gp_render_page_no_text_rgba` (WASM) and `renderPageNoTextRgba` (SDK)
  return the page's decoded pixels (`width`, `height`, non-premultiplied RGBA)
  directly, using the exact same render pass as `render_page_no_text` — so a
  host can paint the background with `putImageData` without paying the PNG
  encode, base64 and browser PNG decode. Pixels are **bit-identical** to the
  PNG path (verified byte-for-byte: raw RGBA == decoded `render_page_no_text`
  PNG, and `encode_png(rgba)` reproduces the same PNG bytes). Purely additive;
  existing exports/methods unchanged.

## [0.126.6] - 2026-12-12

### Improved

- Cached image decoding for repeated renders. `Document` now keeps a
  content-addressed, LRU-bounded (64 MiB) decode cache: zooming, navigating back
  to a page, or re-rendering no longer re-decodes the same image XObject. On a
  full-page A4 scan the repeated full render drops ~34 % (the ~260-500 ms JPEG
  decode disappears from repeat renders). The cache key hashes the raw stream
  bytes plus the full image dictionary and re-verifies equality on every hit, so
  a hash collision can never return wrong pixels; only streams whose dictionary
  has no indirect references are cached, so an edited document can never serve a
  stale image. Output is **bit-identical** (verified byte-for-byte on repeated
  renders). No new dependency; public API unchanged. `Document` is now
  `!Send`/`!Sync` (interior mutability via `Rc<RefCell>`); the workspace crates
  (core, wasm, ocr-rten) do not move it across threads.

## [0.126.5] - 2026-12-12

### Improved

- Faster PNG encoding for scanned/image-heavy pages. The from-scratch DEFLATE
  encoder reduces its LZ77 match search from 128 to 16 probes per position,
  compares match candidates in 8-byte blocks instead of byte-by-byte, and defers
  the Adler-32 modulo to 5552-byte blocks (zlib NMAX). On a full-page A4 scan the
  DEFLATE stage is ~4.6× faster and a full text-free page render ~3× faster.
  Output is **bit-identical** (PNG is lossless — only the IDAT stream changes,
  +6.4 % bytes); the filtered residue stream and decoded pixels are unchanged.
  No third-party dependency added; public API unchanged.

### Fixed

- Corrected the `crypto` module documentation: AES/MD5/SHA-256/RSA wrap audited
  RustCrypto crates (RC4 remains from scratch), not "zero dependencies".

## [0.126.4] - 2026-12-12

### Fixed

- Opaque image blits in Normal compositing copy texels directly instead of
  running the floating-point blend path per pixel. Output is pixel-identical;
  scanned-page rasterisation is faster.

## [0.126.2] - 2026-12-12

### Fixed

- Decode JPEG Huffman symbols with canonical per-length code bounds instead of
  per-bit hash lookups. Native decode of the verified 2016×2841 scanned page
  drops from ~1.27 s to ~0.36 s with byte-identical RGBA output.

## [0.126.1] - 2026-12-12

### Fixed

- Restore the published `@qrcommunication/gigapdf-lib` package after `0.126.0`
  accidentally shipped the application's `pdf-engine` wrapper (workspace
  dependencies, no engine WASM). `0.126.1` is the real Rust→WASM engine + SDK.
- Render only image XObjects actually invoked by a page's `Do` operators.
  Inherited or shared resource dictionaries no longer force every unused page
  image to be decoded before painting; a 13-page image-only document no longer
  decodes all 13 scans to display its first page.
- Cache the 64 inverse-DCT cosine values instead of evaluating them inside every
  8×8 block's inner loops, and build release artifacts with speed optimization
  (`opt-level = 3`) instead of size optimization. JPEG decoding is substantially
  faster while producing byte-identical RGBA output, verified against a
  2016×2841 scanned page.

## [0.125.71] - 2026-12-08

### Added

- Render Excel Volume-HLC and Volume-OHLC charts from their canonical sibling
  `barChart` + `stockChart` groups, detected structurally rather than by series
  names. Draw volume columns and HLC/OHLC prices in two aligned panes with
  independent value scales, shared categories/gap width and accessible data.
- Preserve candles, doji, high-low/drop lines, labels and original legend order;
  volume never widens the price range. Invalid arities, unequal lengths,
  non-finite values and negative volumes retain explicit fallbacks. A bare
  five-series `stockChart` remains schema-invalid. Public SDK API unchanged.

## [0.125.70] - 2026-12-08

### Added

- Route legacy XLS Bar/Column groups carrying a BIFF `Chart3d` record through
  the native 3D renderer instead of flattening them to 2D. Read the group-level
  `Chart3DBarShape` (`0x105F`) riser/taper bytes into all six box, cylinder,
  cone and pyramid shapes, including both `ToMax` variants and horizontal bars.
- Transpose `fTranspose`, `fStacked`, `f100`, `pcGap` and `pcOverlap`; `f100`
  only applies with `fStacked`, and shape records without `Chart3d` or on other
  plot groups are ignored as MS-XLS requires. Invalid shapes use the box default.
  Other 3D plot routing, `Chart3d` gap-depth and overlap application remain
  documented limits. Public SDK API unchanged.

## [0.125.69] - 2026-12-08

### Added

- Render horizontal OOXML 3D bars natively in every marker shape: box, cylinder,
  cone, coneToMax, pyramid and pyramidToMax. Reuse the converging geometry
  through an oriented 3D projection that preserves circular cross-sections,
  world-space painter ordering and external/internal cap rules.
- Swap value and category axes correctly, with the first category on top,
  vertical value grids, left category labels, horizontal value titles and data
  labels at positive/negative value ends. Clustered, stacked and percentStacked
  groups, gap width/depth and below/opposite-side cameras are covered. Visible
  low-end box faces and cylinder caps are mirrored for negative bars, preventing
  open ends under the default camera. Unknown shapes retain explicit fallbacks.
  Public SDK API unchanged.

## [0.125.68] - 2026-12-08

### Fixed

- Remove internal cap faces at stacked cone/pyramid joins so high-magnitude
  differences no longer expose lightened crescents through neighbouring
  segments. Preserve outer base faces and legitimate terminal `ToMax` plateaus,
  including negative and percent-stacked piles.
- Render the square base of pyramids viewed from below, matching the existing
  cone behaviour and avoiding see-through silhouettes. Public SDK API unchanged.

## [0.125.67] - 2026-12-08

### Added

- Render all six OOXML 3D bar marker shapes natively: `cone` and `pyramid`
  converge at the data value, while `coneToMax` and `pyramidToMax` are truncated
  toward the axis maximum as specified by ECMA-376. Project circular caps with
  Bézier arcs, taper pyramids in both horizontal axes, preserve negative values
  and keep stacked segments on one continuous converging silhouette.
- Horizontal 3D bars and unknown shapes retain explicit fallbacks. BIFF does not
  yet read its separate bar-shape record; flat shading, perspective and stacked
  converging silhouettes remain documented rendering choices. Public SDK API
  unchanged.

## [0.125.66] - 2026-12-08

### Added

- Render OOXML and BIFF Surface charts as projected category × series × value
  meshes with stable painter ordering, filled bands or wireframe, signed non-zero
  Z scales, projected axes, series labels, a five-swatch Z legend and accessible
  data. Share the 3D projection with other chart types; BIFF reads SURF fill flags
  and the optional `3D` view record.
- Omit incomplete cells rather than inventing zeroes and downsample dense meshes
  uniformly to at most 2,500 quads. Empty or single-row matrices retain explicit
  fallbacks. Theme/bandFmt colours, lighting, textures and wall styles are not
  reproduced: a documented fixed blue ramp, flat walls and approximate BIFF
  perspective mapping are used instead. Public SDK API unchanged.

## [0.125.65] - 2026-12-08

### Added

- Render OOXML bar/line/area/pie 3D charts with pre-projected vector geometry,
  painter ordering, projected walls/axes, flat face shading, legends and accessible
  data. Honor `view3D` rotations, height/depth, right-angle/perspective options;
  column box/cylinder shapes, clustered/stacked/percent groups, line/area depth
  planes and extruded pie slices with `firstSliceAng`.
- Document the non-published Excel camera mapping, empirical right-angle oblique
  projection and flat shading as rendering choices rather than proven 1:1 parity.
  Horizontal 3D bars, cone/pyramid/unknown shapes and unsupported 3D wall/series
  options retain explicit fallbacks or documented omissions; Surface remains a
  fallback in this release. Public SDK API unchanged.

## [0.125.64] - 2026-12-08

### Added

- Render OOXML `ofPieChart` natively as pie-of-pie or bar-of-pie vector geometry.
  Resolve auto/position/value/percentage/custom splits, clamp secondary size,
  aggregate the primary Other wedge, draw the secondary pie or stacked bar,
  optional series-line connectors, original-category legends, labels and the
  accessible data table.
- Render OOXML `stockChart` natively for canonical three-series HLC and
  four-series OHLC data: true non-zero value ranges, high-low lines, close ticks,
  up/down candlesticks, doji lines, drop lines, gap width, axes, legends and data
  tables. Invalid arities/lengths and Volume-* variants keep explicit fallbacks;
  mixed plot groups remain Combination. Public SDK API unchanged.

## [0.125.63] - 2026-12-08

### Added

- Render OOXML Column+Line combinations natively with per-series plot kinds,
  grouped columns, overlaid value lines/markers, one value axis, one category set,
  one legend and the accessible data table. Other mixed types retain the explicit
  Combination fallback; BIFF combinations remain unchanged.
- Reconstruct strict rectangular PowerPoint 97–2003 Escher cell groups as native
  editable tables, including master-table inheritance, geometric cell placement,
  text spans, widths/heights, fills, per-cell borders and vertical alignment.
  Conservative detection requires at least four complete non-overlapping span-1
  cells; merged, tiny and decorative groups retain the historical shape fallback.
- Import Word 97–2003 lists through FIB `PlfLst`/`PlfLfo`, LVL/LFOLVL and PAPX
  `sprmPIlfo`/`sprmPIlvl`: ordered/bullet markers, levels, single-placeholder
  affixes, starts and start overrides. Missing FIB pairs safely mean absent
  structures; formatting overrides, multi-level text templates and table-cell list
  grouping remain limited.
- Expand BIFF number formats across locale-independent built-in number, percent,
  scientific, fraction, date/time, text, negative and accounting families. Honor
  XF `fAtrNum` parent-style inheritance with cycle guards and decode custom FORMAT
  strings across CONTINUE and BIFF5. Locale-dependent built-ins remain General
  rather than inventing locale-specific codes. Public SDK API unchanged.

## [0.125.62] - 2026-12-08

### Fixed

- Detect every OOXML plot container generically. Unknown chart types (ofPie,
  stock, 3D variants and future types) now preserve an explicit type label,
  chart title and accessible data table instead of inheriting the default Line
  renderer. Mixed recognized plot types are identified as Combination and are no
  longer fused into the first type's geometry.
- Repeated groups of the same recognized type retain their existing rendering;
  all simple chart types and XLSX/PPTX reference resolvers remain unchanged.
  BIFF combinations keep their equivalent explicit fallback. Native rendering of
  these unsupported and mixed types remains future work. Public SDK API unchanged.

## [0.125.61] - 2026-12-08

### Added

- Render filled RadarArea charts natively from BIFF `RadarArea` records and OOXML
  `radarStyle="filled"`. Reuse the radar spokes/rings/categories/legend and add
  filled series polygons with series-colour outlines and accessible data tables;
  standard/marker Radar charts remain outline-only.
- Detect OOXML `surfaceChart` and `surface3DChart`, including wireframe variants,
  and preserve title/type plus an accessible data table instead of silently
  drawing false Line polylines. Surface 3D mesh/projection remains unrendered;
  BIFF Surface keeps its existing explicit fallback. Public SDK API unchanged.

## [0.125.60] - 2026-12-08

### Added

- Decode BIFF `NAME` records for uncached PPTX charts backed by embedded XLS.
  Support Unicode global and sheet-local names, local shadowing, base-class
  `PtgRef`/`PtgArea` 2D and `PtgRef3d`/`PtgArea3d` references, `PtgUnion`, and
  bounded `PtgName` aliases with cycle detection. Reuse the same A1 range/union
  resolver, cell budgets and lazy/cache behavior as XLSX.
- Convert model and defined names in one CFB/BIFF pass. Built-in names,
  constants, functions, dynamic expressions, V/A token classes, `PtgNameX` and
  unsupported relative token forms remain unresolved without fabrication.
  Public SDK API unchanged.

## [0.125.59] - 2026-12-08

### Added

- Resolve whole-column and whole-row chart references (`A:A`, `$A:$A`, `1:1`,
  multi-column/row spans) for XLSX and embedded XLSX/XLS workbooks, including
  unions and defined-name definitions. Clamp open axes to the actual non-empty
  cells in the selected rows/columns rather than the Excel grid; empty selections
  yield no data and lazy/cache behavior is unchanged.
- Apply the 100,000-cell total budget after clamping and across unions, rejecting
  excessive sparse spans without fabrication. Add checked chart-specific A1
  conversion: XFD is accepted exactly, XFE/overflow are rejected and defined names
  remain distinguishable from column references. 3D references remain unresolved.
  Public SDK API unchanged.

## [0.125.58] - 2026-12-08

### Added

- Resolve workbook defined names in XLSX and PPTX embedded XLSX chart formulas.
  Support case-insensitive global names, sheet-qualified local names with local
  shadowing, definitions containing simple ranges or unions, and bounded aliases
  (up to 8 hops with cycle detection). Preserve the 100,000-cell budget, cache
  priority and lazy workbook loading.
- Reject unknown, external, constant and dynamic definitions without fabricated
  data. BIFF `NAME` records in embedded XLS, unqualified sheet-local names and
  dynamic formulas remain unresolved. Public SDK API unchanged.

## [0.125.57] - 2026-12-08

### Added

- Resolve multi-area `c:f` chart references for XLSX and PPTX embedded XLSX/XLS
  workbooks. Support parenthesized and unparenthesized unions, sheet-grouped
  ranges and bare zones inheriting the previous sheet, with quote-aware parsing
  for commas, parentheses and escaped apostrophes in sheet names.
- Preserve union-zone order and row-major order within each zone across every
  resolver. Apply the 100,000-cell budget to the total union, reject empty or
  malformed zones and external links, and keep cache/lazy-loading behavior
  unchanged. Defined names, whole-row/column ranges and 3D references remain
  unresolved. Public SDK API unchanged.

## [0.125.56] - 2026-12-08

### Added

- Resolve uncached PPTX chart formulas from legacy embedded `.xls` workbooks as
  well as XLSX. Parse the OLE2/BIFF package through the existing `xls_to_model`
  reader and feed its named typed sheets into the same bounded A1 resolver,
  including quoted cross-sheet references, in model and direct HTML. Lazy loading
  and full-cache priority are unchanged; invalid binaries invent nothing.
- Binary OOXML `.xlsb` and other embedding types remain cache-only. Legacy XLS
  formula evaluation remains limited to the values recovered by the existing BIFF
  reader. Public SDK API unchanged.

## [0.125.55] - 2026-12-08

### Added

- Resolve uncached PPTX chart references through the chart's `externalData`
  relationship to an embedded XLSX workbook, in both editable model and direct
  HTML. The workbook is decompressed and parsed lazily only when the first field
  actually lacks a cache; fully cached charts never open the embedding. Reuse the
  bounded typed-cell resolver, including quoted cross-sheet A1 references.
- Read package bytes only and never fetch external URLs. Missing, invalid or
  non-XLSX embeddings preserve cache-only behavior without fabricated data.
  Binary `.xls` embeddings, external workbook links and `autoUpdate` refreshes
  remain unsupported. Public SDK API unchanged.

## [0.125.54] - 2026-12-08

### Added

- Resolve uncached XLSX chart `c:f` references against typed workbook cells in
  both the editable model and direct HTML. Cover series names, categories,
  values, X/Y and Bubble sizes, bounded single A1 ranges, quoted sheet names and
  cross-sheet references in row-major order. Existing caches keep absolute
  priority; each referenced worksheet is parsed lazily once per chart.
- Reject external-workbook links, invalid references and non-numeric numeric
  fields without inventing data. Ranges are capped at 100,000 cells. PPTX remains
  cache-only; unions, defined names and whole-row/column ranges remain unresolved.
  Public SDK API unchanged.

## [0.125.53] - 2026-12-08

### Fixed

- Uniformly scale and centre native OOXML chart canvases inside their PPTX and
  XLSX anchors instead of overflowing or clipping at 480×300 pt. Preserve circles
  and aspect ratio with letterboxing, scaling vector segments, block frames,
  label fonts, stroke widths and dash patterns together. Frameless accessible
  data tables remain unchanged; SmartArt keeps its existing translation path.
- Direct XLSX/PPTX HTML now serializes the final scaled geometry and font sizes,
  with no reliance on unsupported CSS transforms. Degenerate anchors retain the
  historical translation fallback. Public SDK API unchanged.

## [0.125.52] - 2026-12-08

### Added

- Parse OOXML Bubble charts as Bubble rather than silently falling back to a
  false Line chart. Resolve cached X/Y/size values and multiple series; support
  both area-proportional and width-proportional sizing plus `bubbleScale`
  (clamped to 0–300%, non-finite input uses the default). Preserve the accessible
  Series/X/Y/Size table and skip invalid sizes.
- Resolve anchored XLSX worksheet → drawing → chart relationships in both
  `xlsx_to_model` and direct XLSX HTML, rendering every chart type already
  supported by the shared parser, including Bubble. PPTX uses the same new Bubble
  parser through its existing chart relationships. Existing XLSX image anchors
  retain their rendering.
- Charts keep their native canvas inside the anchor viewport (smaller anchors
  clip rather than rescale). The base maximum Bubble radius remains 12 pt;
  uncached references stay unresolved and 3D styling remains flattened. Public
  SDK API unchanged.

## [0.125.51] - 2026-12-08

### Added

- Render legacy BIFF Bubble charts as native vector circles with real X/Y cell
  references, including cross-sheet ranges. Bubble areas are proportional to the
  positive finite size values (default Excel area policy), with a documented
  12 pt maximum display radius. An accessible long-format table preserves
  Series, X, Y and Size; invalid sizes draw no bubble and leave an empty Size
  cell. If every size is unresolved, retain the explicit Bubble fallback.
  Width-based sizing, bubbleScale, 3D/labels and edge clipping remain limited;
  public SDK API unchanged.

## [0.125.50] - 2026-12-08

### Fixed

- Interpret BIFF `BRAI` links according to their chart group: Scatter uses id 1
  for horizontal X values and id 2 for vertical Y values, including cross-sheet
  references. A Scatter size link (id 3) now identifies a Bubble chart and keeps
  an explicit, accessible fallback instead of silently discarding bubble sizes
  and drawing a false Scatter plot. Bubble geometry, and X/size columns in that
  fallback table, remain unsupported. Public SDK API unchanged.

## [0.125.49] - 2026-12-08

### Added

- Preserve BIFF Scatter `AI rt=3` X-value ranges, including EXTERNSHEET references
  across worksheets. Marker positions now use the real non-linear X scale through
  an internal XY chart constructor; missing X ranges retain historical 1..n index
  spacing. Bubble sizes and fallback-table X columns remain unsupported.

## [0.125.48] - 2026-12-08

### Added

- Render BIFF horizontal bars, lines, pies, areas, scatter plots and radar charts
  through a generic internal chart-from-cells constructor, for both embedded and
  standalone chart sheets. Preserve titles, categories, series and cross-sheet
  references; Surface, RadarArea, combinations and malformed records keep the
  explicit title/type/data-table fallback. No public SDK API changes.

## [0.125.47] - 2026-12-08

### Fixed

- Detect BIFF plot-type records and stop rendering horizontal bars, lines, pies,
  areas, scatter/radar/surface and combination charts as false column charts.
  Unsupported plot types retain their cached title, an explicit type label and an
  accessible data table; vertical-column rendering remains unchanged.

## [0.125.46] - 2026-12-08

### Added

- Import standalone BIFF chart sheets instead of materialising them as empty
  worksheets. Resolve their source ranges against the workbook's real data sheets,
  including internal EXTERNSHEET references, while preserving ordinary worksheets,
  embedded charts and drawing records. Chart-sheet names become visible page
  headings; unavailable external-workbook series are omitted explicitly.

## [0.125.45] - 2026-12-08

### Fixed

- Preserve text-less PPTX `bevel` presets as independently filled vector surfaces
  instead of a plain bounding rectangle, retaining their frame, literal adjustment
  and lightened/darkened face colours without changing the model JSON format.
  Band shading uses a documented fixed top-left 50% tint/shade convention; a
  text-bearing TextBox keeps its single outer paint silhouette.

## [0.125.44] - 2026-12-08

### Added

- Decode every page of baseline multi-IFD TIFF documents. Image→model and
  image→PDF now emit one page per IFD with distinct PNG resources and per-page
  dimensions instead of rejecting the document. IFD walking is cycle-guarded,
  offset-checked and limited to 64 Mi accumulated pixels; single-image TIFF uses
  retain their existing first-page behavior.

## [0.125.43] - 2026-12-08

### Fixed

- Omit fully clipped zero-area text from reconstructed blocks and converted
  content instead of resurrecting invisible Form XObject text. The deep element
  view retains the addressable clipped element and its clip metadata; visible
  degenerate rules without a clip remain eligible for reconstruction.

## [0.125.42] - 2026-12-08

### Fixed

- Apply each Form XObject's own `/BBox` as an implicit clip during editable
  reconstruction. Transform its corners through the form `/Matrix` and active CTM,
  intersect the result with the inherited parent clip, and collapse out-of-box
  nested text bounds just like the rasterized page.

## [0.125.41] - 2026-12-08

### Security

- Cap decoded JPEG, GIF and AVIF images at 64 Mi pixels and reject hostile
  dimensions with checked arithmetic before large allocations. Accumulated GIF
  animation frames share a 64 Mi-pixel retained-frame budget; exceeding it fails
  explicitly instead of returning a silently truncated animation.
- Cap every PDF page-rendering variant and the soft-mask/standalone-shading
  reconstruction paths at 64 Mi output pixels before canvas allocation. Reject non-finite page dimensions/scales and oversized outputs with
  normal engine errors while preserving existing rendering at ordinary sizes.

## [0.125.40] - 2026-12-08

### Fixed

- Restore the complete PDF graphics and text state across `q`/`Q`, restore every
  clipping level, avoid emitting clip-only paths as editable artwork, apply text
  rise to reconstructed segments, and propagate parent clips into Form XObjects.
- Accept baseline and progressive 8-bit JPEG frames, ignore mismatched soft masks,
  and reject multi-page TIFF explicitly rather than silently dropping later pages.
- Preserve cached DOC field results without their instructions, emit every DOC
  picture placeholder including images inside table cells, and use the MS-XLS
  built-in number formats 5–8 without invented currency symbols.
- Resolve legacy PPT scheme-indexed text colours through `ColorSchemeAtom` and
  preserve Office/ODF flowchart decision, off-page connector and input/output
  geometry.
- Preserve ODF spaces, tabs and line breaks on ODT/ODS import and export, retain
  XLSX inline-string padding, enforce OOXML worksheet bounds, and translate simple
  OpenFormula references to Excel A1 syntax outside quoted strings.
- Bound ZIP64 offset arithmetic, RTF font/palette/pixel allocation, and CFB
  DIFAT/FAT amplification on malformed input.

## [0.125.39] - 2026-12-08

### Fixed

- Preserve PPTX `diagStripe` quadrilaterals with the literal `adj` horizontal and
  vertical offsets instead of becoming a bounding rectangle.

## [0.125.38] - 2026-12-07

### Fixed

- Preserve PPTX `plaque` outlines with four concave quarter-circle Bézier corners
  and the literal shorter-side `adj` radius.

## [0.125.37] - 2026-12-07

### Fixed

- Preserve PPTX `star8` outlines with all sixteen ECMA vertices and the literal
  `adj` inner radius instead of becoming a bounding rectangle.

## [0.125.36] - 2026-12-07

### Fixed

- Preserve PPTX `star7` outlines with all fourteen ECMA vertices and the literal
  `adj` inner radius instead of becoming a bounding rectangle.

## [0.125.35] - 2026-12-07

### Fixed

- Preserve PPTX `mathMultiply` outlines with all twelve ECMA vertices, the
  rectangle-angle geometry and literal `adj1` arm thickness.

## [0.125.34] - 2026-12-07

### Fixed

- Preserve PPTX `mathMinus` outlines with their reduced horizontal extent and
  literal `adj1` vertical thickness instead of a full bounding rectangle.

## [0.125.33] - 2026-12-07

### Fixed

- Preserve PPTX `mathPlus` outlines with all twelve ECMA vertices, their reduced
  bounding extent and the literal `adj1` arm thickness.

## [0.125.32] - 2026-12-07

### Fixed

- Preserve PPTX `star6` outlines with all twelve ECMA vertices and the literal
  `adj` inner radius instead of becoming a bounding rectangle.

## [0.125.31] - 2026-12-07

### Fixed

- Preserve PPTX `star4` outlines with all eight ECMA vertices and the literal
  `adj` inner radius instead of becoming a bounding rectangle.

## [0.125.30] - 2026-12-07

### Fixed

- Preserve PPTX `star5` outlines with the ten normalized DrawingML vertices and
  the literal `adj` inner radius instead of becoming a bounding rectangle.

## [0.125.29] - 2026-12-07

### Fixed

- Preserve PPTX `pentagon`, `hexagon` and `octagon` outlines with exact regular
  vertices and literal `adj` offsets where applicable. Equivalent ODP/ODG enhanced
  custom shapes reuse the default pentagon/hexagon/octagon geometry instead of
  becoming bounding rectangles.

## [0.125.28] - 2026-12-07

### Fixed

- Preserve PPTX `parallelogram`, `trapezoid`, `homePlate` and `chevron` as their
  exact polygons with literal `adj` offsets. Slanted sides, the homePlate point,
  and both chevron points now use the ECMA shorter-side formulas and main-axis
  bounds instead of becoming bounding rectangles.

## [0.125.27] - 2026-12-07

### Fixed

- Preserve PPTX `snip1Rect`, `snip2SameRect`, `snip2DiagRect` and `snipRoundRect`
  outlines. Literal adjustments now produce the authored diagonal corner cuts,
  including same-side and diagonal placements; the mixed preset retains its rounded
  top-left and snipped top-right corners instead of a sharp bounding rectangle.

## [0.125.26] - 2026-12-07

### Fixed

- Preserve PPTX `round1Rect`, `round2SameRect` and `round2DiagRect` outlines with
  their corner-specific radii. Literal `adj`/`adj1`/`adj2` values select the exact
  rounded top-right, top/bottom, or diagonal corners instead of falling back to a
  sharp rectangle; zero-radius corners remain sharp as authored.

## [0.125.25] - 2026-12-07

### Fixed

- Preserve PPTX `roundRect` corners and literal `a:avLst` `adj` radius instead of
  painting a sharp rectangle. The ECMA radius is pinned to 0..50000 of the shorter
  side and each quarter-circle corner becomes a cubic Bézier. ODP/ODG
  `round-rectangle` custom shapes use the same default rounded geometry.

## [0.125.24] - 2026-12-07

### Fixed

- Preserve PPTX `leftRightArrow` and `upDownArrow` as their true ten-vertex paths
  instead of bounding rectangles. Literal `adj1`/`adj2` values control the central
  shaft and both arrowheads, with head lengths bounded to half the main axis as
  required by the ECMA double-arrow guide formulas.

## [0.125.23] - 2026-12-07

### Fixed

- Honour literal PPTX `a:prstGeom/a:avLst/a:gd` values for single-arrow `adj1`
  and `adj2`. Custom shaft widths and head lengths now drive the ECMA guide
  formulas for right, left, up and down arrows instead of always using 50000;
  values are finite-checked and clamped to the prescribed geometry bounds.

## [0.125.22] - 2026-12-07

### Fixed

- Preserve PPTX `rightArrow`, `leftArrow`, `upArrow` and `downArrow` outlines and
  equivalent ODP/ODG enhanced custom shapes using the ECMA default adjustments
  (`adj1 = adj2 = 50000`). The seven-vertex paths honour the shorter-side head
  length and shaft proportions instead of becoming bounding rectangles. Custom
  non-default adjustment values remain a separate limitation.

## [0.125.21] - 2026-12-07

### Fixed

- Preserve exact polygon outlines for PPTX `triangle`, `rtTriangle` and `diamond`
  presets and equivalent ODP/ODG enhanced custom-shape types. Their real vertices
  now survive model reconstruction and direct Office→PDF instead of being replaced
  by the shape's bounding rectangle; fill, stroke and placement are unchanged.

## [0.125.20] - 2026-12-07

### Fixed

- Preserve PPTX `a:off` positions in the model's native top-down page coordinates
  instead of mirroring every frame vertically. This covers shapes, pictures,
  tables, inherited placeholder geometry, nested groups, charts and SmartArt.
  Graphic canvases now align their top-left origin directly with the resolved
  `graphicFrame`, preserving their internal layout through `modelToPdf` and
  Office re-export.

## [0.125.19] - 2026-12-07

### Fixed

- Preserve the original orientation of PPTX `a:custGeom` freeform paths in model
  reconstruction. Move, line, cubic and degree-elevated quadratic coordinates are
  scaled from path-guide space into the model's native top-down local frame
  without the former vertical flip, so `modelToPdf` and Office re-export retain
  asymmetric custom shapes.

## [0.125.18] - 2026-12-07

### Fixed

- Keep ODP/ODG positioned frames and draw shapes in the model's native top-down
  page coordinates instead of mirroring their vertical position. Group offsets,
  transform-derived origins, explicit line/connector endpoints, and
  `draw:points` polylines/polygons now survive model reconstruction, `modelToPdf`,
  and Office re-export without a vertical flip.

## [0.125.17] - 2026-12-07

### Fixed

- Preserve the actual geometry of ODF `draw:path` elements in ODP and ODG imports.
  `svg:d` path commands, including lines, quadratic/cubic Béziers and elliptical
  arcs, are mapped through `svg:viewBox` into the shape's top-down local frame for
  both model reconstruction and direct ODP→PDF instead of a bounding rectangle.

## [0.125.16] - 2026-12-07

### Fixed

- Preserve fills, strokes, gradients and dash patterns on ODP draw shapes that
  contain text. Model imports keep the existing `TextBox` behavior and attach the
  shape paint; direct ODP→PDF conversion draws the same geometry behind the text
  instead of silently discarding its background and outline.

## [0.125.15] - 2026-12-07

### Fixed

- Resolve named ODF `<draw:stroke-dash>` definitions referenced by graphic styles
  in ODP and ODG imports. `draw:dots1`/`dots2` counts, lengths, and distance are
  converted to point-based on/off `Shape.dash` arrays for both model reconstruction
  and the direct Office→PDF path instead of falling back to solid strokes.

## [0.125.14] - 2026-12-07

### Fixed

- Preserve standalone `sh` shading paints during model reconstruction. Each paint
  is isolated with its exact graphics state and clip, rendered over black/white at
  2× to recover alpha, automatically cropped to its painted bounds, and inserted
  in paint order as an RGBA resource instead of disappearing.

## [0.125.13] - 2026-12-07

### Fixed

- Honour the ExtGState stroking alpha `/CA` independently from `/ca` in direct
  rendering. Flat and patterned vector strokes use their own opacity and retain
  it through model reconstruction instead of painting opaque.

## [0.125.12] - 2026-12-07

### Added

- Preserve PDF `j` line joins and `M` miter limits through direct rendering,
  optional `line_join`/`miter_limit` model fields, `GigaShape`, JSON, SVG and PDF
  reconstruction. Round, bevel and bounded miter joins apply at real painted
  joins, including closed paths and active dash joins; long miters fall back to
  bevel when their ratio exceeds the limit.

### Fixed

- Keep model shape geometry in its native top-down coordinates when emitting
  SVG. Asymmetric paths, Béziers and joined polylines are no longer vertically
  flipped a second time during HTML/PDF reconstruction.

## [0.125.11] - 2026-12-07

### Fixed

- Preserve PDF type-1 function-based shadings during model reconstruction. Their
  two-dimensional colour fields are rasterised at 2× into cropped RGBA resources
  and placed at their original paint coordinates instead of collapsing to a flat
  colour. As with mesh shadings, this is a raster fidelity fallback rather than
  editable vector geometry; axial and radial gradients remain vector gradients.
- Preserve coloured and uncoloured tiling-pattern fills with the same cropped 2×
  RGBA fallback instead of reducing the whole path to the tile's first ink colour.
  The rasteriser now repeats tiles across the whole fill with `/XStep`/`/YStep`,
  clips each one to `/BBox`, and resolves a `PaintType 2` pattern's numeric base
  colour. Pathological patterns are bounded to 65,536 tiles per paint. Tiling
  geometry remains raster rather than becoming an editable repeated vector tile.
- Honour shading and tiling patterns on stroked paths. `S`, `s`, `b`, `b*`, `B`
  and `B*` paint the pattern through the real stroke coverage, and reconstruction
  uses a separate `stroke_pattern` marker to emit RGBA without inventing a fill.
  This covers axial/radial/function/mesh shadings as well as tiling patterns.
- Render PDF `/d` dash arrays with phase and continuity across each subpath
  instead of painting a solid line. Dashed strokes and their nonzero phase survive
  model JSON (`dash_phase`), HTML/SVG (`stroke-dashoffset`) and PDF reconstruction.
  Horizontal and vertical strokes also receive a nonzero SVG viewport and an
  absolutely positioned frame expanded by their stroke width.
- Accept optional `dashPhase` in `setPathStyle` and `PathStyle.dash_phase`, so an
  edited dash keeps the requested phase instead of being forced back to zero.
  Existing calls still emit phase zero.
- Honour PDF `J` line caps in direct rendering and model reconstruction. Butt,
  round (16-segment circles), and projecting-square caps survive `line_cap` in
  model JSON, `GigaShape.line_cap`, SVG `stroke-linecap`, and PDF output. Dashed
  strokes receive the selected cap on every painted dash; closed paths get none.

## [0.125.10] - 2026-12-06

### Fixed

- Preserve PDF type 4–7 mesh shadings during model reconstruction. Gouraud and
  Coons/tensor paints are rasterised at 2× into cropped RGBA resources and placed
  at their original paint coordinates instead of collapsing to a flat colour.
  The affected region is not an editable vector shape; existing axial/radial
  gradient output remains unchanged.
- Restore every bundled OCR model in the published package. `0.125.9` was built
  from an incomplete worktree and is deprecated; use `0.125.10` instead.

## [0.125.9] - 2026-12-06

### Fixed

- Preserve PDF type 4–7 mesh shadings during model reconstruction. Gouraud and
  Coons/tensor paints are rasterised at 2× into cropped RGBA resources and placed
  at their original paint coordinates instead of collapsing to a flat colour.
  The affected region is not an editable vector shape; existing axial/radial
  gradient output remains unchanged.

## [0.125.8] - 2026-12-06

### Added

- Preserve nonzero inner radii in PDF type-3 radial shadings as
  `RadialGradient.inner_radius` and `GigaRadialGradient.inner_radius`. Both radii
  use the SVG objectBoundingBox normalization, so two-circle gradients round-trip
  through model JSON, HTML and PDF without shrinking or becoming flat. Mesh
  shadings retain their existing fallback.

## [0.125.7] - 2026-12-06

### Added

- Carry PDF type-3 radial shading patterns with a zero-radius inner circle
  through the unified model and `GigaRadialGradient`. Centre and focal point use
  bounding-box fractions, radius uses the bbox diagonal, and `/Extend` survives
  JSON round-trips. HTML and model-to-PDF rendering emit a real radial gradient
  instead of the flat representative colour. Nonzero-inner-radius radial and
  mesh shadings retain their existing flat fallback.

## [0.125.6] - 2026-12-06

### Added

- Preserve unusually wide physical gaps between distinct inline runs as optional
  `InlineRun.width_pt` metadata in model JSON and `GigaInlineRun.width_pt` in the
  SDK. HTML emits an empty inline-block of the exact width, and the native HTML
  layout now reserves that width without adding another space. Ordinary spaces
  and Office output are unchanged; the field is display-only and ignored by
  Office exporters.

### Fixed

- Split reconstructed lines at baseline changes, moderate gaps between mixed-size
  elements, and three-line-height column gutters. Avatars, names, roles,
  counters, chips, and independent columns no longer fuse into one text block.
- Reject borderless table candidates whose rows straddle the boundary of an
  independent filled card, preventing decorative panels from becoming false
  tables that displace headings and body text.
- Keep the internal left alignment of multiline paragraphs in right-hand
  columns. Page-position centre/right inference is now limited to isolated
  one-line blocks as documented.
- Honour empty `display:inline-block` elements with an explicit CSS width in the
  native renderer, restoring exact chip and label spacing in model-to-PDF output.

## [0.125.5] - 2026-12-06

### Fixed

- Remove phantom trailing spaces between adjacent inline spans and stop nowrap
  lines wrapping because of them. Measure each inter-word space in the preceding
  word's own font/style instead of a default face, including justification and
  float layouts. Real boundary spaces remain in their measured token instead of
  being trimmed away. `nowrap` no longer wraps even at sibling-span boundaries,
  while explicit `<br>` line breaks still take effect.

## [0.125.4] - 2026-12-06

### Fixed

- Emit `font-weight:400` for regular model runs without an explicit weight, so
  parent headings cannot select a bold subset with different glyphs/metrics.

## [0.125.3] - 2026-12-06

### Added

- Carry each reconstructed block's optional `paint_order` through model JSON and
  the SDK. Positioned HTML/PDF export follows these source paint indices when
  every frame is keyed, so a full-page image painted between text layers keeps
  its real z-order; mixed-layer text lines are split before grouping, while
  reading order for Office exports remains unchanged.

### Fixed

- Remove text runs completely covered by a later opaque image before grouping
  text blocks. The final painted layer survives without stale duplicates in both
  positioned PDF and reflowed Office exports.
- Preserve ExtGState soft masks in PDF model round-trips by baking only the
  masked vector paint into a cropped RGBA resource (two-pass alpha recovery).
  The reconstructed PDF retains the masked appearance instead of the raw fill;
  the rasterised region is no longer an editable vector shape.

## [0.125.2] - 2026-12-06

### Added

- Transport PDF axial shading-pattern fills through the unified model and back to
  PDF as real gradients. `Gradient.axis` preserves the exact bbox-relative axis,
  with `angle_deg` retained as a fallback; colour stops survive JSON round-trips.
  Radial/mesh shadings and soft masks retain their existing fallbacks.

### Fixed

- Keep non-white full-page vector fills during PDF model reconstruction. The
  Office white-base-coat filter no longer erases actual dark/coloured page
  backgrounds.
- Embed the exact host/model-provided font program even when its family is named
  Arial/Helvetica/Times/Courier. The HTML/PDF renderer no longer collapses these
  faces to base-14 references, preserving covered Unicode glyphs such as `≠`.
  The legacy public `embed_font` base-14 optimisation remains unchanged.

## [0.125.1] - 2026-12-06

### Fixed

- Skip pixel decoding for direct opaque JPEG images during model reconstruction;
  the 13-page scanned DIETRICH fixture drops from 4m40s to 137ms in the native
  diagnostic while retaining every image resource.
- Assign clipped full-bleed images by their visible top during pagination, so a
  backdrop extending slightly above its page no longer disappears or moves to
  the previous page.

## [0.125.0] - 2026-12-06

### Added

- Preserve embedded TrueType/OpenType font programs, their `/BaseFont` aliases,
  exact CSS weights and italic variants in the unified model JSON. `modelToPdf`
  reuses those faces during measurement and painting instead of silently
  substituting a generic family. `restyleRun` and `insertRun` accept
  `font_weight` and keep it coherent with the legacy `bold` flag.

### Fixed

- Keep source line breaks in positioned PDF text without automatic rewrapping,
  preserve hyphenated family names such as `MS-PGothic`, share identical image
  XObjects across pages and retain opaque source JPEG bytes instead of inflating
  them into Flate-encoded rasters.

## [0.124.1] - 2026-12-06

### Added

- `imageElements()` reports each figure's current alternative text, and
  `setImageAlt(page, index, text)` addresses an image by the same unified element
  index used by the editor's move/delete operations.
- Document the accessible-PDF export flow in the SDK and application guides.

## [0.124.0] - 2026-12-06

### Added

- Legacy DOC/XLS/PPT readers recover structured text, formatting, tables, images,
  slide geometry and notes; BIFF column charts resolve their cell ranges into
  native vectors plus accessible data tables, and PPT slides inherit non-
  placeholder master content.
- Image alternative text round-trips through Office, RTF and ordinary tagged PDF
  exports. GigaPDF multi-sheet CSV markers reimport sheet names and typed values.

### Fixed

- Preserve embedded chart previews and render their WMF/EMF text with real
  TrueType outlines instead of placeholder boxes.
- Honour explicit line breaks and faux-bold during model→PDF rendering, keep
  mixed-content pagination intact, and avoid quadratic PDF object growth when
  replacing page content.
- Recover ordinary Unicode mappings for private-use `/ToUnicode` entries when the
  embedded font cmap provides an equivalent non-private mapping.

## [0.123.1] - 2026-12-03

### Security

- Bound Boa JavaScript loops, PDF parser recursion, DEFLATE expansion and ZIP
  entry/archive sizes to prevent memory and CPU exhaustion on crafted inputs.
- Bound OCR HTTP request lines and headers, and apply I/O timeouts.
- Migrate RSA/CMS signing to current RustCrypto releases, removing the Marvin
  attack advisory from the dependency tree.

### Fixed

- Preserve PAdES signing and timestamping after the RSA/CMS migration.
- Group rectangle coordinates in the reconstruction overlap helper to keep the
  workspace Clippy-clean under `-D warnings`.

## [0.123.0] - 2026-11-24

### Fixed — RTL parentheses mirroring in text extraction

`reorder_visual_rtl` now applies Unicode bidi-mirrored bracket substitution
after reversing visual-order Hebrew/Arabic runs. Parentheses, square brackets,
curly braces and all 64 Unicode `Bidi_Mirrored` pairs are correctly oriented
in the extracted logical-order text. Previously, a simple `chars().rev()` left
bracket characters in their visual positions, producing reversed parentheses
around RTL text in the editor overlay. (8 new tests covering ASCII, CJK,
fullwidth and nested bracket pairs.)

### Fixed — Duplicate text removal in reconstruction pipeline

`runs_from_elements` now deduplicates overlapping text runs with identical
decoded content but different font sizes before emitting `ReconRun`s. Pitch
decks and similar documents that layer shadow/glow copies of text at different
sizes no longer produce duplicated text in extraction output. The run closest
to the page's body font size is kept; decorative copies are discarded. (7 new
tests covering shadow removal, same-size preservation, triple-layer dedup.)

## [0.122.0] - 2026-10-28

### Added — 1:1 element metadata for host overlays

The element extractors now carry everything a host overlay needs to redraw a
page element exactly as the content stream paints it (all serialized by the
WASM JSON bridge):

- **Text** (`TextElementInfo`): `fillAlpha`, `blendMode`, `strokeColor`,
  `renderingMode` (`Tr`), and the matrix decomposed as
  `rotate · scale · skewX` (Fabric.js `qrDecompose` convention, exact
  round-trip; `scaleY` signed, `skewY` always `0`).
  Text rise (`Ts`) is parsed and applied to both the element bounds and the
  raster placement. `TextSegment` gains `wordSpacing`, `charSpacing` and
  `totalKerning` (the sum of the `TJ` kerning adjustments inside the segment).
- **Images** (`ImageElementInfo`): `blendMode`, `scaleX`/`scaleY`,
  `skewX`/`skewY` and `clipBounds` (the active clip, reported separately so
  object-fit/layout semantics of the image box are preserved).
- **Vector paths** (`VectorPath`): `blendMode` (resolved from the ExtGState
  `/BM`), `fillRule` (from the painting operator: `f*`/`B*`/`b*` = even-odd),
  `lineCap`, `lineJoin`, `miterLimit`. Clip paths (`W`/`W*`) are tracked on a
  clip stack and element bounds are intersected with the active clip's
  axis-aligned box.
- **SDK types:** every new key is declared on the TypeScript interfaces, with
  literal unions for the closed sets (`TextRenderingMode`, `PathFillRule`,
  `PathLineCap`, `PathLineJoin`).

### Changed

- `TextElementInfo` gains `font_resolved` (`fontResolved` in JSON): `false`
  when the run's font cannot be resolved, so a host can tell a real Helvetica
  run from an unresolved one. `font_family` keeps the `"Helvetica"`
  substitution in that case (an unreleased build briefly used a
  `"__MISSING__"` sentinel there, which hosts would have used as a CSS family).
- Numeric fields of the text-elements JSON (`gp_text_elements_json`) are
  rounded to 3 decimals.

### Fixed

- **PNG output is now compressed.** `encode_png` (page rasters, `renderPage`,
  embedded/exported images) used to wrap the image in *stored*
  (uncompressed) DEFLATE blocks, so a rendered page
  weighed its full `width × height × 4` bytes. Each scanline is now filtered
  with the PNG filter (None/Sub/Up/Average/Paeth) that minimises the sum of
  absolute residuals, then compressed with the engine's own zlib encoder. A
  blank 1224×1584 page drops from 7.7 MB to well under 1 % of that.
- **Markdown and EPUB no longer paint every run black inline.** PDF-extracted
  runs always carry a colour, so every run was wrapped in
  `<span style="color:#000000">` (Markdown) or given `color:#000000` (EPUB
  XHTML) — noise in Markdown, and in EPUB it defeated the reader's dark and
  sepia themes. Black and near-black are now left to the format default; real
  colours are kept. Office exporters (DOCX/ODT/PPTX/XLSX/ODS) are unchanged.
- **EPUB navigation title is localised.** The `nav.xhtml` heading and title
  were always "Table of Contents"; they now follow the publication language
  (en, fr, de, es, it, pt, nl, he, ar, zh, ja, ru; English otherwise).
- **WASM JSON bridge:** the PDF-supplied `blend_mode` string is JSON-escaped
  in `gp_text_elements_json`; a crafted `/BM` name could otherwise break out
  of the string literal and inject keys into the host's parsed object.

## [0.121.0] - 2026-07-06

### Fixed — PDF→Office export layout fidelity

End-to-end fidelity pass driven by a real-world letter (letterhead + logo,
right-aligned date, centred title, mixed-style body, right-aligned signature,
small centred footer) whose DOCX export came out visually destroyed. Seven
reconstruction/export defects, each pinned by a test:

- **Phantom two-column verdict.** A one-column letter's right-hugging blocks
  (date, signature) + a shifted letterhead read as two columns → `w:cols
  num="2"` re-flowed the whole export. Full-measure text blocks crossing the
  would-be gutter inside the sides' shared vertical band now VETO the split.
- **Body font size biased by letterhead shrapnel.** The per-run median let
  many tiny 8pt runs out-vote the 10pt prose, so heading promotion
  (`size ≥ body×1.15`) stamped the whole body as headings. The median is now
  character-weighted (the size most of the TEXT is set in).
- **Page-background fill exported as content.** The renderer's unstroked
  full-page white rectangle became a Shape block: it blanked the first
  exported page and dragged the estimated page margins to ~0 — poisoning
  every re-anchored indent (`w:ind left="3033"`-style shifts on everything).
  Unstroked ~full-page fills are dropped; invisible paths (no fill, no
  stroke — `re W n` clip rects) are dropped too; and `estimate_page_margins`
  now only reads CONTENT blocks (never shapes).
- **Line spacing exploded (`w:line="737"`, 3.07×).** `line_height` was the
  page-wide leading (really the inter-paragraph gap on a sparse letter)
  divided by the biased body size. It is now this paragraph's own baseline
  step over its own font size, clamped to plausible ratios.
- **Phantom first-line indents.** The opener was measured against the
  page-wide group left, so a block simply POSITIONED right of the prose (a
  letterhead beside a logo) exported `w:firstLine` on top of `w:ind` and
  shifted twice. A first-line indent now means the opener jutting past the
  paragraph's OWN continuation lines; single-line paragraphs never carry one.
- **No alignment intent (`w:jc` never emitted).** Isolated one-liners (title,
  date line, signature) form their own group, so the internal-shape
  classifier always said Left. A page-position fallback now reads them
  against the page text zone: centred ⇒ `Align::Center`, right-hugging ⇒
  `Align::Right` — with zero indents (`w:jc` alone carries the position).
- **Anchored images mirrored to the wrong end of the page.** The DOCX
  exporter flipped frame Y about the page height (and the importer flipped
  symmetrically, cancelling on the docx round-trip only): a top-left logo in
  a PDF-reconstructed model exported at the bottom of the page. Model frames
  are top-down (the `pdf_from_model` convention) — both sides now pass
  offsets through unflipped.
- **Every inter-paragraph gap doubled.** The reconstruction reported each gap
  on BOTH sides (`space_after` of the upper + `space_before` of the lower)
  and Word ADDS `w:before` + `w:after` — a letter's big pre-footer gap pushed
  the footer onto a phantom second page. Gaps are now attributed once, to the
  lower paragraph's `space_before`.

2909 unit + integration tests, clippy clean.

## [0.120.1] - 2026-07-06

### Fixed

- **PDF→Office/web exports of a tagged PDF no longer collapse to bare text.**
  0.120.0 made Office→PDF tagged by default, which exposed a fidelity trap:
  `reconstruct_model` — the single reconstruction every `to_docx`/`to_odt`/
  `to_xlsx`/`to_pptx`/HTML/Markdown/RTF exporter flows through — trusted the
  `/StructTreeRoot` whenever present and let the tag-tree block list
  **short-circuit the geometric pipeline**. Tag-tree blocks carry declared
  roles but no frames, no per-run styles (one fused run whose single style
  bled over the whole paragraph), no `source_index`, no table `col_widths`
  and no placed-image frames — so exporting any converted (or Word-authored
  tagged) PDF lost formatting, images and layout, keeping only prose.
  `reconstruct_model` is now **fidelity-first: always the geometric
  pipeline**; the tag tree keeps driving **text extraction only** (`to_text`
  still reads the author's declared reading order and literal list `/Lbl`
  markers via the new tag-preferring `reconstruct_model_opts(true)` variant —
  the 0.119.0/0.120.0 reading-order and nested-marker guarantees are
  untouched, `office_lists` stays green). Pinned by
  `tests/tagged_export_fidelity.rs` (untagged/tagged twins must reconstruct
  identically rich: resolved+framed images, per-run colors without bleed,
  geometric table metrics, framed text blocks, editable `source_index`).

## [0.120.0] - 2026-07-05

### Changed

- **Office→PDF is now tagged (PDF/UA-shaped) by default.** `office_to_pdf` /
  `office_to_pdf_with_fonts` emit a `/StructTreeRoot` + marked content over the
  rendered baseline, so every DOCX/ODT/XLSX/PPTX/… conversion is accessible and
  round-trips through the faithful tagged reconstruction (declared roles) instead
  of re-deriving structure heuristically. Both historical blockers are now closed
  (reading order in 0.119.0; nested-list markers below). Pass `tagged: false` to
  `office_to_pdf_opts` for the raw untagged text-layer baseline.

### Added

- **List items carry their literal marker end-to-end** — new additive
  `ListItem::label` (`Option<InlineRun>`). The geometric list recon captures the
  *painted* marker glyph (`1.`, `a)`, `◦`) with its `source_index`; the tagger
  binds it to a `/Lbl` structure element; the tag-tree reconstruction reads that
  `/Lbl` back verbatim, so `to_text`/exporters emit the exact per-depth marker.
  Additive + retro-compatible: `None` ⇒ the marker is regenerated semantically
  (the pre-existing behaviour), and the field only serializes to JSON when set.

### Fixed

- **Nested tagged lists keep their per-depth marker scheme.** The struct-tree
  reconstruction previously flattened sub-levels — a level-2 `a)` (LowerAlpha)
  read back as a list-wide `2.` (Decimal), and level-2+ bullets `◦`/`▪` collapsed
  to `•` — because `/ListNumbering` cannot carry an arbitrary bullet glyph and the
  reader voted a single list-wide scheme. Preserving the literal `/Lbl` per item
  (above) makes a tagged `1. / a) / i.` (or `• / ◦ / ▪`) list round-trip exactly,
  so tagged `to_text` matches the rendered glyphs.
- Model→text (`to_text` on the struct-tree/model path) now honours the authored
  ordinal delimiter on `List::marker_suffix` (DOCX `%1)`, ODF `style:num-suffix`)
  instead of always regenerating a period, so `a)` reads back as `a)` rather than
  `a.` (the label-less semantic path).

2900 unit + integration tests, clippy clean. Closes the last blocker in
`tech_debt.md` #23 (Office→PDF tagged by default).

## [0.119.0] - 2026-07-05

### Fixed

- **Tagged `to_text` reading order — a heading no longer merges with the
  paragraph that follows it.** On the struct-tree path (the faithful tagged
  reconstruction) the geometric recon coalesced a heading line and the body line
  beneath it into one block that heading promotion then stamped as a single
  heading, gluing the body text onto the title (`"Title body…"` on one line).
  `split_paragraphs` now breaks on a font-size **tier** crossing (heading-sized ↔
  body-sized, mirroring `headings::is_heading_size`), so the heading is its own
  block and a tagged Office→PDF document's `to_text` reads per-line exactly like
  the untagged layer. Size signal only — a bold phrase inside a body paragraph
  never splits it. This also improves the editor's `page_blocks` (a heading and
  its following paragraph are now distinct blocks). Since the recon change is
  shared, `page_blocks`/`reconstruct_from_struct_tree` now yield `Heading` +
  `Paragraph` where they returned one merged `Heading`. 2882 unit + all
  integration tests, clippy clean.

  This closes the documented reading-order blocker to making Office→PDF tagged
  (PDF-UA) by default. The default stays **untagged** for now pending one further
  gap surfaced while attempting the flip: the tagged `to_text` regenerates
  ordered-list markers from the semantic model (`a.`) rather than preserving the
  rendered delimiter (`a)`), so flipping the default would change list-marker
  extraction for raw-text-layer consumers (see the note on `office_to_pdf_opts`).

## [0.118.0] - 2026-07-05

Closes the fidelity items deferred from 0.117.0 — all seven now implemented.

- **Numbered lists survive the tagged path.** A `/L` structure element with
  numbered `/Lbl` markers ("1.", "a)") reconstructs ordered instead of falling
  back to bullets; Office→PDF emits `/ListNumbering` on the list so a
  DOCX numbered list round-trips ordered through the tagged path. (Office→PDF
  tagging stays opt-in: `to_text` still regresses on the struct-tree reading
  order — a separate item.)
- **ODS frozen panes + cell rotation** are emitted (`settings.xml` split
  positions, `style:rotation-angle`) and re-imported.
- **ODT first-page / even-odd headers** (`style:header-first`,
  `style:header-left`) export and round-trip.
- **Table cell diagonals paint in the PDF** — the cell now carries a gradient
  fragment through the HTML engine, not just a flat background.
- **Charts fall back to their data table** when no series can be plotted,
  instead of dropping the chart entirely.
- **Right-to-left spreadsheet cells** — new `SheetCell.direction`; XLSX
  `readingOrder` and ODS `writing-mode` import and export.
- **Slides lower to positioned HTML** — `modelToPdf` places each shape at its
  absolute frame instead of reflowing, matching the Office→PDF slide path.

## [0.117.0] - 2026-07-04

Exhaustive two-way Office/HTML/PDF fidelity release — the largest single
fidelity pass to date, spanning the model, both import and export of every
supported format, the PDF→model reconstruction, and the HTML/CSS engine.

**PDF→model reconstruction.** Inter-run space synthesis fixed (word gaps were
joined without a space on word-positioned PDFs — "Unlien:" → "Un lien:";
`to_text` now groups baselines into spaced lines). Partially-tagged PDFs fall
back to heuristics *per page* instead of dropping untagged content wholesale;
the tagged path now preserves real run style (size/colour) instead of flat
12pt black, and recurses into Form XObjects (tagged CERFA templates). Column
detection no longer turns two-column prose into an interleaved borderless
table; academic gutters (12–18pt) are found; a rejected table no longer
destroys reading order; booktabs (horizontal-rule-only) tables are detected;
borderless-table shading is captured; outer column edges hug real content
(cells were being silently ejected from the grid). Paragraph grouping gained
hanging indents, `space_after`, soft/hard break classification, and a
per-group leading reference that stops loose-leaded paragraphs from exploding
one-line-per-paragraph (business-plan corpus: 308→197 paragraphs, −36%).
Lists recognise compound "1.1.2" and "(a)" markers, resumed lists, and
interleaved notes. Repeated running headers stop being promoted to H1; a
one-shot cover title no longer demotes the real heading scale. French
"Page 3 sur 12" footers are recognised (they were duplicated into every
page's body).

**Model extensions (import + export both directions).** RTL/bidi
(`ParagraphStyle.direction`, DOCX `w:bidi` / PPTX `a:pPr@rtl` /
ODF `writing-mode` / RTF `\rtlpar` + a Unicode-script heuristic in recon).
Typed footnotes (`Inline::FootnoteRef` + `Document.footnotes`, round-tripping
through DOCX `footnotes.xml`, ODF `text:note`, Markdown `[^id]`, EPUB). Per-cell
table borders. Image intrinsic size (`wp:extent` — end of the hard-coded 1″×1″
DOCX export) and `srcRect` crop (baked to pixels at render). Sheet frozen
panes and text rotation. Gradient + alpha fills on shapes and slide
backgrounds. First-page / even-odd headers (`w:titlePg`,
`w:evenAndOddHeaders`). Multi-column geometry (gap, per-column widths,
separator). Per-level list markers + prefixes. Extended character styles
(caps, small-caps, double-strike, baseline shift, char scale, kerning).
Named anchors and non-URI links (`GoToR`, `Named`) preserved instead of
dropped.

**Import fidelity (Office → model).** DOCX table styles (`w:tblStyle`) and
character styles (`w:rStyle`) resolved (tables imported without borders now
carry them; Strong/Emphasis survive); theme fonts (Calibri/Cambria) and
theme colours with tint/shade. XLSX `Print_Area`, hidden rows/columns, and
simple conditional formatting. PPTX table styles (`a:tableStyleId`),
auto-fit font scaling (`normAutofit`), letter-spacing and caps.

**Export fidelity (model → Office).** PDF→XLSX/ODS cells are now typed
(numbers, percentages, currency — no more everything-as-text). Cell
hyperlinks, slide backgrounds, and element rotation are emitted; DOCX tables
keep their geometry (`w:tblLayout fixed`); comments round-trip through DOCX
and ODT; canonical `w:hyperlink` anchors; ODP rotation (`draw:transform`) and
ODF tab stops. The DOCX round-trip reaches a fixed point (no more cumulative
empty-paragraph / anchored-image drift; named-style and header colours
preserved). Chart data labels (`c:dLbls`) are parsed and rendered as real
extractable text; chart axis titles render French accents. RTF import
recovers headers/footers/footnotes/comments/stylesheets; RTF export emits
`\pict` images.

**HTML/CSS → PDF engine.** `calc()` chained expressions, CSS custom properties
(`var()`), generated content (`::before`/`::after` + counters), `@page`,
stacking contexts, multi-column pagination, `writing-mode`, transparent
gradient stops, `white-space`, `word-break`/`text-overflow`, `vertical-align`,
`object-fit`, `max-height`, strict `:not()`/`:nth-of-type`, font-family
fallback lists, ~240 named entities, real `vw`/`vh`, composed opacity,
flex-wrap without explicit widths, `position:fixed` across pages, repeated
`<thead>`, content-sized table columns, CSS image dimensions,
parent/child margin collapsing, `grid` auto tracks, `<caption>`, line-level
bidi reordering, dashed borders that follow rounded corners, SVG
`preserveAspectRatio` + `stroke-dasharray`.

**Compat paths.** `pdf_from_model` / SDK `modelToPdf` and legacy OLE2
`.doc/.xls/.ppt` now draw images and render Unicode (routed through the rich
model→HTML→PDF renderer — end of WinAnsi "?"). `htmlToPdf` accepts page-size /
margin / header-footer / landscape options. Office→PDF can emit a tagged
`/StructTreeRoot` (opt-in). Details in [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md).

## [0.116.0] - 2026-07-03

Hotfix-grade fidelity release for the JSON-bridged export path: the u64
image-resource id was serialized as a raw JSON number, which JavaScript
rounds beyond 2^53 — so every host export that round-trips the model through
JSON (HTML, RTF, EPUB, Markdown) silently dropped ALL images (0→37 on a
pitch deck). Ids are now strings (reader accepts both). PDF→XLSX/ODS also
moved off the legacy glyph-grid path onto the reconstructed model (typed
tables, merges, no more lost runs; per-page worksheets synthesized for
non-spreadsheet PDFs). Details in [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md).

## [0.115.0] - 2026-07-03

Conversion-fidelity release, both directions, driven by an exhaustive
empirical audit. Highlights: the extracted text of every Office-produced
PDF no longer garbles bullets/accents/€ (Mac Roman cmap subtable polluted
the synthesized `/ToUnicode` of all embedded fonts); lists round-trip
faithfully (real bullet glyphs, numbering formats/suffixes/starts, per-level
ordinals, nested HTML/MD exports); exported DOCX open in Word/LibreOffice
again (VML namespaces), with sane margins, no phantom columns, positioned
images (`wp:anchor`), dynamic page-number fields, and PPTX exports carry
positioned shapes/pictures instead of an empty placeholder; the zip reader
handles data-descriptor archives (real-world OOXML and every LibreOffice
ODT/ODP previously imported empty), ODP custom-shape text and master-page
geometry are honoured, decks paginate one slide per page with their images;
and the DOCX display path reaches Word parity on character styles
(strike/highlight/super/sub), table shading/borders/merges, repeating
headers/footers with live page numbers, and multi-column sections.
Details in [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md).

## [0.114.1] - 2026-07-03

Hotfix: `replaceText` re-encoding is now the exact inverse of decoding
(run's `/ToUnicode`/`/Encoding`/`/Differences` first, then codes borrowed
from sibling wrappers of the same physical program, then the program cmap).
It previously went through the embedded cmap or blind WinAnsi and could
return `true` while **emptying or garbling the run** on subset-heavy
documents (dense CERFA: 140/527 identical-text replacements survived →
**527/527**). Unknown characters now fail with `false` without mutating.
Details in [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md).

## [0.114.0] - 2026-07-03

This release makes the editor host able to ALWAYS serve the **original
embedded font** of every text run (fonts are now resolved by PHYSICAL
program identity instead of by `/BaseFont` name — the served cmap is the
union of every wrapper's `/ToUnicode`, so accented glyphs present in the
subset are no longer dropped), fixes the **`pageBlocks` ↔ `textElements`
index seam** (paragraph runs now resolve to the right content-stream
operators even with images/shapes interposed; coalesced runs expose
`source_indices`), and brings **text form-field appearances to Adobe
parity** (comb cells, `0 Tf` auto-size shrink-to-fit, multiline word-wrap
via `Ff` bit 13, `/Q` measured with the real `/DA` base-14 metrics, rect
clipping) plus `setCheckboxState(name, state)` for multi-widget checkboxes
with named on-states. Details in [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md).

### Added — bidirectional conversion symmetry: model importers for RTF, TXT and images

- WASM FFI: `gp_model_from_rtf`, `gp_model_from_txt`, `gp_model_from_image` —
  exposing the already-existing core importers `convert::{rtf_to_model,
  txt_to_model, image_to_model}` to hosts. Previously only
  `office`/`html`/`md`/`csv` had a `gp_model_from_*` binding, so the model could
  be *raised* to RTF (`modelToRtf`) but never *lowered* from RTF, TXT or a raster
  image — an asymmetry in the "lower any format into the unified model" matrix.
  SDK methods `rtfToModel` / `txtToModel` / `imageToModel` wrap them. No core
  behaviour change (the importers were already present and tested); this is the
  missing binding + SDK surface.

## [0.109.0] - 2026-06-30

This release closes the remaining **1:1 import/export fidelity gaps** across the
conversion matrix, makes **image conversion complete and uniform** across every
entry point, and adds **dedicated tests for every converter** (52 format
converters + the full image pipeline, end-to-end through the production WASM).

### Added — conversion fidelity (both directions)

- **HTML ⇄ model**: `letter-spacing` → `CharStyle.letter_spacing_pt`;
  `visibility:hidden` / `display:none` → `CharStyle.hidden`; `<sup>`/`<sub>` →
  run-level `VAlign::Super`/`Sub`; `<colgroup><col width>` → `Table.col_widths`.
- **Markdown ⇄ model**: inline HTML `<sup>`/`<sub>` imported as run-level
  super/subscript.
- **ODT ⇄ model**: `text:tab` imported as a real tab character; model tabs
  exported as `<text:tab/>` (was a literal space / raw tab).
- **DOCX export**: model tabs emitted as `<w:tab/>` (was a raw tab inside
  `<w:t>`).
- **RTF ⇄ model / HTML**: `\page` recovered as a real page boundary in the
  `Document` model and as a CSS `break-before:page` marker in the HTML/PDF path.

### Added — image conversion (PNG · JPEG · GIF · WebP · AVIF · TIFF)

The two image entry points were asymmetric; they are now in lockstep, so every
supported format works on **all** of import-to-model, image-to-PDF and direct
embedding:

- **AVIF** is now accepted by the PDF image embedder (`prepare_image`) and the
  soft-mask source path — `add_image` / `addImage` / image watermark accept AVIF
  directly (previously image→PDF only).
- **TIFF** is now accepted by `image_to_pdf` / the image-watermark transcode
  path and by `image_to_model` (header-only `ImageWidth`/`ImageLength` probe,
  little- and big-endian, SHORT/LONG tags) — the embedder already decoded TIFF,
  so the three entry points now agree.

### Tests

- **Every converter has a dedicated test.** Audited all 52 public format
  converters; added direct tests for the 7 that were previously only exercised
  through the format dispatcher (`odt_to_pdf`, `ods_to_pdf`, `odp_to_pdf`,
  `xlsx_to_pdf`, `pptx_to_pdf`, `docx_to_pdf`, `odt_to_model`, `flow_to_pdf`).
- **Image pipeline coverage**, including the production WASM binary: PNG, JPEG,
  GIF, WebP, AVIF and TIFF → PDF, plus AVIF/TIFF detection and the embed paths.
- Rust engine: **2276** unit tests. SDK: **59** tests (6 new image-conversion
  tests). `cargo clippy --workspace --all-targets -D warnings` is clean.

### Note

- EPUB remains **export-only** by design (no EPUB import).

## [0.107.1] - 2026-06-27

### Fixed

- **ODT/DOCX import run coalescing** — adjacent text runs with visually-identical
  but byte-different styles now coalesce into single runs in both the DOCX
  (`push_run`) and ODT (`odf_push`) importers. Fixes the "every word is a separate
  run" problem that made imported Office documents hard to edit and caused
  apparent font inconsistencies.

## [0.107.0] - 2026-06-27

### Changed — PDF → Office conversions: flowing documents + reconstruction fidelity

- **`to_docx()`, `to_odt()`, `to_pptx()`, `to_odp()`, `to_html()` now route
  through the reconstructed semantic model** (`reconstruct_model()` →
  `*_from_model()`) instead of the old `convert_pages()` VML-textbox path. A PDF
  → Word export now produces real flowing `<w:p>` paragraphs with styled runs,
  `<w:tbl>` tables, list numbering, section geometry and header/footer — **not**
  fixed-position VML text boxes whose text gets clipped mid-sentence.

- **Run coalescing** — adjacent `Inline::Run` entries with the same character
  style (family, size within 0.5pt, bold/italic/underline/strike, color,
  background, vertical-align) are merged into a single run during paragraph
  reconstruction. PDF often splits a single sentence into dozens of glyph
  fragments (one per embedded-font subset); without coalescing each becomes its
  own `<w:r>` in DOCX, making editing impossible. Now the exported document has
  clean contiguous styled spans.

- **Cross-page paragraph merging** — a paragraph that overflows from the bottom
  of page N to the top of page N+1 is stitched back into one block, so the
  exported document reads naturally instead of having a spurious break
  mid-sentence. Conservative heuristic: same alignment, similar indent, font
  size within 15%, and a continuation signal (no sentence-final punctuation on
  the tail, or the head starts lowercase).

- **Page margins estimated from content** — the exported Word/ODT section
  geometry reflects the original PDF's real margins instead of the default 0.5″.

- **Hard page breaks** between pages within the same section in DOCX.

- **Multi-column detection** — a 2-column PDF layout is detected from block
  positions and emitted as `<w:cols w:num="2">` in the DOCX section properties.

- **Margin-aware section coalescing** — `same_geometry` now compares margins
  (±2pt) in addition to page size, so pages with different margins stay in
  separate sections.

### Added — metadata

- **Extended PDF metadata extraction** — `CreationDate` → `dcterms:created`,
  `ModDate` → `dcterms:modified`, `Creator` → `Application`, `Producer` →
  generator, `Subject` → `dc:description`. PDF dates (`D:YYYYMMDD…`) are
  converted to ISO-8601. All flow to `docProps/core.xml` and `docProps/app.xml`.

### Removed — dead VML export path

- The old `office::to_docx()`, `office::to_odt()`, `office::to_pptx()`,
  `office::to_odp()` and `web::to_html()` functions (and their private
  VML/ODF/DrawingML helpers) have been deleted. These produced fixed-position
  text boxes from `convert_pages()` and are superseded by the model-based
  exporters. Shared utility functions are kept.

## [0.106.0] - 2026-06-27

### Fixed — font fidelity (form XObjects)

- **Text drawn inside a form XObject is now styled against the form's own `/Font`
  table, not the page's.** Each text run's family/weight/style was resolved by
  looking the `Tf` resource name up in the **page's** `/Font` only, so a run inside
  a form XObject whose `/Resources /Font` rebinds that name (very common in CERFA /
  invoice / letterhead templates) fell back to "Helvetica" regular — losing the
  embedded face, bold and italic, which broke font coherence within a single
  sentence and caused overlap in the editor overlay (wrong metrics). The element
  walker now resolves each run's style against the **scope in effect** (the form
  XObject when nested, the page otherwise) and carries the resolved family/bold/
  italic directly on the element, so `page_text_elements`, the Office /
  reconstruction exporters (`runs_from_elements`, `convert_pages`) and
  `reconstruct_model` all see the scope-correct style. Advances (`/Widths`) were
  already correct; only the resolved *style* changes.

### Added

- **Per-run raw `/BaseFont` exposed (`base_font` / SDK `baseFont`).** Each text
  element now carries its raw `/BaseFont` with the subset prefix kept (e.g.
  `ABCDEF+TimesNewRomanPSMT`), resolved against the run's own scope, so a host
  editor can target the exact embedded subset rather than only the collapsed
  display family. Surfaced on `TextElementInfo` (Rust + SDK) and in the
  `gp_text_elements_json` ABI as `"baseFont"`. Empty when the font has no
  `/BaseFont` (e.g. a Type3 font).

## [0.105.0] - 2026-06-26

### Fixed — text extraction

- **Broken-`/ToUnicode` gap-filler no longer overwrites `/Encoding`+`/Differences`
  slots.** A subset simple font may repack real glyphs onto ASCII-punctuation codes
  via `/Differences` (`gNN` names, e.g. `n`@0x25, `p`@0x26) while shipping a broken,
  identity-aligned `/ToUnicode` that omits those codes. The ASCII gap-filler
  (`ToUnicode::infer_ascii_gaps`) used to synthesize `code → chr(code)` for them, and
  because `/ToUnicode` is consulted *before* `/Encoding`+`/Differences`, that bogus
  entry masked the real glyph — e.g. CERFA s3705 extracted `'parents'` as `'&are%ts'`
  and `'2016'` as `'2!!'`. The gap-filler now receives the set of codes the font's
  `/Encoding`+`/Differences` resolves authoritatively and skips them, leaving the
  decoder to resolve them through `/Differences` (which routes `gNN` → Standard
  Macintosh Glyph Ordering → Unicode). Rendering was already correct (the rasterizer
  draws by glyph name); only extraction was affected. Composite (Type0) fonts are
  unaffected (empty reservation ⇒ no behaviour change).

### Added — editor: baked header/footer gate, render mask, editor sidecar

- **Baked running header/footer (`/GPHF`) excluded from every editable view.** A
  header/footer baked with `setHeader`/`setFooter` wraps its draw in a `/GPHF …
  BDC … EMC` marked-content span. Re-opening such a document used to surface that
  text/image as editable *body* content, doubling the visible header and
  desynchronising the run/element indices (`source_index`↔`replaceText`, and the
  unified `transformElement`/`removeElement`/`reorderElement` index). The shared
  content walk now tracks marked-content state and drops **all** element kinds
  (text, image, path) inside a `/GPHF` span, with the **identical** gate applied to
  every index-based run counter (`nth_text_run`, `text_run_tf`,
  `text_run_font_name`) so extraction and editing stay index-aligned. Invariant:
  `page_elements` / `page_text_runs` / `page_blocks` never include `/GPHF` content;
  `header_footer()` still recovers it (the marked-content reader is unchanged).
- **Single-pass render that masks a marked-content band —
  `render_page_excluding_marked_content(page, scale, skip_text, marker)`** (SDK
  `renderPageExcludingMarkedContent`). Suppresses the ops inside a baked span
  (e.g. `"GPHF"`) — and, with `skip_text`, the page text — in one raster pass, so
  the header/footer band is shown by rendering but never doubles against the
  editable overlay. `marked_content_op_mask` builds the op-mask that OR-s into the
  existing element-exclusion mask.
- **Editor-metadata sidecar — `set_editor_meta(json)` / `editor_meta()`** (SDK
  `setEditorMeta` / `editorMeta`). Stores an opaque host JSON blob in a
  FlateDecode-compressed catalog `/GigaPDF /EditorMeta` stream (ignored by standard
  readers, PDF/A-friendly, survives save/open).
- **Editor display margins — `set_editor_margins(page, m)` /
  `editor_margins(page)`** (SDK `setEditorMargins` / `editorMargins`). Per-page
  editor margins persisted **inside** the `editor_meta` sidecar (under `margins`),
  **never** via `/CropBox` — `set_page_margins` remains the distinct "real recrop"
  API.
- **Rich, Word-like running header/footer — `set_running_header_footer(def,
  date, images)` / `running_header_footer()`** (SDK `setRunningHeaderFooter` /
  `runningHeaderFooter`; new types `RunningHeaderFooter`, `HFZone`, `HFItem`,
  `HFAlign` in `crate::headerfooter`). The **definition** is the source of truth,
  stored in the `editor_meta` sidecar under `headerFooter` (merged so other keys
  like `margins` survive); its **visible** representation is regenerated into the
  `/GPHF` marked-content band on every page, so it inherits the existing gate
  (excluded from `page_elements`/`page_text_runs`) and render mask
  (`render_page_excluding_marked_content`). A zone (`default` / `first_page` /
  `even_page` / `odd_page`, selected per page by `RunningHeaderFooter::zone_for`)
  holds a list of `HFItem::Text { anchor, dx, dy, font_ref, size, color, … }` /
  `HFItem::Image { anchor, dx, dy, w, h, image_id, opacity }`. Text draws in an
  **embedded** font — the item's `font_ref`, else the engine's bundled OFL face
  (a real embedded font, **never** base-14) — via `add_text`; images via
  `add_image`. Tokens `{{page}}`, `{{pages}}`, `{{date}}` and `{{title}}` are
  substituted at bake time (the engine is clockless — the host passes the bake
  `date`, falling back to `/Info` mod/creation date). Re-baking is idempotent.
  The flat `HeaderFooterSpec` is kept (back-compat) and lowers to a single-text
  `RunningHeaderFooter` via `HeaderFooterSpec::to_running(header)`. WASM:
  `gp_set_running_header_footer` / `gp_running_header_footer` (images crossed as a
  `[u32 count]{u32 id, u32 len, bytes}` blob).

## [0.104.0] - 2026-06-25

Fidelity and capability across four subsystems — PDF→model reconstruction, annotation
appearances, serialization (linearization + PDF 2.0), and RTF export — closing the
issue lists [#75], [#76], [#77], [#78] — plus the previously-unreleased PDF/A archival
conformance (veraPDF-validated, ISO 19005; full detail in
[`sdk/CHANGELOG.md`](sdk/CHANGELOG.md)).

### Added — serialization ([#77])

- `serialize::PdfVersion { V1_7, V2_0 }` (+ `header()`) and version-parameterised
  writers `to_pdf_compressed_with_header` / `to_linearized_with_header`,
  `Document::save_optimized_with_version` / `to_linearized_with_version`. The wasm ABI
  gains a `pdf_version` argument on `gp_save_optimized` / `gp_to_linearized`
  (0 = 1.7, 1 = 2.0); the SDK exposes `saveOptimized({ version })`,
  `toLinearized(version)`, `saveLinearized(version)` with `PdfVersion = "1.7" | "2.0"`.

### Improved — serialization ([#77])

- Linearization (Fast Web View) hint stream now records the true per-page
  content-stream length delta (dcl) and adds the document-outline (`/O`) and
  thread-information (`/A`) hint tables (ISO 32000-1 Annex F.3.3); qpdf re-derives and
  validates the outline table.
- Incremental updates match the base's cross-reference form — an xref **stream** when
  the base uses one (PDF ≥ 1.5), a classic table otherwise; PAdES DSS /
  document-timestamp appends inherit this. `Document::save_optimized` now emits a
  `%PDF-1.7` banner (was 1.5); the bare `serialize::to_pdf_compressed` keeps 1.5 for
  backward compatibility.

### Improved — annotations ([#76])

- Rubber-stamp `/Name` is derived from the label (21 ISO standard stamp names
  recognised, else a clean custom name) instead of a hardcoded `Draft`.
- FreeText centre/right quadding uses the real Core-14 AFM advance widths of the `/DA`
  font (new `font::afm` metrics) and declares a matching `/BaseFont`; ink strokes are
  smoothed (Catmull-Rom → cubic Bézier); Squiggly markup renders as a true sinusoid.
- `regenerate_appearance` now synthesizes the appearance for FreeText, Stamp, Text,
  Link, Squiggly and FileAttachment, plus new Redaction and placeholder 3D / RichMedia /
  Movie / Sound annotations.

### Improved — RTF export ([#78])

- Model → RTF export emits a real per-run font table (`\fonttbl` with
  `\froman` / `\fswiss` / `\fmodern` classes; each run selects its `\fN`) instead of a
  single hardcoded font, and transcodes GIF / WebP / AVIF images to PNG
  (`\pict\pngblip`) instead of dropping them (PNG / JPEG still embed verbatim).

### Improved — PDF → model reconstruction ([#75])

- Multi-paragraph table cells (`Cell.blocks`); header rows detected by font size /
  shading (and footers), with `Cell.shading` / `Row.is_header` populated for ruled
  tables; borderless decimal columns aligned on real per-glyph advances; single-gutter
  fallback; 3-line heading promotion with a bold-subhead isolation guard; list nesting
  on marker-format change and ordered lists starting ≠ 1; document-wide leading
  fallback; image-only running blocks (logos) lifted as header/footer furniture; and a
  page-number digit-fold guard so long numbers aren't mistaken for page numbers.

### Added — PDF/A archival conformance

- Selectable PDF/A level — `to_pdfa_level(level)` / `toPdfA(level?)` for
  `pdfa-1b · 1a · 2b · 2u · 2a · 3b` (`PdfaLevel` enum), all veraPDF-validated
  (`isCompliant = true`); levels 1a / 2a additionally emit the inferred Tagged-PDF
  structure tree.

## [0.100.0] - 2026-06-25

The last in-scope Office-import ([#3](https://github.com/qrcommunication/gigapdf-lib/issues/3))
fidelity items. The remaining #3 gaps — legacy OLE2 binary readers (`.doc`/`.xls`/`.ppt`),
chart/SmartArt diagram models, AVIF decoding, and comment-body import — are deferred
as large future work.

### Improved — Office import ([#3])

- **Spreadsheet column widths** — XLSX `<cols>` and ODS `table:table-column` widths
  are imported and re-exported (round-trip stable; stored in points internally).
- **DOCX track-changes accepted to the final version** — inserted / moved-to content
  is kept, while deleted / moved-from content and `*PrChange` formatting-revision
  records are dropped (previously the deleted `w:delText` leaked into the output);
  comment markers (`w:commentRangeStart/End`, `w:commentReference`) no longer corrupt
  run/paragraph parsing. (Comment *bodies* remain a deferred niche feature.)

## [0.99.0] - 2026-06-25

Closes the **DOCX content-class** roadmap ([#37](https://github.com/qrcommunication/gigapdf-lib/issues/37))
by linearizing Office Math, and advances the Office-import
([#3](https://github.com/qrcommunication/gigapdf-lib/issues/3)) and PDF→model
([#5](https://github.com/qrcommunication/gigapdf-lib/issues/5)) roadmaps with table
header-row semantics and reconstruction-geometry fixes.

### Completed — DOCX content classes ([#37], now closed)

- **OMML (Office Math) equations linearized to Unicode math** — a new in-house OMML
  lowerer handles fractions, radicals (√/∛), super/subscripts (Unicode), n-ary
  operators (∑/∫/∏ with limits), delimiters, functions, accents, limits and matrices,
  inline and display — so equations survive as readable text instead of being dropped.
  (With the symbol runs, text boxes and field codes shipped earlier.) Full 2D visual
  math layout is noted as a deferred future enhancement.

### Improved — tables & reconstruction ([#3] / [#5])

- **Table header-row semantics** end-to-end: a new `Row.is_header` is detected in
  reconstruction (bold leading row), read from tagged `/THead`, DOCX `w:tblHeader`,
  ODF `table:table-header-rows` and HTML `<thead>/<th>`, and emitted back to all of
  those + EPUB + JSON. (Per-cell column headers noted as a follow-up.)
- **Document-wide heading levels** — heading sizes are clustered once across the whole
  document, so the same visual heading is the same level on every page and the
  multi-page outline is coherent.
- **Page `/Rotate` now applies to tagged-PDF block geometry** too (the `/Layout /BBox`
  frames are Y-flipped then projected), so tagged + rotated pages reconstruct upright.

## [0.98.0] - 2026-06-25

Closes the **Office-export** ([#2](https://github.com/qrcommunication/gigapdf-lib/issues/2))
and **other-format conversion** ([#4](https://github.com/qrcommunication/gigapdf-lib/issues/4))
fidelity roadmaps, adds a from-scratch **WMF/EMF metafile decoder**, and advances
the Office-import ([#3](https://github.com/qrcommunication/gigapdf-lib/issues/3))
and PDF→model ([#5](https://github.com/qrcommunication/gigapdf-lib/issues/5)) roadmaps.

### Added

- **WMF + EMF metafile decoder, from scratch** (no third-party codec): a GDI
  rasterizer — placeable/standard WMF + EMF `ENHMETAHEADER`, pen/brush/font objects,
  poly/rect/ellipse/arc/bezier records, EMF affine world transforms, DIB blit
  (1/4/8/24/32-bpp + RLE) → RGBA. Wired into **RTF import** (`{\pict\wmetafile/\emfblip/\dibitmap}`
  + the `\bin` binary form) and **Office import** (embedded `.wmf`/`.emf` media → PNG).

### Completed — Office export ([#2], now closed)

- Multi-section page setup (DOCX per-section `w:sectPr` + headers/footers; ODT
  master-pages); PPTX/ODP **non-slide content** keeps real lists/tables/headings
  (no longer flattened to paragraphs); super/subscript (ODT+PPTX); spreadsheet
  underline/strike (XLSX+ODS); ODT block shapes; internal page links (all four
  exporters); explicit-vs-unset run colour. (With the formulas/image-format/speaker-
  notes/inline-images/hyperlinks/list-nesting/borders shipped across 0.94–0.98.)

### Completed — other-format conversions ([#4], now closed)

- RTF import decodes WMF/EMF/DIB pictures + the `\bin` binary form — completing #4
  alongside the earlier rich RTF↔model, model-aware `to_text`/`to_rtf`, CSV
  typed-cell import + standard multi-sheet export, Markdown colour/shapes, nested
  EPUB TOC + unique identifier, and veraPDF-conformant PDF/A.

### Improved — Office import ([#3], roadmap)

- PPTX/ODP run styling (underline/strike/highlight) + paragraph formatting + bullet/
  number lists; ODS cell merges, number formats (incl. date/time) + fills at XLSX
  parity; internal hyperlink anchors resolve to their bookmark page; DOCX `w:vMerge`
  real row spans via grid-column tracking; PPTX/ODP speaker notes → `Slide.notes`;
  embedded WMF/EMF images decoded to PNG + magic-byte format detection for
  GIF/BMP/TIFF/SVG media.

### Improved — PDF → model ([#5], roadmap)

- Page `/Rotate` (90/180/270) applied to reconstructed blocks (dimensions swap,
  text reads upright); tagged-PDF blocks distributed onto their real `/Pg` pages.

## [0.97.0] - 2026-06-25

The third from-scratch image codec — **JPEG 2000** — lands and is wired into the
render/extract pipeline, **PDF/A export is now veraPDF-validated conformant**, and
a second broad pass over the conversion-fidelity roadmaps
([#2](https://github.com/qrcommunication/gigapdf-lib/issues/2)/[#3](https://github.com/qrcommunication/gigapdf-lib/issues/3)/[#4](https://github.com/qrcommunication/gigapdf-lib/issues/4)/[#5](https://github.com/qrcommunication/gigapdf-lib/issues/5),
which stay open for their long tails).

### Added — PDF reading

- **JPEG 2000 (`JPXDecode`) decoder, from scratch** (no third-party codec): JP2
  box container + raw codestream, all markers, tier-2 packet decoding (tag-trees,
  all five progression orders), tier-1 EBCOT, inverse 5/3 + 9/7 DWT, inverse
  multi-component transform — **wired into the image pipeline** so JPEG 2000
  images (and their `/SMask`s) render and extract. Completes the set of
  hand-written image codecs (CCITTFax · JBIG2 · JPEG2000).
  ([#35](https://github.com/qrcommunication/gigapdf-lib/issues/35))

### Fixed — PDF/A is now genuinely conformant

- `toPdfA` now **embeds every font** — substituting a bundled metric-compatible
  standard face (flags + widths matched, `/ToUnicode` kept) for any face the
  source only references by name — **strips forbidden constructs** (encryption,
  document JavaScript) and sources **metadata from the document** (`/Info` + XMP
  agree). Validated **PASS, 0 failed rules by veraPDF** (1b + 2b), closing the
  former false-conformance gap.
  ([#4](https://github.com/qrcommunication/gigapdf-lib/issues/4))

### Improved — conversion fidelity (roadmap second pass)

- **PDF → model reconstruction** ([#5](https://github.com/qrcommunication/gigapdf-lib/issues/5)):
  bold/italic from the `/FontDescriptor` (not just the font name); multi-column
  detection robust to full-width lines; centroid line-grouping (superscripts no
  longer split off); table detection handles borderless merged spans, large/sparse
  and rotated tables; the tagged path honours `/ColSpan`/`/RowSpan`,
  `/ListNumbering`, `/Pg` page and `/BBox` geometry.
- **Office import** ([#3](https://github.com/qrcommunication/gigapdf-lib/issues/3),
  [#37](https://github.com/qrcommunication/gigapdf-lib/issues/37)): DOCX symbol
  runs, text boxes and field codes; footnotes/endnotes; text-less PPTX/ODP
  autoshapes (fill/line/geometry); ODT ordered lists + table cell spans.
- **Office export** ([#2](https://github.com/qrcommunication/gigapdf-lib/issues/2)):
  standard multi-sheet CSV; Markdown run colour + shapes (inline HTML/SVG); PPTX
  paragraph formatting; ODT/PPTX run images; PPTX/ODP external hyperlinks; ODT
  nested lists + table borders.
- **Other formats** ([#4](https://github.com/qrcommunication/gigapdf-lib/issues/4)):
  RTF and plain-text export are model-tree-aware (aligned tables, list markers,
  styled RTF) for tagged/imported docs; CSV import infers typed cells
  (number/bool/date) with conservative text guards.

## [0.96.0] - 2026-06-25

Two headline features close — **PDF linearization** and **from-scratch bilevel
image codecs** — alongside a broad first pass over the four conversion-fidelity
roadmaps ([#2](https://github.com/qrcommunication/gigapdf-lib/issues/2)/[#3](https://github.com/qrcommunication/gigapdf-lib/issues/3)/[#4](https://github.com/qrcommunication/gigapdf-lib/issues/4)/[#5](https://github.com/qrcommunication/gigapdf-lib/issues/5),
which remain open for their longer tails).

### Added — PDF

- **Linearization / Fast Web View.** `toLinearized()` / `saveLinearized()` —
  a byte-exact ISO 32000-1 Annex F implementation (the `/Linearized` parameter
  dict, first-page + main cross-reference sections, and bit-packed page-offset +
  shared-object **hint streams**, with a multi-pass offset solver), **validated
  clean by qpdf** (`qpdf --check` reports the file linearized, zero warnings).
  ([#67](https://github.com/qrcommunication/gigapdf-lib/issues/67))
- **CCITTFax + JBIG2 bilevel image decoders, from scratch** (no third-party
  codec). `CCITTFaxDecode` (G3/G4: modified-Huffman tables, 1-D + 2-D READ,
  `/K`/`/Columns`/`/BlackIs1`/byte-align/EOL/RTC). `JBIG2Decode` (full ITU-T
  T.88: MQ arithmetic + integer decoders, generic/refinement/halftone +
  pattern-dictionary/symbol-dictionary/text regions, arithmetic **and** Huffman
  coding incl. REFAGG, indirect `/JBIG2Globals`) — scanned-document PDFs now
  render and extract. ([#34](https://github.com/qrcommunication/gigapdf-lib/issues/34))

### Improved — conversion fidelity (roadmap first pass)

- **Office export** ([#2](https://github.com/qrcommunication/gigapdf-lib/issues/2)):
  XLSX/ODS **cell formulas** emitted (`<f>` / `table:formula`); media parts now
  carry their **real image format** (a JPEG no longer ships as a corrupt `.png`)
  across all exporters; **PPTX/ODP speaker notes**; EPUB gains a **nested TOC**,
  a **unique deterministic identifier**, and **inline-SVG shapes**.
- **Office import** ([#3](https://github.com/qrcommunication/gigapdf-lib/issues/3)):
  DOCX/ODT **running headers & footers** lowered to `Section.header/footer`;
  XLSX **per-cell character styling** (`applyFont` gate); DOCX **footnotes &
  endnotes** inlined at their reference points.
- **Other formats** ([#4](https://github.com/qrcommunication/gigapdf-lib/issues/4)):
  **RTF ↔ model** is now rich both ways (styling, tables, images, hyperlinks);
  **Markdown → model** handles GFM (strikethrough, images, task-lists,
  reference/footnote links, setext, inline HTML); vector **Shapes render as
  inline `<svg>`** in HTML/EPUB.
- **PDF → model reconstruction** ([#5](https://github.com/qrcommunication/gigapdf-lib/issues/5)):
  running **headers/footers stripped** from body prose (and preserved in
  `Section`); **heading levels** clustered into stable monotonic ranks; **list
  false positives** rejected via ordinal-sequence validation.

### Fixed

- Three exporter schema-conformance bugs the new XSD/RelaxNG CI gate surfaced —
  DOCX text-box shapes now MCE-valid (VML), XLSX inline `<t>` drops the illegal
  `xml:space`, ODS emits `table:table-column` before rows — so the gate passes
  with **zero waivers**. ([#19](https://github.com/qrcommunication/gigapdf-lib/issues/19) follow-up)

## [0.95.0] - 2026-06-25

Thirteen roadmap issues across PDF authoring, PDF reading, Office round-trip
fidelity and CI conformance — the post-[#1](https://github.com/qrcommunication/gigapdf-lib/issues/1)
cleanup, implemented in parallel.

### Added — PDF authoring

- **Page transitions.** `setPageTransition` / `getPageTransition` /
  `clearPageTransition` — the full ISO 32000-1 §12.4.4 `/Trans` set (12 styles +
  `/Dm`/`/M`/`/Di`/`/SS`/`/B`) plus per-page `/Dur` auto-advance, for
  kiosk/presentation PDFs. ([#65](https://github.com/qrcommunication/gigapdf-lib/issues/65))
- **Scale page content.** `scalePageContent` / `scalePageContentXy` / `scalePageTo`
  — a true `cm`-wrap of the content stream **plus** boxes and annotation rects (not
  just a box resize), and `/UserUnit` authoring for large-format pages.
  ([#68](https://github.com/qrcommunication/gigapdf-lib/issues/68))
- **Embedded-file portfolio `/Collection`.** `setCollection` / `collection` — view
  (details/tiles/hidden), `/Schema` columns, `/Sort`, default file, and per-file
  `/CI` metadata, built on the existing embedded-files plumbing.
  ([#66](https://github.com/qrcommunication/gigapdf-lib/issues/66))
- **Per-figure alternate text.** `setFigureAlt` / `figureCount` — real `/Alt` on
  `Figure` structure elements, flowing into **both** PDF/UA (`toTagged`) and PDF/A
  level-A exports (which previously emitted none).
  ([#20](https://github.com/qrcommunication/gigapdf-lib/issues/20))

### Added — PDF reading

- **Optional-content visibility** is enforced during render: content in OCGs that
  are OFF by default (`/OCProperties /D`) is hidden, OCMD `/P` membership policies
  (`AnyOn`/`AllOn`/`AnyOff`/`AllOff`) resolved, and `/OC` on marked content +
  XObjects honored (nested-correct).
  ([#54](https://github.com/qrcommunication/gigapdf-lib/issues/54))
- **Vertical writing mode** (`Identity-V` / CMap `/WMode 1`): text lays out
  top-to-bottom using `/W2`+`/DW2` vertical metrics and the glyph position vector,
  in both extraction and rendering.
  ([#49](https://github.com/qrcommunication/gigapdf-lib/issues/49))

### Added / improved — Office round-trip

- **Document outline / TOC** built from DOCX/ODT headings + bookmarks into
  `Document.outline` (internal `_Toc`/`_GoBack` bookmarks dropped).
  ([#31](https://github.com/qrcommunication/gigapdf-lib/issues/31))
- **Named styles** (DOCX `styles.xml`, ODT `office:styles`) lowered to
  `Document.styles` so `style_ref` resolves.
  ([#30](https://github.com/qrcommunication/gigapdf-lib/issues/30))
- **DOCX floating/inline drawings** keep size, anchored position, and image alt
  text. ([#40](https://github.com/qrcommunication/gigapdf-lib/issues/40))
- **Super/subscript** run position round-trips across DOCX/XLSX/PPTX/ODF →
  `CharStyle.vertical_align`.
  ([#32](https://github.com/qrcommunication/gigapdf-lib/issues/32))
- **Flat-XML ODF** (`.fodt`/`.fods`/`.fodp`/`.fodg`) and **`.odg`** drawings are now
  importable, reusing the existing ODF lowering.
  ([#53](https://github.com/qrcommunication/gigapdf-lib/issues/53))
- **Table/cell vertical alignment** modeled and round-tripped (import + export +
  render) across DOCX/XLSX/PPTX/ODF tables and spreadsheet cells.
  ([#27](https://github.com/qrcommunication/gigapdf-lib/issues/27))

### Tooling

- **Strong schema validation** in CI — exported Office files are validated against
  the official ECMA-376 XSD and ODF RelaxNG schemas (`xmllint`), not just OPC
  well-formedness; the gate also surfaced three pre-existing exporter conformance
  bugs (baselined for a follow-up).
  ([#19](https://github.com/qrcommunication/gigapdf-lib/issues/19))

## [0.94.0] - 2026-06-25

The largest release so far. **Issue [#1](https://github.com/qrcommunication/gigapdf-lib/issues/1)
— the HTML/CSS + inline-SVG rendering engine — is complete**, capped by inline
`@font-face` backed by a from-scratch **WOFF2/brotli** font decoder, plus **21**
independent PDF, font and Office fixes implemented in parallel.

### Added — HTML/CSS + SVG engine ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1), complete)

- **`@font-face` with inline `src`.** `data:` font URIs (`ttf`/`otf`/`woff`/
  **`woff2`**) are decoded and registered as render fonts, matched by family /
  weight / style. Backed by a **from-scratch brotli decompressor (RFC 7932)** and
  a **WOFF/WOFF2 → sfnt reconstructor** (full `glyf`/`loca` transform reverse,
  validated coordinate-exact against fontTools), both zero-dependency.
- **Full UAX#9 bidirectional text** — explicit isolates/embeddings (X1–X10) +
  bracket pairing (N0) for `direction: rtl` mixed runs.
- **SVG `filter`** — a complete `fe*` pipeline (Gaussian blur, colour-matrix,
  composite, blend, merge, turbulence, morphology, displacement, drop-shadow,
  component-transfer) rasterised and emitted as a soft-masked image.
- **COLRv1** colour-font glyphs (linear/radial/**sweep** gradients, composite
  blend modes, variable deltas) + **CBDT/CBLC** bitmap strikes.
- **`<pattern>` tiling** (contour clip, `patternTransform`, nested patterns).
- **`position: sticky`** paged running headers/footers; **`float`** shrink-to-fit
  + block wrap + cross-container context; **flexbox** column axis; **box-shadow**
  true Gaussian blur + `inset`; **3-D border styles** (inset/outset/groove/ridge);
  smoother **conic-gradient** (360° sectors); nearest-weight **`font-weight`**
  matching + per-weight embedding; **`border-radius`** content clipping;
  **`background-image`**; per-stop varying gradient alpha via a luminosity soft mask.

### Added — PDF authoring

- **Document-level JavaScript** (`/Names /JavaScript`) authoring API:
  `addDocumentJavascript` / `documentJavascripts` / `removeDocumentJavascript`.
  ([#64](https://github.com/qrcommunication/gigapdf-lib/issues/64))
- **Optional-content (OCG) layers** — `beginOptionalContent` / `endOptionalContent`
  assign page content to a toggleable layer via marked content.
  ([#59](https://github.com/qrcommunication/gigapdf-lib/issues/59))
- **N-up / imposition** — `placePage` / `placePageMatrix` / `nUp`: place a source
  page as a scaled Form XObject onto another page.
  ([#60](https://github.com/qrcommunication/gigapdf-lib/issues/60))
- **In-place image XObject replacement.**
  ([#62](https://github.com/qrcommunication/gigapdf-lib/issues/62))
- **Default appearance streams** synthesised for FreeText/Stamp/Squiggly/Text/
  Link/FileAttachment annotations.
  ([#55](https://github.com/qrcommunication/gigapdf-lib/issues/55))
- **Document properties + language** emitted to the catalog/metadata.
  ([#21](https://github.com/qrcommunication/gigapdf-lib/issues/21))

### Added — PDF reading

- **Inline images** (`BI`/`ID`/`EI`) decoded through the shared filter pipeline.
  ([#38](https://github.com/qrcommunication/gigapdf-lib/issues/38))
- **Hybrid `/XRefStm` + `/Prev`** incremental-revision cross-reference resolution
  (newest-wins, free entries, cycle-guarded).
  ([#56](https://github.com/qrcommunication/gigapdf-lib/issues/56))
- **Function-based (type 1) shadings.**
  ([#50](https://github.com/qrcommunication/gigapdf-lib/issues/50))
- **Embedded Type1 (`FontFile`) glyph** outline rasterisation.
  ([#43](https://github.com/qrcommunication/gigapdf-lib/issues/43))
- **In-page rotated/vertical text** preserved during PDF→model reconstruction.
  ([#28](https://github.com/qrcommunication/gigapdf-lib/issues/28))

### Added — Office import

- **Document metadata** (`docProps/core+app`, ODF `meta.xml`) → `DocMeta`
  (title/author/subject/keywords/lang + dates/description/revision/app/company).
  ([#29](https://github.com/qrcommunication/gigapdf-lib/issues/29))
- **DOCX paragraph & table styling** (alignment/spacing/indent/borders/shading/
  spans) lowered to the model.
  ([#36](https://github.com/qrcommunication/gigapdf-lib/issues/36))
- **DOCX hard page breaks + multi-level numbering** (`numbering.xml`).
  ([#39](https://github.com/qrcommunication/gigapdf-lib/issues/39))
- **Slide/page background fill** (PPTX `p:bg`, ODP `draw:page`).
  ([#51](https://github.com/qrcommunication/gigapdf-lib/issues/51))
- **ODP frame rotation, placeholder role, image alt text.**
  ([#48](https://github.com/qrcommunication/gigapdf-lib/issues/48))

### Added — Office export

- **PPTX `slideLayout`/`slideMaster` chain** wired to every slide.
  ([#23](https://github.com/qrcommunication/gigapdf-lib/issues/23))
- **Real tables on slides** (`a:tbl` / `table:table`) instead of flattened
  paragraphs. ([#26](https://github.com/qrcommunication/gigapdf-lib/issues/26))
- **PPTX run highlight/background** (`a:highlight`).
  ([#24](https://github.com/qrcommunication/gigapdf-lib/issues/24))
- **ODP placeholder role** (`presentation:class`).
  ([#25](https://github.com/qrcommunication/gigapdf-lib/issues/25))
- **Named style table** + paragraph style references (DOCX `styles.xml`, ODT
  `style:style`). ([#22](https://github.com/qrcommunication/gigapdf-lib/issues/22))

## [0.93.0] - 2026-06-24

PDF-read, Office-import and PDF-edit. Three independent fixes implemented in
parallel ([#46](https://github.com/qrcommunication/gigapdf-lib/issues/46),
[#47](https://github.com/qrcommunication/gigapdf-lib/issues/47),
[#61](https://github.com/qrcommunication/gigapdf-lib/issues/61)).

### Added

- **`appendPages(otherPdf, pages?)` / `mergePdfs([... | {pdf, pages?}])`** — merge
  or append with **page-range selection**: pass 1-based page numbers to bring in
  only those source pages (content, resources, annotations and box geometry deep-
  copy unchanged); omit for all pages. ([#61](https://github.com/qrcommunication/gigapdf-lib/issues/61))
- **Type0 CJK fonts.** Predefined CMaps (Identity-H/V, the `Uni*-UCS2` families,
  and 2-byte legacy `GBK`/`B5`/`KSC`/RKSJ codespaces) and **embedded CMap
  streams** now decode code→CID, and a non-Identity `/CIDToGIDMap` resolves
  CID→GID, so composite-font text extracts and renders with correct glyphs and
  CID-keyed widths. ([#46](https://github.com/qrcommunication/gigapdf-lib/issues/46))
- **PPTX import fidelity.** Run hyperlinks, table cell fill + borders,
  theme/scheme colour resolution (`a:schemeClr` + `lumMod`/`lumOff`/`shade`/`tint`,
  `hslClr`/`sysClr`), first-stop gradient fallback, and 180° (double) shape mirror.
  ([#47](https://github.com/qrcommunication/gigapdf-lib/issues/47))

## [0.92.0] - 2026-06-24

PDF-read, Office-import and catalog-authoring. Three independent fixes
implemented in parallel
([#42](https://github.com/qrcommunication/gigapdf-lib/issues/42),
[#52](https://github.com/qrcommunication/gigapdf-lib/issues/52),
[#63](https://github.com/qrcommunication/gigapdf-lib/issues/63)).

### Added

- **`setViewerPreferences()` / `setPageLayout()` / `setPageMode()`** author the
  document catalog's reading/UX hints (ISO 32000-1 §12.2): `/ViewerPreferences`
  (`HideToolbar`/`HideMenubar`/`HideWindowUI`/`FitWindow`/`CenterWindow`/
  `DisplayDocTitle` tri-state booleans + `/Direction`), `/PageLayout`, `/PageMode`.
  ([#63](https://github.com/qrcommunication/gigapdf-lib/issues/63))
- **Type3 fonts.** Glyphs defined as `/CharProcs` content streams now render —
  each shown code runs its glyph procedure through the engine's content-stream
  interpreter under `FontMatrix · textMatrix`, reusing the page/form machinery
  (fills, strokes, clips, nested forms); `d0`/`d1` accepted; width via `/Widths`
  through the `/FontMatrix`. ([#42](https://github.com/qrcommunication/gigapdf-lib/issues/42))
- **ODT import fidelity.** Paragraph styling (`fo:text-align`, margins/indents,
  `fo:text-indent`, `fo:line-height` with parent-style inheritance), footnotes/
  endnotes (`text:note`) inlined at the reference, body text boxes
  (`draw:text-box`), and table column widths + cell shading.
  ([#52](https://github.com/qrcommunication/gigapdf-lib/issues/52))

## [0.91.0] - 2026-06-24

PDF-read & Office-import fidelity. Two independent fixes implemented in parallel
([#33](https://github.com/qrcommunication/gigapdf-lib/issues/33),
[#45](https://github.com/qrcommunication/gigapdf-lib/issues/45)).

### Added

- **Stream filters `LZWDecode` / `ASCII85Decode` / `ASCIIHexDecode` /
  `RunLengthDecode`.** All four classic PDF filters are decoded in-house and
  dispatched through the shared `decode_stream`, which now walks the `/Filter`
  array with its parallel `/DecodeParms` (so chains like
  `[/ASCII85Decode /FlateDecode]` and per-filter predictors decode correctly).
  `/F`/`/DP` abbreviations and LZW `/EarlyChange` honoured.
  ([#33](https://github.com/qrcommunication/gigapdf-lib/issues/33))
- **ODS import fidelity.** The OpenDocument-spreadsheet importer now resolves
  per-cell styling (font, fill, border, alignment, wrap), reconstructs
  number/percent/currency format codes from `<number:*-style>`, applies
  cell→row→column style precedence, and emits `table:number-columns/rows-spanned`
  merges plus column widths and row heights. (Date/time data-style patterns and
  vertical-align remain unmapped.)
  ([#45](https://github.com/qrcommunication/gigapdf-lib/issues/45))

## [0.90.0] - 2026-06-24

PDF-read & Office-import fidelity. Two independent fixes implemented in parallel
([#41](https://github.com/qrcommunication/gigapdf-lib/issues/41),
[#44](https://github.com/qrcommunication/gigapdf-lib/issues/44)).

### Added

- **Image `/ImageMask` and `/Mask`.** A 1-bpc `/ImageMask` stencil now paints the
  current fill colour through its unmasked bits (honouring `/Decode`); a `/Mask`
  **explicit** stencil stream is resampled and folded into the base image's alpha;
  a `/Mask` **colour-key** array (`[min max …]`) makes matching raw samples
  transparent. All compose through the engine's existing coverage-alpha path.
  ([#41](https://github.com/qrcommunication/gigapdf-lib/issues/41))
- **XLSX import fidelity.** The spreadsheet importer now carries per-cell styling
  (font, fill, border, alignment, wrap from `cellXfs`), preserves number/date
  format codes (builtin + custom `<numFmts>`) for serial→display formatting,
  expands shared formulas (`<f t="shared">` followers via relative-ref
  translation), and attaches cell hyperlinks (external + in-workbook). Workbook
  `<definedName>` ranges remain unsupported.
  ([#44](https://github.com/qrcommunication/gigapdf-lib/issues/44))

## [0.89.0] - 2026-06-24

PDF-read fidelity. Two independent fixes implemented in parallel
([#57](https://github.com/qrcommunication/gigapdf-lib/issues/57),
[#58](https://github.com/qrcommunication/gigapdf-lib/issues/58)).

### Added

- **`/DecodeParms` predictors for FlateDecode/LZWDecode** (TIFF Predictor 2 and
  PNG predictors 10–15), applied in the shared `decode_stream` so both image
  streams and cross-reference / object streams (`/Type /XRef`, `/ObjStm`)
  de-predict correctly. Honours `/Predictor`, `/Columns`, `/Colors`,
  `/BitsPerComponent`; lenient on sub-byte TIFF widths. ([#57](https://github.com/qrcommunication/gigapdf-lib/issues/57))
- **CalGray / CalRGB colour** now applies `/Gamma`, the CalRGB `/Matrix` →
  CIE-XYZ map and a dependency-free Bradford white-point→D65 + XYZ→sRGB
  conversion (identity matrix takes a fast linear-sRGB path); ICCBased keeps its
  `/N` (or `/Alternate`) device fallback, read correctly from the profile stream
  dict. Improves text, vector and image colour at one seam. ([#58](https://github.com/qrcommunication/gigapdf-lib/issues/58))

## [0.88.1] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item B).

### Added

- **`box-shadow: inset`** is now painted (it was parsed then dropped). The inner
  area — the box inset by `spread + blur` and shifted by the offset — is left
  clear and the surrounding frame is filled with the shadow colour, clipped to
  the box, so it reads as recessed. Blur is approximated like the outset path.

## [0.88.0] - 2026-06-24

HTML/CSS renderer — column-axis flex sizing ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item A).

### Added

- **`flex-basis` / `flex-grow` / `flex-shrink` on the column axis.** A
  `flex-direction: column` container now flexes item **heights**: `flex-basis`
  (or a definite `height`) sets an item's main size; with a definite container
  `height`, `flex-grow` distributes the leftover and `flex-shrink × basis` absorbs
  overflow — exactly as the row axis already did for widths. `flex_column_axis`
  became a two-pass layout (measure content → re-flex heights → reposition),
  preserving the existing content-sized + `justify-content` behaviour when no
  flex sizing applies.

## [0.87.2] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item C).

### Added

- **3-D `border-style`s** — `inset`, `outset`, `groove`, `ridge` (previously they
  rendered as flat `solid`). The top/left and bottom/right sides take a darker or
  lighter shade of the colour to fake depth: `inset`/`outset` shade each side as
  one tone; `groove`/`ridge` split each side into an outer and inner half-width
  band with opposite tones (a carved groove / raised ridge).

## [0.87.1] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item A).

### Added

- **`aspect-ratio`** (`16/9`, `1.5`, `auto 16/9`). When a block has no definite
  `height`, its height is derived from the resolved width as `width / ratio`
  (taller content then overflows, and is clipped under `overflow: hidden`).
  `min-height` still applies as a floor.

## [0.87.0] - 2026-06-24

HTML/CSS renderer — colour alpha ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item C).

### Added

- **Colour alpha is now applied** instead of parsed-then-dropped. `rgba()`,
  `hsla()`, `#rgba` and `#rrggbbaa` carry their alpha through to the paint: it is
  folded into the opacity of whatever the colour paints — text, background,
  border, rounded box and table cell — and composes with the element `opacity`.
  New public `parse_color_alpha()` returns `(rgb, alpha)`; `parse_color()` stays a
  thin wrapper that drops the alpha.

### Fixed

- A function colour with **internal spaces** (`rgba(0, 0, 0, .5)`,
  `hsl(0 100% 50%)`) is now parsed in the `background` and `border` shorthands
  (the whitespace tokeniser previously split it mid-function and dropped it).

## [0.86.1] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item A).

### Added

- **`grid-template-rows` with `%` and `fr`** (previously only fixed `pt` rows were
  honoured). `%` rows resolve against the grid's definite `height`; `fr` rows share
  the leftover space after the fixed / `%` / `auto` rows and gaps, growing the rows
  (and shifting their already-placed content) to fill the container. With no
  definite grid height `%`/`fr` fall back to content sizing — the correct
  auto-height behaviour. `auto` and `minmax()` unchanged.

## [0.86.0] - 2026-06-24

HTML/CSS renderer — real `overflow` clipping ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item A).

### Added

- **`overflow: hidden` / `clip` now emit a real PDF clip** (`q … re W n … Q`)
  instead of whole-fragment culling only. Content straddling a box edge — text,
  images, backgrounds, gradients — is pixel-clipped to the padding box; nested
  clipping boxes intersect. New `Fragment::Clipped` carries the clip through
  pagination and band offsetting; new public `Document::push_clip_rect` /
  `Document::restore_graphics` emit the clip ops.
- **Definite `height`.** `height` is now a definite box height (taller content
  overflows, and is clipped under `overflow: hidden`) rather than an alias of
  `min-height`. `min-height` remains a pure floor; both compose.
- **Text runs carry their advance width** (`Fragment::Text.w`), so horizontally
  overflowing text registers as straddling and is clipped (previously a run was a
  zero-width point and never clipped).

## [0.85.4] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item A).

### Added

- **`flex-direction: row-reverse` / `column-reverse`** now run the main axis from
  the far end (the items are reversed after the `order` sort) instead of
  collapsing to the forward axis. New `Style::flex_reverse`, parsed from both the
  `flex-direction` longhand and the `flex-flow` shorthand.

## [0.85.3] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item A).

### Fixed

- **`justify-content: space-evenly`** now distributes `n + 1` equal gaps (one
  before each item and one after the last) instead of being aliased to
  `space-around` (which puts half-size gaps at the ends). New `Justify::SpaceEvenly`.

## [0.85.2] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item C).

### Added

- **`currentColor`** now resolves to the element's cascaded `color` in the
  HTML→PDF renderer (case-insensitive): `border-color: currentColor`,
  `background: currentColor`, and as a sub-token of the `border` shorthand
  (`1px solid currentColor`). Previously it was unrecognised → the property was
  left unset.

## [0.85.1] - 2026-06-24

HTML/CSS renderer fidelity ([#1](https://github.com/qrcommunication/gigapdf-lib/issues/1) roadmap, item E).

### Added

- **Absolute & relative CSS length units** in the HTML→PDF renderer: `cm`, `mm`,
  `in`, `pc`, `q` (anchored at `1in = 72pt`) and `ex`/`ch` (0.5em approximation).
  Resolved by `parse_len_px`; a single `LENGTH_UNITS` table keeps unit detection
  (flex-basis / font-size) in lock-step with resolution.

## [0.85.0] - 2026-06-24

Accessibility: **standalone tagged-PDF / PDF-UA authoring**. Resolves
[#18](https://github.com/qrcommunication/gigapdf-lib/issues/18).

### Added

- **`Document::to_tagged(pdf_ua)`** — author a tagged (accessible) PDF: a
  `/StructTreeRoot` logical-structure tree (`P`/`H1`–`H6`/`Table`/`TR`/`TH`/`TD`/
  `L`/`LI`/`Figure`) with marked content (`/MCID`), `/MarkInfo /Marked true`,
  `/Lang`, an (empty) `/RoleMap`, and `/Alt` on every `Figure` — **without**
  forcing PDF/A (no OutputIntent / ICC / `pdfaid`). `pdf_ua` stamps the PDF/UA-1
  identifier (ISO 14289) in XMP. ISO 32000-1 §14.7/§14.8.
- WASM `gp_to_tagged`; SDK `doc.toTagged({ pdfUa? })`.

### Notes

- Reuses the structure builder added for PDF/A level A (`convert/tagged.rs`); the
  standalone path post-processes the tree (figure `/Alt`, `/RoleMap`) without
  altering the PDF/A output. Figures get a non-empty `/Alt` placeholder so the
  file is structurally PDF/UA-valid — meaningful alternate text still requires
  author input (a per-figure alt-text API is future work). For archival +
  accessibility together, `to_pdfa_level(Pdfa2a)` emits the same tree as PDF/A-2a.

## [0.84.0] - 2026-06-24

Security: **public-key (certificate) encryption** + **password management**.
Resolves [#17](https://github.com/qrcommunication/gigapdf-lib/issues/17).

### Added

- **`Document::encrypt_for_recipients(&[cert_der], perms, aes256, encrypt_metadata,
  seed, rng)`** — public-key (certificate) security (`/Filter /Adobe.PubSec`,
  `/SubFilter /adbe.pkcs7.s5`, ISO 32000-1 §7.6.5): a random seed is wrapped per
  X.509 recipient in a CMS `EnvelopedData` (RSA key transport), the file key is
  `Hash(seed || recipients)`, and objects are AESV2/AESV3-encrypted. Only a
  recipient private key can open the file — no shared password.
- **`Document::open_with_private_key(bytes, cert_der, key_der)`** — the read
  counterpart: recovers the seed from the recipient list and decrypts.
- **`Document::change_passwords(…)`** and **`remove_encryption()`** — re-key or
  decrypt an already-opened document.
- **`Document::save_encrypted_ex(…, encrypt_metadata)`** — exposes
  `/EncryptMetadata` for RC4/AESV2/AESV3 (folded into the file-key derivation).
- `RsaPrivateKey::to_pkcs1_der`. WASM `gp_encrypt_for_recipients` /
  `gp_open_with_private_key` / `gp_change_passwords` / `gp_remove_encryption`; SDK
  `encryptForRecipients` / `openWithPrivateKey` / `changePasswords` /
  `removeEncryption`.

### Notes

- Built on the same RustCrypto `cms`/`x509-cert`/`rsa` primitives as the signing
  stack; no new dependency. The engine has no RNG, so public-key encryption takes
  host randomness (`seed` ≥ 20 B, `rng_seed` ≥ 32 B); the SDK fills these from Web
  Crypto by default.
- Verified by a full in-engine round-trip (encrypt to a self-signed recipient →
  open with its private key; a stranger's key is rejected) for both AES-128 and
  AES-256.

## [0.83.0] - 2026-06-24

Press-ready **colour authoring** — fills and text are no longer limited to
DeviceRGB. Resolves
[#11](https://github.com/qrcommunication/gigapdf-lib/issues/11) (CMYK / spot
(`Separation`) / ICC `OutputIntent` / overprint).

### Added

- **`Color`** enum — `Rgb` · `Cmyk` · `Gray` · `Separation { name, tint, cmyk }`
  (a spot ink with its `DeviceCMYK` tint transform) · `IccBased { components,
  profile }` (ISO 32000-1 §8.6).
- **`Document::add_filled_rectangle(page, [x,y,w,h], &Color, opacity)`** and
  **`add_filled_polygon(page, &points, &Color, opacity)`** — fill shapes in any
  colour space (a `Separation`/`ICCBased` colour registers its colour-space
  resource on the page).
- **`add_text_color(page, x, y, size, text, font, &Color, …)`** — base-14 text in
  any colour space (the text-drawing core was refactored to take colour-setting
  operators, so RGB text is unchanged).
- **`set_overprint(page, fill, stroke, mode)`** — an `/ExtGState` with `/op`,
  `/OP`, `/OPM` for prepress trapping (ISO 32000-1 §8.6.7).
- **`add_output_intent(&profile, condition)`** — a document `OutputIntent`
  (`/S /GTS_PDFX`) embedding an ICC profile, decoupled from the PDF/A path; `/N`
  is read from the profile's data-colour-space signature.
- `gp_add_filled_rectangle` / `gp_add_filled_polygon` / `gp_add_text_color` /
  `gp_set_overprint` / `gp_add_output_intent`; SDK `addFilledRectangle` /
  `addFilledPolygon` / `addTextColor` / `setOverprint` / `addOutputIntent` + a
  `Color` union type.

### Notes

- CMYK/Separation/ICC fills + the OutputIntent pass `qpdf --check` (clean).
- Existing `add_rectangle`/`add_ellipse`/`add_polygon`/`add_text*` keep their RGB
  signatures (no breaking change); the new `*_color`/`*_filled_*` methods are the
  any-colour-space path.

## [0.82.0] - 2026-06-24

Gradient **authoring** — the rasterizer could already render shadings, but there
was no API to *produce* them. Resolves
[#12](https://github.com/qrcommunication/gigapdf-lib/issues/12) (gradients; tiling
patterns / blend-mode authoring deferred — see notes).

### Added

- **`Document::add_gradient(page, &GradientSpec)`** — paints a **linear** (axial,
  shading type 2) or **radial** (type 3) gradient over a rectangle, as a
  `PatternType 2` shading pattern (ISO 32000-1 §8.7.4 / §8.7.3). The colour stops
  compile to a PDF interpolation function (a type-2 exponential for two stops, a
  type-3 stitching function for more). New `GradientSpec` / `GradientKind` /
  `GradientStop` types.
- `gp_add_gradient` (kind + flat coords + parallel stop offset/colour arrays) /
  `doc.addGradient(page, { kind, coords, stops, rect, extend?, opacity? })`.

### Notes

- The produced shading patterns + PDF functions pass `qpdf --check` ("No syntax or
  stream encoding errors found").
- **Tiling patterns** (PatternType 1), **blend-mode authoring** (`/BM`, `/CA`),
  transparency-group authoring and the renderer's four non-separable blend modes
  are deferred — only gradient fills ship here.

## [0.81.0] - 2026-06-24

Compact output — **object streams** + a **cross-reference stream** (PDF 1.5+,
ISO 32000-1 §7.5.7/§7.5.8). The serializer previously only wrote the classic
PDF 1.4 structure. Resolves
[#10](https://github.com/qrcommunication/gigapdf-lib/issues/10) (linearization
excepted — see notes).

### Added

- **`serialize::to_pdf_compressed(objects, trailer, use_object_streams)`** — packs
  every non-stream object into Flate-compressed `/Type /ObjStm` object streams
  (type-2 cross-reference entries) and writes a `/Type /XRef` cross-reference
  stream (`/W [1 4 2]`). With `use_object_streams = false` it writes the xref as a
  stream while keeping classic object bodies. Stream objects always stay direct.
- **`Document::save_optimized(object_streams, xref_streams)`** — the compact save
  path (uncompressed streams are Flate-compressed first, like `save_compressed`).
  `gp_save_optimized` / `doc.saveOptimized({ objectStreams, xrefStreams })`.
- Factored the shared `Document::flate_streams()` helper out of `save_compressed`.

### Notes

- **Conformance-validated**: both modes pass `qpdf --check` ("No syntax or stream
  encoding errors found") and a `qpdf --qdf` decompression round-trip — an
  independent authoritative validator, not just the engine's own parser.
- **Linearization** (Fast Web View, ISO 32000-1 Annex F) is a separate byte-layout
  optimization and is **not** produced here.

## [0.80.0] - 2026-06-24

Signature **verification** and **DocMDP certification** (ISO 32000-1 §12.8) — the
signing stack could produce signatures but not check them. Resolves
[#16](https://github.com/qrcommunication/gigapdf-lib/issues/16).

### Added

- **`crates/core/src/sign/verify.rs`** — a detached-CMS verifier built on the
  existing RustCrypto `cms`/`x509-cert`/`rsa` stack: recompute the `/ByteRange`
  SHA-256, check the CMS `messageDigest`, and validate the SignerInfo RSA
  signature under the signer certificate's key (trimming the `/Contents`
  zero-padding to the actual DER element first).
- **`Document::signatures() -> Vec<SignatureInfo>`** — list every `/Sig` field's
  `/V` with its metadata and `/ByteRange`. `gp_signatures_json` / `doc.signatures`.
- **`Document::verify_signatures(&pdf_bytes) -> Vec<SignatureReport>`** — verify
  each signature against the original bytes: `byte_range_ok`, `digest_ok`
  (integrity), `signature_ok`, `covers_whole_document`, signer CN, cert count,
  algorithm. `gp_verify_signatures` / `doc.verifySignatures`.
- **`Document::sign_certify(&Signer, name, reason, date, docmdp_p)`** — produce a
  **certified** PDF: a certifying signature plus the catalog `/Perms /DocMDP` and
  a `/Reference` DocMDP transform with the permission level (1 = no changes,
  2 = fill + sign, 3 = also annotate). `gp_sign_certify` / `doc.certify`.

### Notes

- **RSA + SHA-256** (what this engine produces) is verified; other algorithms are
  reported as `unsupported`. Live OCSP/CRL revocation checking, full
  chain-to-trusted-root validation, FieldMDP field-locking and ECDSA are out of
  scope (they need a trust store / network / clock the engine doesn't have).
  Verification needs the **original file bytes** (the `Document` doesn't retain
  them).

## [0.79.0] - 2026-06-24

Closes the interactive-forms gaps (ISO 32000-1 §12.7): signature fields,
field-level JavaScript, calculation order, field deletion and appearance
regeneration. Resolves
[#15](https://github.com/qrcommunication/gigapdf-lib/issues/15).

### Added

- **`Document::add_signature_field(page, name, rect, &style)`.** Lay out a
  *visible* signature field (`/FT /Sig`) the PAdES signing stack can target, and
  flag the AcroForm `/SigFlags`. `gp_add_signature_field` / `doc.addSignatureField`.
- **`Document::set_field_action(name, FieldTrigger, js)`.** Field-level
  JavaScript in a field's `/AA` for the `Keystroke` (`K`), `Format` (`F`),
  `Validate` (`V`) and `Calculate` (`C`) triggers — input masks, formatting,
  validation and computed values. `gp_set_field_script` / `doc.setFieldScript`.
- **`Document::set_calculation_order(&[name])`.** The AcroForm `/CO` calculation
  order. `gp_set_calculation_order` / `doc.setCalculationOrder`.
- **`Document::remove_field(name)`.** Delete a field from `/Fields`, `/CO` and
  every page's `/Annots`. `gp_remove_field` / `doc.removeField`.
- **`Document::regenerate_field_appearance(name)`.** Rebuild a field's `/AP` from
  its current value and style (text / choice / checkbox) after a programmatic
  value change. `gp_regenerate_field_appearance` / `doc.regenerateFieldAppearance`.
- New `form::FieldTrigger` enum (with `pdf_key` / `from_name`).

### Notes

- Hierarchical fields (`/Kids`, dotted names), per-field `/DR` font resources and
  XFA remain out of scope (XFA intentionally). `regenerate_field_appearance`
  returns `false` for a `/Kids` parent (e.g. a radio group).

## [0.78.0] - 2026-06-24

A single, shared **action & destination model** (ISO 32000-1 §12.6 / §12.3.2)
reused by links, the document open-action and outline bookmarks. Resolves
[#14](https://github.com/qrcommunication/gigapdf-lib/issues/14).

### Added

- **`Action` and `Destination` model (`crates/core/src/action`).** An `Action`
  enum — `GoTo`, `GoToR` (remote), `Uri`, `Named` (NextPage/PrevPage/FirstPage/
  LastPage), `Launch`, `JavaScript`, `SubmitForm`, `ResetForm` — and a
  `Destination` enum with **every** fit mode (`XYZ`, `Fit`, `FitH`, `FitV`,
  `FitR`, `FitB`, `FitBH`, `FitBV`, plus named destinations). `Action::from_json`
  parses the SDK's tagged-object shape; `build_dict` emits the PDF `/A` dictionary
  (and the `/D` array/name).
- **`Document::add_link(page, rect, &Action)`.** A general link carrying any
  action and any destination fit mode (previously links were URI- and
  page-jump-only). `gp_add_link` / `doc.addLink`.
- **`Document::set_open_action(&Action)`.** The document `/OpenAction`, performed
  when the file is opened. `gp_set_open_action` / `doc.setOpenAction`.
- **`Document::remove_link(page, index)`.** Remove the *n*-th `/Link` annotation
  on a page (links counted in order, other annotations untouched).
  `gp_remove_link` / `doc.removeLink`.
- **`Document::set_bookmarks(&[Bookmark])`.** Replace the outline with bookmarks
  that carry **any** `Action` (a `GoTo` becomes a `/Dest`, anything else an
  `/A`). `gp_set_bookmarks` / `doc.setBookmarks`. `set_outline` now delegates to
  it (each `page` → a `/Fit` GoTo), so its behaviour is unchanged.

### Notes

- Form-field widget actions are deferred to the forms issue (#15); they reuse
  this same `Action` model.

## [0.77.0] - 2026-06-24

Adds the missing geometric annotation subtypes and appearance regeneration.
Resolves [#13](https://github.com/qrcommunication/gigapdf-lib/issues/13).

### Added

- **Circle / Polygon / PolyLine / Caret annotations (core + WASM + SDK).**
  `add_circle_annotation`, `add_polygon_annotation`, `add_polyline_annotation` and
  `add_caret_annotation` create the geometric annotation subtypes with border
  width and interior colour (`/IC`), each with a generated `/AP` appearance stream.
  Exposed as `gp_add_circle_annot` / `gp_add_polygon_annot` /
  `gp_add_polyline_annot` / `gp_add_caret_annot` (WASM) and
  `doc.addCircleAnnotation` / `addPolygonAnnotation` / `addPolylineAnnotation` /
  `addCaretAnnotation` (SDK).
- **`regenerate_appearance(page, index)`.** Rebuild an existing annotation's
  `/AP /N` appearance from its stored geometry/style (after editing its colour,
  border or geometry), leaving every other key untouched — for Square, Circle,
  Line, Polygon, PolyLine, Highlight, Underline, StrikeOut, Ink and Caret.
  `gp_regenerate_appearance` / `doc.regenerateAppearance`.

### Notes

- Annotation **actions** (`/A`) are deferred to the action-model issue (#14);
  Sound/Screen/RichMedia subtypes remain out of scope (low priority). A **text
  watermark** already shipped as `add_watermark` / `doc.addWatermark` (positioned,
  with colour/opacity/rotation), so no new watermark API was added.

## [0.76.0] - 2026-06-24

General document metadata: read/write the catalog `/Metadata` **XMP** packet and
set the typed Info-dictionary fields, keeping `/Info` and XMP in sync. Resolves
[#7](https://github.com/qrcommunication/gigapdf-lib/issues/7).

### Added

- **XMP + typed Info metadata (core + WASM + SDK).** `Document::xmp()` reads the
  catalog `/Metadata` XMP packet (decoded) and `Document::set_xmp(&[u8])`
  replaces/creates it (stored uncompressed). `Document::set_info(&InfoFields)`
  writes the standard fields (Title/Author/Subject/Keywords/Creator/Producer/
  CreationDate/ModDate) to **both** the `/Info` dictionary **and** a regenerated
  XMP packet (`dc:`/`xmp:`/`pdf:` namespaces, PDF dates → ISO 8601), as a partial
  merge; `Document::info_fields()` reads them back, and `InfoFields::from_json`
  parses the SDK object. Exposed as `gp_get_xmp` / `gp_set_xmp` /
  `gp_set_info_json` (WASM) and `doc.getXmp()` / `doc.setXmp()` / `doc.setInfo()`
  (SDK), with the new `InfoFields` type. The existing single-key
  `set_metadata(key, value)` is unchanged (Info only).

### Changed

- The internal JSON object reader (`ObjReader`) is now `pub(crate)` so metadata
  (and future config parsers) can reuse it instead of duplicating a parser.

## [0.75.0] - 2026-06-24

Embedded file attachments become **writable** — add/replace/remove document-level
files, anchor `FileAttachment` annotations, and link **associated files** (`/AF`,
PDF/A-3) for hybrid e-invoices (Factur-X / ZUGFeRD / Order-X). Resolves
[#9](https://github.com/qrcommunication/gigapdf-lib/issues/9).

### Added

- **Attachment write API (core + WASM + SDK).** `Document::add_attachment(name,
  bytes, mime, desc)` embeds a file in `/Names /EmbeddedFiles` (FlateDecode-
  compressed; re-using a name replaces it); `Document::remove_attachment(name)`
  drops it (and its `/AF` link), returning whether one was removed;
  `Document::add_associated_file(name, bytes, mime, desc, relationship)` adds the
  file as an **associated file** — its filespec carries `/AFRelationship` and is
  linked from the catalog `/AF` array (the Factur-X/ZUGFeRD invoice-XML mechanism);
  `Document::add_file_attachment_annot(page, rect, name, icon)` anchors a visible
  `FileAttachment` annotation to an embedded file. Exposed as `gp_add_attachment` /
  `gp_add_associated_file` / `gp_remove_attachment` / `gp_add_file_attachment_annot`
  (WASM) and `doc.addAttachment` / `doc.addAssociatedFile` / `doc.removeAttachment`
  / `doc.addFileAttachmentAnnot` (SDK), with the new `AfRelationship` type. Sibling
  `/Names` subtrees (`/Dests`, `/JavaScript`, …) are preserved when the embedded-
  files tree is rewritten.

## [0.74.0] - 2026-06-24

Adds **page labels** (`/PageLabels`) — reading, authoring and resolving the
page-numbering schemes (roman front matter, prefixed appendices, …) that viewers
show in the page navigator. Resolves
[#8](https://github.com/qrcommunication/gigapdf-lib/issues/8).

### Added

- **Page labels — read/write + resolve (core + WASM + SDK).**
  `Document::page_labels()` reads the `/PageLabels` number tree (ISO 32000-1
  §12.4.2; traverses `/Nums` leaves and `/Kids` intermediates) into a sorted
  `Vec<PageLabelRange>` (`start_page` 1-based, `style`, `prefix`, `start_number`);
  `Document::set_page_labels(&[…])` writes a flat-`/Nums` tree (an empty slice
  clears `/PageLabels`); `Document::page_label(page)` formats the viewer-visible
  string (decimal, lower/upper roman, the repeating `a…z, aa…` letter scheme,
  with prefix and `/St` offset), falling back to the decimal page number outside
  any range. Exposed as `gp_page_labels_json` / `gp_set_page_labels` /
  `gp_page_label` (WASM) and `doc.getPageLabels()` / `doc.setPageLabels([…])` /
  `doc.pageLabel(n)` (SDK), with the `PageLabelRange` / `PageLabelStyle` types.

## [0.73.0] - 2026-06-24

Print-production release: the engine now reads and writes **all five ISO 32000-1
page boundary boxes** (MediaBox/CropBox/BleedBox/TrimBox/ArtBox), the prerequisite
for PDF/X export and any commercial-print pipeline (imposition, bleed, finished-size
trimming). Resolves [#6](https://github.com/qrcommunication/gigapdf-lib/issues/6).

### Added

- **Page boxes — full read/write (core + WASM + SDK).** `Document::page_boxes(page)`
  returns a `PageBoxes` with every box (`media`/`crop`/`bleed`/`trim`/`art`) as
  `[x0, y0, x1, y1]` points, with **ISO 32000-1 §14.11.2 inheritance and the per-box
  default chain applied** (CropBox→MediaBox; Bleed/Trim/Art→CropBox; MediaBox &
  CropBox inherited from an ancestor `/Pages` node), plus a `declared` set flagging
  which boxes are explicitly on the page vs inherited/defaulted.
  `Document::set_page_box(page, kind, [x0,y0,x1,y1])` writes one box, normalises the
  rectangle (reversed corners accepted) and **preserves sibling boxes** — boxes are
  no longer dropped on round-trip. Exposed as `gp_page_boxes_json` /
  `gp_set_page_box` (WASM, `kind` 0=media 1=crop 2=bleed 3=trim 4=art) and
  `doc.getPageBoxes(n)` / `doc.setPageBox(n, "trim", { x, y, w, h })` (SDK), with the
  `PAGE_BOX_KINDS` / `PageBoxKind` / `PageBoxes` types.
- **`EngineError::InvalidArgument`.** A new error variant for malformed caller
  arguments (e.g. a degenerate page-box rectangle or an unknown enum discriminant).

## [0.68.0] - 2026-06-23

Format-reach + import/render fidelity release: the unified model now exports
**Markdown / CSV / EPUB** end to end, Office/ODF import preserves far more
structure, the HTML→PDF renderer gains the remaining common CSS, and several
image-codec and rendering bugs are fixed.

### Added

- **Markdown / CSV / EPUB model export — FFI + SDK.** The unified editable model
  can now be raised to **Markdown** (`gp_model_to_md` / `modelToMd`), **CSV**
  (RFC 4180, `gp_model_to_csv` / `modelToCsv`) and **EPUB 3**
  (`gp_model_to_epub` / `modelToEpub`), alongside the existing
  DOCX/XLSX/PPTX/ODT/ODS/ODP/PDF/HTML/RTF targets.
- **Complete Markdown modelling.** `CodeBlock`, `Blockquote` and
  `HorizontalRule` are first-class in the model, giving a full Markdown
  round-trip — headings, runs, links, images, nested lists, GFM tables, code
  blocks, block-quotes, horizontal rules, footnotes and front-matter — rendered
  and exported consistently across every format.
- **Office / ODF import fidelity.** DOCX/XLSX/PPTX and **ODF (`.odt`/`.ods`/
  `.odp`)** import now preserves **images, hyperlinks, strikethrough, text
  highlighting, spreadsheet formulas, grouped shapes, charts, SmartArt text and
  master/layout (theme) inheritance**.
- **HTML / CSS → PDF — remaining common CSS.** **Radial** and **conic**
  gradients, **`font-weight` 100–900**, **`box-shadow`** (blur), **elliptical
  `border-radius`**, dashed/dotted borders, **`linear-gradient`** and
  **`position: sticky`**. (Earlier in the cycle: linear gradient + box-shadow +
  border-radius + dashed/dotted borders.)
- **OpenType text shaping.** **GPOS** mark positioning, **GSUB** contextual
  substitution, script selection and **Arabic joining**, wired into the text
  render path for complex scripts only (Latin output is byte-for-byte
  unchanged).
- **Image codecs.** **SVG `<text>`** rendering and **GIF multi-frame** decoding.
- **Run highlight.** Character-level `background` (`CharStyle.background`) is now
  painted and emitted across the HTML, PDF and Office paths.
- **`set_text_run_style`.** Run-level style bake exposed in core, FFI and the
  SDK.
- **Mermaid flowchart renderer.** `graph TD/LR` with node shapes, typed edges
  and arrowheads, laid out (Sugiyama) into PDF vectors in the HTML engine.

### Fixed

- **AVIF multi-tile decode (corrupt images > 9.4 MP).** A multi-tile AVIF
  (`tile_cols_log2 > 0 || tile_rows_log2 > 0`) was decoded as a single
  continuous tile, garbling pixels. The AV1 spec **forces** multi-tile on any
  picture above 4096×2304 px (~9.4 MP), so essentially every modern phone /
  camera AVIF was silently corrupted. Each tile is now decoded as the
  independent entropy + prediction unit it is (per-tile `Msac` + CDF set, tile
  MI bounds for partition geometry, intra prediction stopped at the tile
  boundary, neighbour contexts reset per tile); the in-loop filters still run
  once over the full frame. Single-tile (≤ 9.4 MP) and all existing fixtures
  are **byte-for-byte unchanged**; validated bit-exact against `dav1d`.
- **WebP lossless (VP8L).** Lossless transforms + meta-Huffman decoding — real
  `cwebp`/libwebp lossless images now decode correctly.

### Changed

- **Non-Device colorspaces resolved.** **Pattern** fills, and `Separation` /
  `ICCBased` colours used in content streams, are now unified through the raster
  colour resolver (consistent with the rasterizer) instead of falling back to a
  device default.
- **Docs honesty.** README corrected: the engine is **near-zero-dependency**
  (hand-written PDF/render/conversion core; **RustCrypto** for standardized
  crypto/signatures; **Boa** for the JS engine — the earlier from-scratch JS
  interpreter is gone), the suite is **1198 tests** (was “284”), and the
  released `.wasm` is **~5.6 MB** (was “~540 KB”, before Boa was bundled).

### Tests

- **1198** `gigapdf-core` tests green, `clippy` clean. New coverage for AVIF
  multi-tile (bit-exact vs `dav1d`, incl. loop filtering across tile seams),
  VP8L, SVG `<text>`, GIF multi-frame, OpenType shaping, the Markdown/CSV/EPUB
  exporters, Office/ODF import fidelity, and the new CSS.

## [0.67.0] - 2026-06-23

See [`sdk/CHANGELOG.md`](sdk/CHANGELOG.md) for 0.67.0 and earlier.
