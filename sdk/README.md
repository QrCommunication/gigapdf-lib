# @qrcommunication/gigapdf-lib

TypeScript SDK for **gigapdf-lib** — a near-zero-dependency Rust→WASM PDF engine
(only third-party crates: RustCrypto + Boa).
Read, edit, render, search, **sign** (self-signed · PKCS#12 · PAdES-B-T timestamped
· PAdES-LTV), encrypt, fill & build forms, annotate, redact, and convert PDFs ↔
Office/HTML/RTF/Markdown/CSV — plus a native HTML/CSS→PDF renderer with a built-in
JavaScript engine, and a unified editable model that lowers/raises every format.
The engine `.wasm` is self-contained: **no third-party runtime dependencies**.
(OCR is a separate host-side native crate, `gigapdf-ocr-rten`.)

## Install

```bash
pnpm add @qrcommunication/gigapdf-lib
# or: npm i @qrcommunication/gigapdf-lib
```

## Quick start

```ts
import { GigaPdfEngine } from "@qrcommunication/gigapdf-lib";

// Node: loads the bundled gigapdf.wasm from the package.
const giga = await GigaPdfEngine.loadDefault();

// Browser / explicit control: pass a URL, Response, or bytes.
// const giga = await GigaPdfEngine.load("/gigapdf.wasm");

const doc = giga.open(pdfBytes); // Uint8Array

// Read
const lines = doc.structuredText(1); // [{ text, x, y, w, h }]
const hits = doc.search("invoice"); // [{ page, text, x, y, w, h }]
const text = doc.toText(); // whole-document plain text (exact, no OCR)

// Edit (operates on the real content stream — no cosmetic overlay)
doc.replaceText(1, 0, "New value");
doc.redact(1, 72, 700, 180, 14); // physically remove content in a region
doc.addHighlight(1, 72, 690, 252, 704, 0xffff00);

// Convert
const docx = doc.toDocx(); // also: toPptx/toOdp/toOdt/toXlsx/toOds/toHtml/toText/toRtf/toPdfA
const png = doc.renderPage(1, 2); // rasterize a page

// Save
const out = doc.save(); // or doc.saveCompressed()
doc.close();
```

### Office / HTML / RTF → PDF

```ts
const fromDocx = giga.officeToPdf(officeBytes); // docx/xlsx/pptx/odt/ods/odp auto-detected
const fromHtml = giga.htmlToPdf("<h1>Hello</h1>");
const fromRtf = giga.rtfToPdf(rtfString);
const fromBinaryRtf = giga.rtfToPdfBytes(rtfBytes); // preserves arbitrary \binN payloads
```

### Build an interactive form (no `pdf-lib`)

```ts
// Coordinates are PDF user space (origin bottom-left): [x0, y0, x1, y1].
doc.addTextField(1, "fullname", [50, 700, 300, 720], "", { maxLen: 60 });
doc.addCheckbox(1, "subscribe", [50, 670, 64, 684], true, { export: "Yes" });
doc.addRadioGroup(1, "plan", [
  { export: "Basic", rect: [50, 640, 64, 654] },
  { export: "Pro", rect: [80, 640, 94, 654] },
], { selected: "Pro" });
doc.addComboBox(1, "country", [50, 610, 200, 626], ["FR", "US", "DE"], { selected: "FR" });
doc.addListBox(1, "langs", [50, 540, 200, 600], ["en", "fr", "de"], { multi: true });

// Optional per-field styling.
doc.addTextField(1, "vat", [50, 510, 200, 528], "", {
  style: { fontSize: 11, color: 0x102030, border: 0x888888, background: 0xf5f5f5 },
});

const filled = doc.fields(); // read them straight back: kind + value + options
```

### Fonts — three sources, no host font files required

