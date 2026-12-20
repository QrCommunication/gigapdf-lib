import { describe, it, expect, beforeAll } from "vitest";
import { GigaPdfEngine } from "../src/index";
import type { GigaBlock, GigaGradient } from "../src/index";

// Exercises the model-producing importers that complete the bidirectional
// conversion matrix: `rtfToModel` / `txtToModel` / `imageToModel` are the
// inverses of `modelToRtf` / `to_text` / image embedding, mirroring the
// already-shipped `officeToModel` / `htmlToModel` / `mdToModel` / `csvToModel`.
// Every assertion runs through the production WASM binary.

describe("model importers (production WASM)", () => {
  let giga: GigaPdfEngine;
  beforeAll(async () => {
    giga = await GigaPdfEngine.loadDefault();
  });

  // Collect every paragraph run's text across the whole model tree.
  const allText = (blocks: GigaBlock[]): string => {
    let out = "";
    for (const b of blocks) {
      switch (b.kind.t) {
        case "paragraph":
          for (const r of b.kind.v.runs) if (r.t === "run") out += r.v.text;
          break;
        case "heading":
          for (const r of b.kind.v.para.runs) if (r.t === "run") out += r.v.text;
          break;
        case "list":
          for (const item of b.kind.v.items) out += allText(item.blocks);
          break;
        case "table":
          for (const row of b.kind.v.rows)
            for (const cell of row.cells) out += allText(cell.blocks);
          break;
        default:
          break;
      }
    }
    return out;
  };

  const firstPageBlocks = (model: ReturnType<typeof giga.txtToModel>): GigaBlock[] =>
    model.sections[0]?.pages[0]?.blocks ?? [];

  it("txtToModel: one paragraph per line, text preserved", () => {
    const model = giga.txtToModel("First line\nSecond line\n\nFourth");
    expect(model.sections.length).toBeGreaterThanOrEqual(1);
    const text = allText(firstPageBlocks(model));
    expect(text).toContain("First line");
    expect(text).toContain("Second line");
    expect(text).toContain("Fourth");
  });

  it("txtToModel → modelToPdf round-trips into a valid PDF", () => {
    const model = giga.txtToModel("Round trip me");
    const pdf = giga.modelToPdf(model);
    expect(new TextDecoder().decode(pdf.slice(0, 5))).toBe("%PDF-");
    const doc = giga.open(pdf);
    expect(doc.pageCount()).toBeGreaterThanOrEqual(1);
    doc.close();
  });

  it("rtfToModel: recovers plain text from a minimal RTF document", () => {
    const rtf = "{\\rtf1\\ansi Hello \\b bold\\b0 world.\\par}";
    const model = giga.rtfToModel(rtf);
    const text = allText(firstPageBlocks(model));
    expect(text).toContain("Hello");
    expect(text).toContain("bold");
    expect(text).toContain("world");
  });

  it("rtfToModel → modelToRtf is a stable round-trip (text survives)", () => {
    const rtf = "{\\rtf1\\ansi Stable text here.\\par}";
    const model = giga.rtfToModel(rtf);
    const back = giga.modelToRtf(model);
    expect(back).toContain("Stable text here");
  });

  it("imageToModel: wraps a PNG into a single full-page picture block", () => {
    const rgba = new Uint8Array([
      255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
    ]);
    const png = giga.rgbaToPng(rgba, 2, 2);
    const model = giga.imageToModel(png);
    expect(model).not.toBeNull();
    const blocks = firstPageBlocks(model!);
    const imageBlocks = blocks.filter((b) => b.kind.t === "image");
    expect(imageBlocks.length).toBe(1);
    // The bytes are interned in the model resource table.
    const res = model!.resources as { images?: Record<string, unknown> } | undefined;
    expect(Object.keys(res?.images ?? {}).length).toBeGreaterThanOrEqual(1);
  });

  it("imageToModel → modelToPdf re-embeds the picture into a valid PDF", () => {
    const rgba = new Uint8Array([
      255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
    ]);
    const model = giga.imageToModel(giga.rgbaToPng(rgba, 2, 2));
    expect(model).not.toBeNull();
    const pdf = giga.modelToPdf(model!);
    expect(new TextDecoder().decode(pdf.slice(0, 5))).toBe("%PDF-");
  });

  it("imageToModel rejects non-image bytes (null)", () => {
    expect(giga.imageToModel(new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]))).toBeNull();
  });

  it("ODT and ODP round-trip exact baseline shifts through production WASM", () => {
    const model = giga.txtToModel("up");
    const block = model.sections[0]?.pages[0]?.blocks[0];
    expect(block?.kind.t).toBe("paragraph");
    if (block?.kind.t !== "paragraph") throw new Error("paragraph expected");
    const first = block.kind.v.runs[0];
    expect(first?.t).toBe("run");
    if (first?.t !== "run") throw new Error("run expected");
    first.v.style.size_pt = 20;
    first.v.style.valign = "super";
    first.v.style.baseline_shift_pt = 8.5;
    const down = structuredClone(first);
    down.v.text = "down";
    down.v.style.valign = "sub";
    down.v.style.baseline_shift_pt = -7.5;
    block.kind.v.runs = [first, down];

    for (const convert of [giga.modelToOdt, giga.modelToOdp]) {
      const bytes = convert.call(giga, model);
      const back = giga.officeToModel(bytes);
      const json = JSON.stringify(back);
      expect(json).toContain('"baseline_shift_pt":8.5');
      expect(json).toContain('"baseline_shift_pt":-7.5');
    }
  });

  it("HTML and PDF preserve exact model baseline shifts through production WASM", () => {
    const model = giga.txtToModel("Base ");
    const block = model.sections[0]?.pages[0]?.blocks[0];
    expect(block?.kind.t).toBe("paragraph");
    if (block?.kind.t !== "paragraph") throw new Error("paragraph expected");
    const base = block.kind.v.runs[0];
    expect(base?.t).toBe("run");
    if (base?.t !== "run") throw new Error("run expected");
    base.v.style.size_pt = 20;
    const raised = structuredClone(base);
    raised.v.text = "Raised";
    raised.v.style.valign = "super";
    raised.v.style.baseline_shift_pt = 8.5;
    const lowered = structuredClone(base);
    lowered.v.text = " Lowered";
    lowered.v.style.valign = "sub";
    lowered.v.style.baseline_shift_pt = -7.5;
    block.kind.v.runs = [base, raised, lowered];

    const html = giga.modelToHtml(model);
    expect(html).toContain("vertical-align:8.5pt");
    expect(html).toContain("vertical-align:-7.5pt");
    const json = JSON.stringify(giga.htmlToModel(html));
    expect(json).toContain('"baseline_shift_pt":8.5');
    expect(json).toContain('"baseline_shift_pt":-7.5');

    const doc = giga.open(giga.modelToPdf(model));
    const elements = doc.textElements(1);
    const baseY = elements.find((element) => element.text.includes("Base"))?.y;
    const raisedY = elements.find((element) => element.text.includes("Raised"))?.y;
    const loweredY = elements.find((element) => element.text.includes("Lowered"))?.y;
    expect(baseY).toBeDefined();
    expect(raisedY).toBeDefined();
    expect(loweredY).toBeDefined();
    expect(raisedY! - baseY!).toBeCloseTo(8.5, 0);
    expect(baseY! - loweredY!).toBeCloseTo(7.5, 0);
    doc.close();
  });

  it("gradients expose the exact PDF axis alongside the angle fallback", () => {
    const gradient: GigaGradient = {
      stops: [
        { pos: 0, color: [1, 0, 0], alpha: 1 },
        { pos: 1, color: [0, 0, 1], alpha: 1 },
      ],
      angle_deg: 0,
      axis: [0, 0, 1, 0],
    };
    expect(gradient.axis).toEqual([0, 0, 1, 0]);
  });
});
