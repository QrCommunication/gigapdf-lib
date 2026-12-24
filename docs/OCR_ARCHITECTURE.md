# OCR architecture

gigapdf-lib's OCR is a **host-side** engine in the **`gigapdf-ocr-rten`** crate. It runs
**PaddleOCR PP-OCR** models through **RTen** — a pure-Rust ONNX inference runtime (the engine
behind `ocrs`), with **no C++ and no Tesseract dependency**. The lean `core`/`wasm`
crates stay free of ML dependencies (pure `std` plus RustCrypto + Boa); the heavy ML weights live
in this native crate and the host exposes OCR as a service/endpoint.

> Historical note: earlier versions shipped a from-scratch, hand-trained int8 CRNN/CTC recognizer
> embedded in the pure-`std` core. It was retired — per-tensor int8 quantization collapsed recurrent
> non-Latin recognizers, and the small models lost to Tesseract on complex scripts. The pivot to
> pre-trained PaddleOCR on RTen replaced it entirely. See [`OCR_TRAINING_LOG.md`](OCR_TRAINING_LOG.md)
> for that engine's archived log.

## 1. Pipeline

```
PDF page ──render_page(scale)──▶ PNG ──▶ RGB image
                                          │
                                          ▼
                              ┌─ DBNet text detector (shared, language-agnostic)
                              │     prob map → binarize → connected-component boxes → unclip
                              ▼
                        line crops (reading order: column by column, then top→bottom)
                              │
                              ▼
              ┌─ per line: run EVERY loaded recognizer (PaddleOCR SVTR/CRNN + CTC)
              │     keep the readings that read their OWN script, pick the most confident  ◀── auto selection
              ▼
        decoded text (RTL recognizers reverse visual→logical) + box + confidence + winning model
```

- **Detection** — one **DBNet** model (`det.rten`) for all scripts: preprocess (ImageNet
  normalize, long side ≤ 960, dims ×32) → probability map `[1,1,H,W]` → threshold 0.3 →
  4-connected components → axis-aligned boxes → unclip (expand ~30% of box height) → original-image
  coords.
- **Reading order** — `reading_order` splits a page into columns when a vertical band that almost
  no box crosses separates groups of comparable size (a gutter), then forms rows by vertical
  overlap and reads each row left to right. A grid of cells (a table, a form) keeps reading row by
  row. A box that crosses a gutter (a full-width title, a banner, a figure) is read where it
  stands: the columns above it, the box, then the columns below it. Boxes much wider than a
  typical line are set aside when looking for the gutter, so a header and a footer cannot hide it.
  Measured on a real two-column paper: 24.7 % of line pairs out of order before, 1.0 % after.
- **Recognition** — per-language **SVTR/CRNN + CTC** (`<lang>/model.rten` + `dict.txt`). Input is a
  line crop resized to height 48, RGB, normalized `(px/255 − 0.5)/0.5`, `[1,3,48,W]`. Output
  `[1,T,C]` → CTC greedy decode (argmax per step, collapse repeats, drop blank).
- **Automatic script selection** — with several recognizers loaded, each line is run through all of
  them; a recognizer only competes when at least half of the letters it read belong to **its own
  script** (`Script` in `REC_MODELS`, `NATIVE_SCRIPT_MIN_RATIO`), and the most confident survivor
  wins. Confidence is a **probability in `[0, 1]`**: a recognizer whose output is not a
  distribution (our hand-trained CRNNs emit raw logits) is softmaxed first, so its score stays
  comparable with the PaddleOCR models. Without the gate, a recognizer that is confidently reading
  a script it does not know wins every line — measured on a French scan, the Hebrew model took the
  page's word recall from 86 % to 1.5 %. No separate script-classifier model is needed; the shared
  detector is script-agnostic, only the recognizer + dict vary.

## 2. CTC charlist convention

Profile-dependent (see §4):

- **PaddleStd**: class 0 = blank, 1..=N = `dict.txt` lines, N+1 = space (`use_space_char`); output
  dim = `len(dict) + 2`.
