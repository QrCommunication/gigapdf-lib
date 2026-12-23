# OCR models & data

The OCR engine (`gigapdf-ocr-rten`) runs **pre-trained PaddleOCR PP-OCR** models — so for almost
every language there is **no training and no training data to manage**: the models are downloaded
and converted to RTen's `.rten` format at deploy time. The single exception is **Hebrew**, which
PaddleOCR/EasyOCR/MMOCR do not ship, so we train it ourselves on synthetic data.

> Historical note: the retired hand-trained CRNN engine needed a large multi-script training-data
> catalogue (EMNIST, IAM, CASIA, ICDAR/MLT, Leipzig/Wikipedia corpora, Noto fonts, TRDG/SynthTIGER,
> handwriting datasets, …). None of that is needed now — PaddleOCR already trained on it. The old
> catalogue is gone; this document covers only what the current engine uses.

## 1. Pre-trained PaddleOCR models (12 languages)

Source: **`deepghs/paddleocr`** on Hugging Face (PaddleOCR PP-OCRv3/v4 inference models exported to
ONNX). One shared **DBNet** detector + one **SVTR/CRNN+CTC** recognizer per language, each with its
own `dict.txt` character list.

Fetched + converted by **`crates/ocr-rten/tools/fetch_models.sh`**:

```
det  : ch_PP-OCRv4_det
rec  : arabic · ch_PP-OCRv4 · chinese_cht · cyrillic · devanagari · en_PP-OCRv4
       japan · ka (Kannada) · korean · latin · ta (Tamil) · te (Telugu)
```

ONNX → `.rten` conversion uses `rten-convert` (`pip install rten-convert`). PaddleOCR PP-OCRv4/v5
covers **100+ scripts** — to add one, drop its `model.rten` + `dict.txt` into the models dir and add
an entry to `REC_MODELS` in `crates/ocr-rten/src/lib.rs`.

## 2. Hebrew (the only newly-trained model)

PaddleOCR has no Hebrew model. Hebrew is a small, non-stacking alphabet (≈22 letters + 5 finals),
so a compact CRNN+CTC trains well on synthetic data. Trainer: **`crates/ocr-rten/tools/train_hebrew.py`**.

- **Fonts:** ~10 Hebrew typefaces (Noto Serif/Rashi Hebrew, David Libre, Frank Ruhl Libre, Heebo,
  Rubik, Assistant, Secular One, Suez One) — variety for generalization.
- **Text — letter-level, not word-level (critical):** **45% of lines are random Hebrew letter/digit
  sequences**, the rest a broad Hebrew word list + digits + occasional Latin runs; light scan-like
  augmentation (small rotation, gaussian noise). The random-sequence fraction is what makes the model
  learn **letters in every context** rather than memorizing a fixed vocabulary — an earlier revision
  trained only on a ~60-word list and failed on unseen words (e.g. `בדיקה`); the current model reads
  unseen words correctly.
- **RTL:** labels are in **visual** order via `python-bidi` `get_display` (logical → visual), so the
  CTC model learns the left-to-right glyph order; the engine turns that back into logical order at
  inference (`visual_to_logical`, which restores the digit/Latin runs the bidi algorithm keeps in
  their own order inside a right-to-left line). Digits/Latin embedded in RTL are ordered by the BiDi
  algorithm.
- **The image must be the line as a scan shows it.** The renderer (`tools/hebrew_render.py`) draws
  the *logical* string with a bidi-capable rasteriser (`direction="rtl"`). Handing the rasteriser
  the already-visual string made it run the bidi algorithm a second time, so the image showed the
  glyphs in logical order while the label stayed visual: image and label disagreed and the model had
  to learn a whole-line reversal instead of reading. `tools/check_hebrew_labels.py` fails on that
  misalignment (it did, 5/5 samples, before the renderer was fixed).
- **Shipped weights are the exception.** `ronylicha/gigapdf-ocr-hebrew` was trained before that fix:
  it learned the reversal, so it already emits logical order and the manifest keeps `rtl: false` for
  it. A retrained model emits visual order and ships an `emission_order.txt` (`visual`) next to its
  weights, which `OcrEngine::load_models_dir` reads.
- **Charlist:** aligned exactly with `OcrEngine` (`[blank] + chars + [space]`, 107 chars → 109 classes);
  emitted as `ocr_hebrew.dict.txt`.
- **Output:** CRNN (conv → BiLSTM 384 → CTC) exported to ONNX (legacy exporter, `dynamo=False`) →
  `rten-convert` → `.rten`. Same input convention as PaddleOCR recognizers (RGB, H=48,
  `(px/255−0.5)/0.5`, `[1,3,48,W]`) so it slots into the shared pipeline.
- **Run:** `python train_hebrew.py --fonts ~/hebrew_fonts --out models/ocr_hebrew --nlines 50000 --epochs 30`.
  Drop the resulting `.rten` + dict into `<models_dir>/hebrew/{model.rten,dict.txt}`.
- **Pre-trained weights:** published on Hugging Face — **`ronylicha/gigapdf-ocr-hebrew`** (`model.onnx`
  + `model.rten` + `dict.txt`); pull from there instead of retraining.

## 3. Handwriting (`latin_hw`) — our own trained CRNN

PaddleOCR is printed-text only. For **handwriting** (Latin/Cyrillic/Greek) we train our own
CRNN — **`tools/train_handwriting.py`** — on the `alpha` alphabet (557 chars: Latin-ext + Cyrillic +
Greek), using:

- **Real handwriting lines** (the gold data) via `hw_datasets` (ungated HF mirrors, cached in
  `/tmp/ocr_hw`): IAM, RIMES, NorHand, NewsEye, Belfort, POPP, Esposalles (Latin) + a synthetic
  Cyrillic-handwriting set — ~100k real lines.
- **Synthetic lines** from `corpora` × fonts, with a handwriting-font fraction (`GIGA_OCR_HW_FRAC`)
  for breadth on glyphs the real corpora under-cover (Cyrillic/Greek).

Architecture: conv backbone → bidirectional **`nn.LSTM`** → CTC. Exported to a **dynamic-width**
ONNX (standard LSTM op) so the engine feeds each line at its natural width — no fixed-width padding.
Strip convention: grayscale H32, ink=1, blank-last (the `Gray32` profile). **Opt-in**
(`recognize_page_handwriting` / `recognize_page_with(img, "latin_hw")`), since a handwriting model is
overconfident on printed/other-script input and must not enter auto script selection.

Run: `PYTHONPATH=tools/ocr GIGA_OCR_HW_REAL="iam,rimes,belfort,esposalles,newseye,norhand,popp,cyrillic"
GIGA_OCR_HW_FRAC=0.45 python train_handwriting.py --out models/ocr_handwriting --nlines 40000 --epochs 30`,
then `rten-convert` → `<models_dir>/latin_hw/{model.rten,dict.txt}`.

## 4. Adding a new language

1. **PaddleOCR already supports it** → add its `rec/<lang>` to `fetch_models.sh`, add an entry to
   `REC_MODELS`, redeploy.
2. **PaddleOCR doesn't support it** (like Hebrew) → adapt `train_hebrew.py` (charset + fonts +
   corpus + `rtl` flag), train, convert, drop into the models dir.

No data catalogue to maintain: pre-trained for the common case, one small synthetic trainer for the
gaps.