```ts
// 1. Base-14 standard fonts — no embedding, no network.
doc.addStandardText(1, 72, 720, 24, "Heading", "Helvetica-Bold", 0x111111);
doc.addStandardText(1, 72, 690, 12, "body in Times", "Times-Roman");

// 2. Any family / Google Font — the host fetches, the engine embeds. embedFont
//    accepts any outline file: glyf .ttf OR OpenType-CFF .otf (auto-detected).
const url = giga.fontRequestUrl("Roboto", 400); // Google Fonts CSS2 URL
const css = await (await fetch(url, { headers: { "User-Agent": "Mozilla/4.0" } })).text();
const ttf = new Uint8Array(await (await fetch(giga.parseCssFontUrl(css))).arrayBuffer());
const fontObj = doc.embedFont("Roboto", ttf);
doc.addText(1, 72, 660, 18, "Selectable embedded text", fontObj, 0x111111);
// Font-aware editing: replace the run's text — re-encoded through Roboto's cmap.
doc.replaceText(1, doc.textRuns(1).length - 1, "Edited in the same font");

// 3. Reuse a face the PDF already embeds: list → extract → re-embed → draw.
const face = doc.embeddedFonts().find((f) => f.format === "truetype");
if (face) {
  const prog = doc.extractFont(face.baseFont)!;        // { format, bytes }
  const reused = doc.embedFont("Reused", prog.bytes);
  doc.addText(1, 72, 630, 14, "drawn in the document's own font", reused);
}
```

Normal `addText` runs explicitly use PDF text rendering mode 0 (`0 Tr`) for both
embedded and base-14 fonts, so a visible replacement stays visible even after an
invisible OCR (`3 Tr`) content stream. Shaped native text runs and baked
`setHeader`/`setFooter` lines do the same. The run does not inherit that earlier
OCR state. The same writers also reset the horizontal scale, character/word
spacing and rise (`100 Tz`, `0 Tc`, `0 Tw`, `0 Ts`), so an OCR layer ending with
e.g. `15 Tz` no longer shrinks the added run or shifts its baseline. Faux-bold
runs keep fill+stroke (`2 Tr`) on base-14 fonts exactly as on embedded faces.

`addTextLayer` applies the same spacing/scale/rise reset at the start of its
WinAnsi and Unicode blocks. Adding OCR after a document that leaves these text
parameters active therefore produces the same invisible extraction bounds and
baselines as adding it to a clean page.

Outline-font text rendering modes 4..7 accumulate glyph clipping throughout each
`BT`/`ET` object and intersect it at `ET`, including inside no-text background
renders. Type 3 fonts follow their separate rule: only mode 3 suppresses the
charproc, while all other modes paint like mode 0 and add no text clip. Type 3
charprocs inherit the text-show graphics state apart from the CTM. `d0` preserves
its own colour overrides; `d1` ignores internal colour operators and ExtGStates,
paints `/ImageMask` stencils with the current text colour and composites
translucent overlapping marks through a single coverage mask. Shading and tiling
patterns always use that mask, whether transparency comes from the invoking
graphics state or the tiling pattern's own content, so repeated marks cannot
accumulate either source of opacity. Coverage compositing preserves the direct
path's glyph-space pattern mapping. When a Type 3 font has no `/Resources`,
charprocs resolve fonts and images from the page; only the
names used by `Tf` and `Do` are materialized, so unrelated page resources are not
copied into each glyph payload. Recursive Type 3 resource construction is bounded
by the engine recursion budget, so cyclic `/Resources` graphs cannot overflow the
process stack.

Font programs transported in `toModel().resources.fonts` are embedded as the exact
supplied faces by `modelToPdf()`, including families named Arial, Helvetica, Times
or Courier. This preserves every glyph covered by the original program (for
example `≠`) instead of silently substituting a base-14 face. The direct
`embedFont()` API keeps its base-14 size optimisation for newly added text.
`modelToPptx()` writes those programs as standard PresentationML embedded fonts;
`officeToModel()` keeps them in `resources.fonts`, while `officeToPdf()` reads
raw `.fntdata` and PowerPoint-authored EOT/MicroType Express parts, including
XOR obfuscation, so glyphs and metrics survive offline round-trips. Run-length
expansion is capped at 256 MiB per compressed block and malformed data fails
closed. PPTX has four variant slots per family and selects the closest available
regular/bold face weights. PDF-sourced headings of at least 20 pt also
use `bodyPr wrap="none"`, mapped back to CSS `nowrap`, to prevent font-metric
restoration from changing authored title line breaks; smaller labels and body
paragraphs retain normal Office wrapping.