- **Gray32**: `dict.txt` IS the alphabet (idx i → char), blank = `len(alphabet)` (last class);
  output dim = `len(alphabet) + 1`.

`load_charlist` builds the right list + blank index from the profile.

## 3. RTL scripts (Arabic, Hebrew)

A CTC model scans left→right and emits glyphs in **visual** order. For RTL scripts that is the
reverse of logical (reading) order, so RTL recognizers are flagged `rtl: true` and the decoded token
sequence is put back in logical order by `visual_to_logical`: the left-to-right runs (digits, Latin
words) are restored first — the bidi algorithm keeps them in their own order inside a
right-to-left line — and the line is then reversed as a whole. A plain reversal mirrored them
(`6202` for `2026`, `65.432,1` for `1,234.56`); measured on Arabic scans the character error rate
drops from 11.5 % to 8.9 % and from 10.1 % to 7.1 % with the run-aware conversion. Embedded LTR runs (digits, Latin) are handled by the
BiDi algorithm at training time.

A recognizer may declare the order it emits in an `emission_order.txt` sitting next to its weights
(`visual` or `logical`); `load_models_dir` reads it and it wins over the manifest default, so a
retrained model never depends on someone remembering to flip the flag.

**The shipped Hebrew weights are the exception and are flagged `rtl: false`.** Measured against
`ronylicha/gigapdf-ocr-hebrew` on real Israeli scans, the recognizer already emits **logical**
order, so the reversal returned visual-order text (19 of 51 lines of a tax form matched the source
better reversed, and un-reversing lifts word recall from 13.3 % to 14.6 % on that page and from
19.4 % to 26.4 % on a payslip). A model retrained with the visual-order labels of
`tools/train_hebrew.py` needs `rtl: true`. The Arabic entry keeps `rtl: true` — no Arabic ground
truth was available to measure it.

## 4. Languages & input profiles

14 recognizers (shared DBNet detector). PaddleOCR PP-OCRv3/v4 covers 12 printed scripts; **Hebrew**
is our own trained CRNN (PaddleOCR/EasyOCR/MMOCR ship none); **`latin_hw`** is our own handwriting
CRNN (trained on real IAM/RIMES/… lines + synthetic). Each recognizer declares an **input profile**
(`Profile` in `lib.rs`):

- **`PaddleStd`** — PaddleOCR convention: RGB, height 48, normalize `(px/255−0.5)/0.5`, `[1,3,48,W]`
  (dynamic width); CTC **blank = 0**, charlist `[blank] + dict + [space]`.
- **`Gray32`** — our handwriting CRNN: **grayscale**, height 32, ink `= 1 − gray` (dark text → 1),
  tight-cropped to the ink and resized at its **natural (dynamic) width** `[1,1,32,W]` (standard
  `nn.LSTM` → dynamic-width ONNX, so no padding); CTC **blank = last**, charlist = the dict alphabet.

| key | script | RTL | profile | source |
|---|---|---|---|---|
| `ar` | Arabic | ✔ | PaddleStd | PaddleOCR `arabic_PP-OCRv3_rec` |
| `he` | Hebrew | ✔ | PaddleStd | **our trained CRNN** (`tools/train_hebrew.py`, ONNX→RTen) |
| `zh` / `zh_tw` | Chinese (Simp./Trad.) | | PaddleStd | `ch_PP-OCRv4_rec` / `chinese_cht_PP-OCRv3_rec` |
| `ja` / `ko` | Japanese / Korean | | PaddleStd | `japan_PP-OCRv3_rec` / `korean_PP-OCRv3_rec` |
| `cyrillic` | Russian/Ukrainian/… | | PaddleStd | `cyrillic_PP-OCRv3_rec` |
| `devanagari` | Hindi/Marathi/… | | PaddleStd | `devanagari_PP-OCRv3_rec` |
| `en` / `latin` | English / French·German·… (printed) | | PaddleStd | `en_PP-OCRv4_rec` / `latin_PP-OCRv3_rec` |
| `ta` / `te` / `kn` | Tamil / Telugu / Kannada | | PaddleStd | `ta`/`te`/`ka_PP-OCRv3_rec` |
| `latin_hw` | **Latin/Cyrillic/Greek handwriting** | | Gray32 | **our trained CRNN** (`tools/train_handwriting.py`, real IAM/RIMES/… + synthetic) |