PPTX paragraphs without an explicit bullet use the shape's own `a:lstStyle`
first, then inherit from their matching layout
placeholder's `a:lstStyle`, then the master placeholder or `p:txStyles`
title/body/other style. Resolution covers all nine levels, with layout entries
winning per level before index/type specificity. Direct `a:buChar`/`a:buAutoNum`
wins, and `a:buNone` deliberately suppresses the inherited marker. Ordered
`a:buAutoNum@startAt` values also survive in `List.start` and direct PDF
counters, including explicit restarts; accepted starts are bounded to
1…1,000,000. Direct PDF
rendering also applies the matching layout/master `a:xfrm` when a placeholder
has no usable transform on the slide, so inherited bullets and geometry share
the same box as the editable model. Direct PDF output also retains paragraph
alignment, left/right/first-line indents, point spacing, proportional or fixed leading,
and RTL direction from `a:pPr`; bullet indentation is added to authored indents.
The shape's own `a:lstStyle` supplies missing paragraph formatting in both model
and direct output, with direct `a:pPr` values overriding individual fields.
Layout/master placeholders and master text styles supply the remaining inherited
paragraph properties using the same priority and idx/type matching as bullets.
Sparse layout entries merge with master properties field by field, and master
text styles fill any remaining values; self-closing level entries are supported.
Paragraph `a:defRPr` supplies default character formatting to every run, with
field-level `a:rPr` overrides and no stale state for runs without properties.
Shape level styles provide the next-lower character defaults in the same cascade.
PPTX `dblStrike` is preserved as `CharStyle.dstrike` for model-based re-export;
the direct HTML/PDF renderer paints it as two separated vector rules.
PPTX `a:rPr@kern` also survives as `CharStyle.kern_min_pt` through editable
round-trips, including paragraph and shape default cascades. PPTX
`a:rPr@baseline` keeps its exact percentage as `CharStyle.baseline_shift_pt`
using the resolved font size; inherited size overrides and `normAutofit` rescale
it, direct HTML paints the point displacement without shrinking the authored
font, and PPTX/DOCX/ODT/ODP exports re-emit it without stacking categorical and
precise offsets. Numeric ODF `style:text-position` percentages re-import as the
same point displacement, with `100%` glyph scale preserved on export.
`modelToHtml()` and `modelToPdf()` apply the exact offset (or the categorical
super/subscript fallback), while `htmlToModel()` retains CSS point and
percentage `vertical-align` values through the editable round-trip. Non-finite
PPTX `a:rPr@sz` overrides are ignored in favour of the inherited size, keeping
baseline offsets and autofit geometry finite in both model and direct-PDF paths.
Non-finite `a:rPr@spc` and `a:rPr@kern` overrides likewise retain their inherited
values; non-finite `a:normAutofit@fontScale` values leave size and baseline
unchanged instead of collapsing the run's geometry. Non-finite paragraph
`marL`/`marR`/`indent`, `a:spcPts` and `a:spcPct` values fall back to the
shape/layout/master defaults for indents, spacing and line height. Office EMU
positions and extents are accepted only when finite; non-finite PPTX simple and
group `a:xfrm@rot` values likewise use the zero-rotation fallback, preserving
finite model frames and direct-PDF content. DOCX TWIP measurements are accepted
only when finite; invalid page, paragraph, tab and table metrics keep their
existing defaults instead of crashing direct-PDF conversion. ODF lengths are
accepted only when both the parsed value and its unit-converted result are
finite; invalid paragraph metrics, font sizes, column widths and border
measurements likewise retain their existing defaults.

For editable conversions, PDF axial shading patterns become `fill_gradient`
entries with colour stops and an exact bbox-relative `axis`; `modelToPdf()` paints
them back as real gradients. Radial shadings (type-3, both radii + `/Extend`)
round-trip as real gradients too; function/mesh/tiling patterns are preserved as
cropped RGBA raster fidelity fallbacks alongside a flat representative colour.
Soft-masked vector paints are baked into cropped RGBA
images so their appearance survives; those regions are no longer editable vector
shapes. The shared raster compositor implements all 16 PDF blend modes,
including the non-separable `Hue`, `Saturation`, `Color` and `Luminosity` modes,
with the ISO 32000 RGB luminosity/saturation functions. Form-XObject and direct
tiling-pattern painting honour the active external blend mode for each nested
primitive while keeping local colours and other graphics-state parameters
independent. `/BM` values may be names or arrays; the renderer and editable
state extractor resolve indirect names and select the first supported array
entry, preserving an explicit `Normal`. ExtGState updates are cumulative:
omitting `/BM` or `/SMask` preserves the current value, while an explicit
`/SMask /None` clears the soft mask. A present but empty or fully unrecognized
`/BM` array selects `Normal`. COLRv1 `PaintComposite` uses the complete OpenType
mapping: values 13–23 select the separable PDF modes and 24–27 author `Hue`,
`Saturation`, `Color` and `Luminosity` ExtGStates instead of falling back to
`Normal`. Every COLRv1 `PaintComposite`, including `SRC_OVER` and PDF blend
modes, and every `PaintColrLayers` with at least two children is rendered as
bounded straight-alpha RGBA groups with per-pixel colours and alpha. Porter-Duff,
separable/non-separable blends and simple layer alpha blending all perform their
colour calculations in linear light before converting back to sRGB. A single
solid fill can retain native vector output; glyph-to-page compositing remains
governed by the host PDF viewer. Raster fallbacks use 8 pixels per point where
budgets allow, at most 2048 pixels per axis, 4096 visited paint nodes and 256 MiB
of allocations, with controlled resolution retries. Linear, radial and sweep ColorLines honour
`Repeat` and `Reflect` through the raw-parameter raster sampler over their
actual stop intervals. Radial pixels outside the painted cone stay transparent;
full-turn sweep behavior is unchanged. Non-pad equal-angle sweeps paint nothing
and partial arcs use absolute-angle phase. Every non-empty linear, radial and
sweep ColorLine uses OpenType linear-light interpolation of premultiplied-alpha
stops. Resolved stops are stably sorted after variations, duplicate offsets
select the last stop at that position and empty ColorLines emit nothing. Raster
refusal emits no approximate native blend, mean-alpha or sweep-sector fallback.
COLRv1 `ClipList`/`ClipBox` static and variable bounds are resolved with outward
rounding and binary record lookup. A root clip wraps native vector layers or
defines the raster surface; empty boxes draw nothing. Referenced
`PaintColrGlyph` graphs reuse their paint definitions without forcing raster output.
COLRv1 variation indices that reach or exceed the `DeltaSetIndexMap` count use
its last logical entry, preserving the required deltas for every variable paint.
Map allocation and iteration are bounded by complete entries physically present,
so a truncated declared count cannot force disproportionate memory reservation.
Every paint graph is checked with the OpenType boundedness rules. A solid or
gradient without `PaintGlyph` is sampled over a frame bounded by its composite
or root `ClipBox`; genuinely unbounded glyphs and empty-only graphs emit nothing.
Reconstructed blocks also expose an optional `paint_order`; positioned
exports use it to preserve text/image/vector z-order without changing the model's
reading order. The PDF-to-PPTX fallback emits a fully keyed page in that order,
so an early full-slide background cannot cover titles painted later. Inter's
documented private-use case punctuation and single arrows are decoded to their
base Unicode characters, preventing font-specific tofu in Office conversion.
Material trending icons use `↘`, `→` and `↗` fallbacks while Web fonts preserve
the original icon glyphs alongside those aliases. Angle-only DrawingML diagonal
gradients use their full projected anchor-rectangle range during PDF rendering.

## Recipes