The manifest is `REC_MODELS` in `crates/ocr-rten/src/lib.rs` — `(name, subdir, rtl, profile,
script)`. Add a language by appending an entry (its `script` is what gates it in auto selection)
and dropping its `<subdir>/{model.rten,dict.txt}` into the models dir — PaddleOCR covers 100+
scripts. A model registered through `add_rec` / `add_rec_profiled` declares `Script::Any` and is
never gated; `add_rec_scripted` takes the script explicitly.

### Handwriting is opt-in (not in auto-selection)

Auto script selection (`recognize_page`) competes **only PaddleStd printed recognizers** by
probability-scale confidence. Handwriting (`Gray32`) models are **excluded** from that competition: an
undertrained/specialized CRNN is overconfident on out-of-domain input and would hijack routing
(and mean-logit isn't comparable across alphabet sizes anyway). So handwriting is **explicit** —
the caller selects it when the input is known to be handwriting, via `recognize_page_with(img,
"latin_hw")` / `recognize_line_with`. This matches the old engine, where the host explicitly loaded
the HW model for handwriting-heavy input.

## 5. Public API

```rust
use gigapdf_ocr_rten::{OcrEngine, OcrWord};

// Load the shared detector + every available recognizer from a models dir.
let eng = OcrEngine::load_models_dir("models")?;

// OCR a raw image:
for line in eng.recognize_page(&rgb_image)? { /* line.text, .bbox, .confidence, .model */ }

// OCR a PDF page (rasterized via gigapdf-core), boxes in PDF user space:
let words: Vec<OcrWord> = eng.ocr_pdf_page(&doc, page, 2.0)?;
let text: String        = eng.ocr_pdf_page_text(&doc, page, 2.0)?;

// Handwriting (opt-in — bypasses auto selection):
let hw: Vec<Line> = eng.recognize_page_handwriting(&rgb_image)?; // or recognize_page_with(.., "latin_hw")
```

- `OcrEngine::new(det)` + `add_rec(name, rec, dict, rtl)` / `add_rec_profiled(.., profile)` — build incrementally.
- `OcrEngine::load(det, rec, dict)` — single-recognizer convenience.
- `recognize_page` / `recognize_line_auto` — auto script selection over printed recognizers.
- `recognize_page_with(img, name)` / `recognize_line_with(line, name)` — force a specific recognizer
  (e.g. `"latin_hw"` for handwriting).
- `OcrWord { text, x, y, width, height, confidence, model }` — PDF user space (bottom-left origin),
  the replacement for the old `Document::ocr_page`.

## 6. Models & deployment

Models are **not committed** (kept out of the lean package, like fonts). At deploy time:

1. `crates/ocr-rten/tools/fetch_models.sh [out_dir]` downloads PaddleOCR ONNX (det + 12 rec) from
   `deepghs/paddleocr` on Hugging Face and converts each to `.rten` (`pip install rten-convert`).
2. **Hebrew** — pull the pre-trained weights from Hugging Face
   (**`ronylicha/gigapdf-ocr-hebrew`**: `model.rten` + `dict.txt`) into `<out_dir>/hebrew/`, or retrain
   with `crates/ocr-rten/tools/train_hebrew.py` (→ ONNX → `rten-convert`).
3. **Handwriting** (`latin_hw`) — pull the pre-trained weights from Hugging Face
   (**`ronylicha/gigapdf-ocr-handwriting`**: `model.rten` + `dict.txt`) into `<out_dir>/latin_hw/`,
   or retrain with `crates/ocr-rten/tools/train_handwriting.py` (real IAM/RIMES/NorHand/… via
   `hw_datasets` + synthetic → dynamic-width ONNX → `rten-convert`).

Layout consumed by `load_models_dir`:

```
models/
  det.rten
  arabic_PP-OCRv3_rec/{model.rten,dict.txt}
  hebrew/{model.rten,dict.txt}
  latin_hw/{model.rten,dict.txt}
  …
```

## 7. WASM boundary

The OCR engine is **native only** (RTen + the models are far heavier than the WASM
core, and run server-side). The WASM SDK keeps the text-layer/extraction/search APIs
(`toText`, `structuredText`, `search`, `addTextLayer`) — to make a scan searchable, OCR it
host-side with `ocr_pdf_page` and stamp the words back with `addTextLayer`.
Rasterising a scan now decodes only the image XObjects actually painted by the page's `Do`
operators (`page_images_painted` in `crates/core/src/document.rs`), so `ocr_pdf_page` no longer
decodes every page of a multi-page scan to rasterise one — see the *Image-only / scanned PDFs*
paragraph in [`SDK.md`](SDK.md).

## 8. Quality

### Re-reading numeric zones of a mixed right-to-left line

On a line that carries both Hebrew and figures, merging the two **full-line** readings does not
improve accuracy. Measured on the 22 mixed lines of a real Israeli tax form (242 expected words:
194 Hebrew, 48 figures/Latin):

| recognizer | Hebrew words | figures / Latin |
|---|---|---|
| `he` | **8.8 %** | 20.8 % |
| `en` | 0 % | **35.4 %** |
| `latin` | 0 % | 29.2 % |
| all others | 0 % | 2.1 – 25.0 % |

`en` does read figures better, but only on lines that contain *no* Hebrew at all (86–97 % there,
which the letters-free rule already routes to it). On a mixed line it reads the Hebrew glyphs as
Latin letters, so its reading is a full-length Latin string whose figures are not reliably
aligned with the Hebrew reading. Measured, on both Hebrew pages:

- merging the two readings by character alignment (edit distance, glyph-advance positions,
  UAX#9-style run rules), replacing only digits, replacing only digit runs, requiring a
  digit-dominant or a short secondary reading, or gating on a confidence margin: **neutral at
  best, −0.4 to −1.2 points of word recall otherwise**; no Hebrew word is ever lost, because the
  merge keeps every right-to-left character;
- cropping the numeric region from the CTC timestep positions and reading that crop with `en`:
  **neutral** — the position estimate does not isolate the figures (a 9 px crop reads as `DA`,
  `PPAP`, `RePe`).

The implemented path gets those boxes from the line image itself: Otsu-style thresholding,
8-connected components, and word groups separated by a gap derived from the median glyph height.
On a line won by `he`, groups that sit in the same baseline band as figures are re-read with
`latin`, including a second DBNet detection on the padded group crop. A reading competes only at
confidence ≥ 0.95, when it contains only figures/separators and has no more digits than connected
components. The readings are mapped monotonically to the Hebrew line's left-to-right runs by
component count (maximum normalized cost 0.75); replacements are applied from the last offset to
the first, so every Hebrew character stays in place.

Paired whole-page measurements (all words / figures-Latin / Hebrew) on the reference build and the
implemented pipeline:

| page | reference build | component re-reading |
|---|---|---|
| tax form | 0.1542 / 0.5312 / 0.0962 | **0.1667 / 0.6250** / 0.0962 |
| payslip | 0.3214 / 0.5538 / 0.0880 | 0.3214 / 0.5538 / 0.0880 |

The simpler exact-count splice is neutral on both pages. Text-similarity alignment reaches the
same tax-form score but changes more lines; component-count alignment with the confidence gate
keeps the same gain with fewer replacements.


PaddleOCR is state of the art and beats Tesseract on most scripts. Validated so far: a Chinese line
decoded 100% (confidence 0.999); multilingual auto-routing correct on a mixed page (Korean→`ko`,
Japanese→`ja`, Russian→`cyrillic`), Korean & Latin perfect, Cyrillic ~90%. Detection + recognition
both run through RTen with no external binary.