Task-oriented snippets using the high-level classes. Each assumes
`const giga = await GigaPdfEngine.loadDefault()` (Node) or
`GigaPdfEngine.load(url)` (browser), `Uint8Array` in/out, and a final `close()`.

### Merge several PDFs

```ts
const merged = giga.mergePdfs([first, second, third]); // one PDF, pages in order
```

Or, for finer control, append page-by-page yourself:

```ts
const doc = giga.open(first);                 // the base document
for (const extra of [second, third]) doc.appendPages(extra); // append every page
const merged = doc.saveCompressed();
doc.close();
```

### Image → PDF

```ts
const pdf = giga.imageToPdf(imageBytes); // PNG/JPEG/GIF/WebP/AVIF → one A4 page
// (image centred, shrink-to-fit, never upscaled; empty array if not an image)
```

The built-in JPEG decoder handles baseline, progressive and arithmetic streams.
Baseline scans honour `DRI`/`RST` restart intervals, including byte alignment,
the cyclic marker sequence and DC-predictor resets.

### Edit an image's alternative text

```ts
const doc = giga.open(pdfBytes);
const image = doc.imageElements(1)[0];
if (image) {
  // Address the real image by page + unified element index (not a figure-local
  // counter). The current structure alt is exposed as `image.alt`.
  doc.setImageAlt(1, image.index, "Sales growth by region");
}
const accessible = doc.toTagged({ pdfUa: true }); // /Figure + /Alt + PDF/UA-1 XMP
doc.close();
```

Use `setFigureAlt` only when you intentionally address the document-global figure
index. `setImageAlt` resolves the editor's unified image index for you.

### Split — extract a page range into a new PDF

```ts
const doc = giga.open(pdfBytes);
const partA = doc.extractPages([1, 2, 3]);    // a NEW, self-contained PDF…
const partB = doc.extractPages([4, 5, 6]);    // …links / fields / dests to dropped pages pruned
doc.close();
```

### Encrypt (AES-256) and re-open

```ts
// `fileId` is the document /ID (any stable string). AES-256 auto-generates the
// 32-byte key via Web Crypto; pass `opts.keySeed` to supply your own.
const locked = doc.saveEncrypted("user-pw", "doc-001", {
  ownerPassword: "owner-pw",
  algorithm: "aes256",           // "rc4" | "aes128" | "aes256" (default)
  // permissions: -44,           // PDF permission bitmask (optional)
});
doc.close();

const reopened = giga.openEncrypted(locked, "user-pw"); // null on a wrong password
reopened?.close();
// Inspect without opening:
const info = giga.encryptionInfo(locked); // { encrypted, permissions, version, revision }
```

### Digital signature

```ts
// (a) Self-signed — an ephemeral digital ID. `random` ≥ 256 host-entropy bytes.
//     fields = "name\treason\tdate\tnotBefore\tnotAfter" (PDF date strings).
const fields = "Jane Doe\tApproved\tD:20260618120000Z\t260618000000Z\t360618000000Z";
const random = crypto.getRandomValues(new Uint8Array(256));
const signed = doc.sign(fields, random);

// (b) PKCS#12 — your CA / eIDAS certificate + RSA key (.p12/.pfx), imported
//     natively. Throws on a wrong password / malformed file.
const signed2 = doc.signP12(p12Bytes, "p12-password", {
  name: "Jane Doe",
  reason: "I approve this document",
  date: "D:20260618120000Z",
  location: "Paris",
});

// (c) PAdES-B-T — add an RFC 3161 trusted timestamp (async: one TSA round trip).
//     Identity is the p12 above, or a self-signed id (random + notBefore/notAfter).
const timestamped = await doc.signTimestamped({
  p12: p12Bytes, password: "p12-password", name: "Jane Doe",
  tsaUrl: "https://freetsa.org/tsr",
  // tsaFetch: custom fetch (auth / proxy / SSRF allow-list — recommended in prod)
});

// (d) PAdES-LTV — B-T plus a /DSS (chain + OCSP/CRL the host fetches), so the
//     signature validates long-term. archiveTimestamp adds a B-LTA doc timestamp.
const ltv = await doc.signLtv({
  p12: p12Bytes, password: "p12-password",
  tsaUrl: "https://freetsa.org/tsr", archiveTimestamp: true,
  // revocationFetch / crlFetch: override the OCSP/CRL HTTP (SSRF allow-list)
});
doc.close();
```

> Timestamping and LTV need network the WASM core can't perform, so the engine
> emits the request bytes and the SDK does the HTTP. The OCSP/CRL/TSA URLs are
> **host-supplied** (LTV URLs come from the certificates) — in production pass
> `tsaFetch` / `revocationFetch` / `crlFetch` to apply your own SSRF allow-list.

### Annotate, then flatten

```ts
doc.addHighlight(1, 72, 690, 252, 704, 0xffff00);
doc.addTextNote(1, 300, 700, 0xff0000, { contents: "Check this clause", author: "Reviewer" });
doc.addSquare(1, 60, 680, 264, 712, 0xff0000, null);   // stroke red, no fill
const all = doc.annotations(1);                         // read back, with full metadata
doc.flattenAnnotations(1);                              // bake into page content (non-interactive)
const out = doc.save();
doc.close();
```

### HTML + CSS → PDF with auto-fetched Google Fonts

```ts
import type { HtmlFontRequest, HtmlFont } from "@qrcommunication/gigapdf-lib";

// Phase 1: ask the engine which fonts the HTML needs; the HOST fetches them
// (the wasm has no network). Phase 2: render with those fonts embedded.
async function fetchFonts(reqs: HtmlFontRequest[]): Promise<HtmlFont[]> {
  return Promise.all(reqs.map(async (r) => {
    const css = await (await fetch(r.url, {
      headers: { "User-Agent": "Mozilla/5.0 (Windows NT 10.0)" }, // → TTF, not WOFF2
    })).text();
    const ttf = new Uint8Array(await (await fetch(giga.parseCssFontUrl(css))).arrayBuffer());
    return { family: r.family, weight: r.weight, italic: r.italic, ttf };
  }));
}

const html = `<body style="font-family: Roboto"><h1>Invoice</h1><p>Net 30.</p></body>`;
const fonts = await fetchFonts(giga.htmlNeededFonts(html));
const pdf = giga.htmlRender(html, fonts, 595, 842, 36);  // A4 in points, 36pt margin
// Named sizes, per-side margins and a header/footer with {{page}}/{{pages}} tokens:
// giga.htmlRenderWith(html, fonts, { pageSize: "A4", header, footer });

// Shrink content wider than the page, with an optional scale floor (default 2/3):
const fitted = giga.htmlRenderWith(html, fonts, {
  pageSize: "A4",
  fitToPage: true,
  fitMinScale: 0.5,
});

// Characters that neither the supplied fonts nor the bundled fallback cover:
const missing = giga.uncoveredGlyphs(html, fonts); // sorted and deduplicated
```

### Make a scanned PDF searchable (host OCR → invisible text layer)

OCR itself runs **host-side** — it lives in the separate native crate
`gigapdf-ocr-rten` (PaddleOCR PP-OCR on a pure-Rust runtime), whose model weights
are far heavier than the lean WASM core. This SDK provides the **text-layer**
side: `addTextLayer` stamps recognized words back onto the page so the scan
becomes selectable & searchable. (For PDFs that already carry text, use
`toText`/`structuredText`/`search` — exact, no OCR needed.)

```ts
const doc = giga.open(scannedPdf);
const scale = 2;                                  // rasterise at 2× = 144 dpi for OCR
for (let page = 1; page <= doc.pageCount(); page++) {
  const { height } = doc.pageInfo(page);
  const png = doc.renderPage(page, scale);        // raster the page for your OCR service…
  const words = await ocrService(png);            // … your host OCR → [{ x, y, w, h, text }]
                                                  //    boxes in raster pixels (top-left)
  // Map each word box back to PDF user space (bottom-left, Y up) and stamp an
  // invisible (render-mode 3) text layer — selectable & searchable, pixel-aligned.
  doc.addTextLayer(page, words.map((w) => ({
    x: w.x / scale,
    y: height - (w.y + w.h) / scale,
    size: w.h / scale,
    text: w.text,
  })));
}
const searchable = doc.save();
doc.close();
```

### Metadata & bookmarks (outline)

```ts
doc.setMetadata("Title", "Quarterly report");
doc.setMetadata("Author", "Finance");
doc.setOutline([
  { title: "Summary", level: 0, page: 1 },
  { title: "Details", level: 0, page: 2 },
  { title: "Appendix", level: 1, page: 5 },
]);
const out = doc.save();
doc.close();
```

## Next.js (`output: "standalone"`)

`loadDefault()` reads `gigapdf.wasm` from the package directory. In standalone
output, add it to the route's `outputFileTracingIncludes` so it is copied into
the bundle:

```ts
// next.config.ts
outputFileTracingIncludes: {
  "/api/pdf/*": ["./node_modules/@qrcommunication/gigapdf-lib/gigapdf.wasm"],
}
```

Or call `GigaPdfEngine.load(bytes)` with bytes you read yourself.

## API surface

> **Full, per-method reference:** [`docs/SDK.md`](https://github.com/QrCommunication/gigapdf-lib/blob/main/docs/SDK.md)
> documents every method (parameters, return, notes) grouped by domain. Exact
> signatures and defaults also ship in the bundled `.d.ts`.

- **`GigaPdfEngine`** — `load`/`loadDefault`, `open`/`openEncrypted`,
  `txtToPdf`/`htmlToPdf`/`rtfToPdf`/`rtfToPdfBytes`/`officeToPdf`/`imageToPdf` (PNG/JPEG/GIF/WebP/AVIF → A4 page),
  `mergePdfs` (concatenate many PDFs), `fontCatalog`/`fontRequestUrl`/`parseCssFontUrl`.
- **`GigaPdfDoc`** — text intelligence (`textRuns`, `structuredText`,
  `pageBlocks`, `search`, `toText`, `elements`, `elementAt`, `documentLanguage`),
  editing (`replaceText`, `setTextRunStyle` (per-character restyle),
  `removeElement`, `moveElement`, `transformElement` (full affine — move + resize
  + rotate in place), `reorderElement` (native z-order — bring to front / send to
  back), `setPathStyle` (in-place vector restyle: fill/stroke/width/dash + **real
  opacity**), `setElementOpacity` (constant opacity on any element — text/image/shape),
  `duplicateElement`, `redact`, `redactPii` (irreversible — erases image pixels)),
  vector drawing
  (`addRectangle`, `drawLine`, `addEllipse`, `addPolygon`, `addPath` (SVG path),
  `addImage` (PNG/JPEG, alpha + opacity), `addImageWatermark` (stamp an image
  across pages), `addSvg` (native vector)), pages (`rotatePage`, `deletePage`,
  `movePage`, `appendPages`, `extractPages`, `resizePage`, `addPage`, `copyPage`,
  `pageInfo`),
  `renderPage` (and `renderPageNoText` — a text-free background for editors that
  overlay real editable text; vectors/gradients/images/annotations still rendered —
  plus `renderPageExcluding` — a background omitting specific elements for
  live-overlay editing),
  fonts (base-14 `addStandardText`, embed **any** TrueType/OpenType
  via `embedFont`/`addText`, font-aware editing `replaceText`,
  the document's own faces `embeddedFonts`/`extractFont`, `neededFonts`),
  conversions (`toText/Html/Docx/Pptx/Odp/Odt/Xlsx/Ods/Rtf/PdfA`, `toModel` for
  the unified editable model, plus engine-level `gridsToXlsx`/`gridsToOds` to
  emit Office output from a host-built table grid), security
  (`saveEncrypted` (AES-256 R6) + `permissionsToP`/`getPermissions`; **digital
  signatures**: self-signed `sign`, **PKCS#12** `signP12`, **PAdES-B-T** timestamped
  `signTimestamped` (RFC 3161 TSA), **PAdES-LTV** `signLtv` (DSS + OCSP/CRL, B-LT/B-LTA)),
  metadata (`getMetadata`, `setMetadata`), embedded files (`attachments` — extract
  every `/EmbeddedFiles` entry with its decoded bytes), annotations (`addSquare`,
  `addHighlight`, `addLineAnnotation`, `addFreeText`, `addUnderline`,
  `addStrikeOut`, `addInk`, `addStamp`, `annotations`, `removeAnnotation`,
  `flattenAnnotations`), links (`links`, `addUriLink`, `addGotoLink`, named
  destinations `addNamedDest`/`namedDests`/`addGotoLinkNamed`), outline
  (`outline`, `setOutline`), forms — read/fill (`fields`, `setTextField`,
  `setCheckbox`, `setRadio`, `setChoice`) **and create**
  (`addTextField`, `addCheckbox`, `addRadioGroup`, `addComboBox`, `addListBox`,
  each with an optional `FieldStyle`) plus `flattenForm` / `flattenFormXObjects`,
  margins & running header/footer (`pageMargins`/`setPageMargins`,
  `setHeader`/`setFooter`/`headerFooter`), and optional-content layers (`layers`,
  `addLayer`, `setLayerVisibility`, `setLayerLocked`, `removeLayer`).
- **HTML rendering engine** (on `GigaPdfEngine`) — `htmlNeededFonts(html)`
  returns the Google fonts to download (phase 1); `htmlRender(html, fonts,
  pageW?, pageH?, margin?)` renders HTML + CSS to PDF with those fonts embedded
  (phase 2). **No headless browser.** Block / inline / table / **flex**
  (`flex-direction`, `justify-content`, `flex-grow`) / **grid**
  (`grid-template-columns`) layout, selector cascade, pagination, and forced page
  breaks via CSS `page-break-before|after: always` / `break-*: page` or a
  `<pagebreak>` tag. **See the exhaustive list of supported HTML elements, CSS
  properties, units, colours and selectors in
  [`docs/HTML-CSS.md`](https://github.com/QrCommunication/gigapdf-lib/blob/main/docs/HTML-CSS.md).**
- **JavaScript** — a document's inline `<script>`s run **before layout** through
  a built-in Boa JS engine (no Chromium/Playwright), so script-driven
  content is rendered. It covers classes + `super`, closures, destructuring,
  `RegExp`, `Map`/`Set`, `Symbol`, `eval`/`Function`, and DOM bindings
  (`document.getElementById`, `querySelector(All)` with `>`/`+`/`~`/`[attr]`,
  `textContent`, `innerHTML`, `createElement`/`appendChild`, `classList`,
  `style`). `function*`/`async` bodies compile to a **suspendable bytecode VM**,
  so generators are **truly lazy** (infinite generators, bidirectional
  `.next(v)`, `yield*`) and `await` **yields** with spec microtask ordering. This
  happens automatically inside `htmlRender`/`htmlNeededFonts` — no extra call
  needed.

Every method is fully typed. Always `close()` a document when done to free the
WASM handle.

## Publishing

The npm package `@qrcommunication/gigapdf-lib` is published **from `sdk/`**,
after the WASM + SDK build (`pnpm run build:wasm && pnpm build` — CI runs both
steps before publishing):

```bash
npm publish --ignore-scripts --access public
```

`--ignore-scripts` is required: `sdk/package.json` has a `prepublishOnly` hook
(`pnpm run build:wasm && pnpm build`) that would otherwise rebuild during
publish.

**Never publish the application wrapper `@giga-pdf/pdf-engine` under the name
`@qrcommunication/gigapdf-lib`.** Incident `0.126.0`: the wrapper (workspace
dependencies, no engine WASM) was shipped by mistake and deprecated; `0.126.1`
restored the real Rust→WASM engine + SDK.

## License

**PolyForm Noncommercial License 1.0.0** © Rony Licha / QR Communication.
Free for noncommercial use; a commercial license is required otherwise. See
[`LICENSE`](LICENSE).
