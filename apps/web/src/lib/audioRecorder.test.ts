import { describe, expect, it } from "vitest";
import { Segmenter, downsample, extractContextTerms, stitchTranscript } from "./audioRecorder";

function toneBlock(size: number, amplitude: number): Float32Array {
  const out = new Float32Array(size);
  for (let i = 0; i < size; i += 1) out[i] = Math.sin(i * 0.15) * amplitude;
  return out;
}

describe("Segmenter", () => {
  it("keeps normal utterances whole and dispatches on a natural pause once ~18 s have accumulated", () => {
    const sr = 16_000;
    const block = 1600; // 100 ms per block
    const seg = new Segmenter(sr);

    // 10 seconds of speech + brief 600 ms breath stays intact as one whole sentence
    for (let i = 0; i < 100; i += 1) {
      expect(seg.push(toneBlock(block, 0.2))).toBeUndefined();
    }
    for (let i = 0; i < 6; i += 1) {
      expect(seg.push(toneBlock(block, 0.001))).toBeUndefined();
    }
    // Continue speaking past 18 seconds
    for (let i = 0; i < 85; i += 1) {
      expect(seg.push(toneBlock(block, 0.2))).toBeUndefined();
    }
    // 900 ms natural pause dispatches cleanly without overlap
    let emitted;
    for (let i = 0; i < 9; i += 1) {
      emitted = seg.push(toneBlock(block, 0.001)) ?? emitted;
    }
    expect(emitted).toBeDefined();
    expect(emitted!.overlapped).toBe(false);
    expect(emitted!.chunks.length).toBeGreaterThanOrEqual(180);
  });

  it("carries boundary overlap when forced to cut nonstop speech at 28 s", () => {
    const sr = 16_000;
    const block = 1600; // 100 ms
    const seg = new Segmenter(sr);

    let first;
    for (let i = 0; i < 285; i += 1) {
      first = seg.push(toneBlock(block, 0.25)) ?? first;
      if (first) break;
    }
    expect(first).toBeDefined();
    expect(first!.overlapped).toBe(false);

    // Push a little more speech and finish; tail segment knows it started with overlap
    seg.push(toneBlock(block, 0.25));
    const tail = seg.finish();
    expect(tail).toBeDefined();
    expect(tail!.overlapped).toBe(true);
    expect(tail!.chunks.length).toBeGreaterThanOrEqual(6);
  });
});

describe("downsample", () => {
  it("preserves speech-band 1 kHz signal while attenuating 12 kHz aliasing energy", () => {
    const fromRate = 48_000;
    const toRate = 16_000;
    const len = 4800; // 100 ms
    const passband = new Float32Array(len);
    const aliasTone = new Float32Array(len);
    for (let i = 0; i < len; i += 1) {
      passband[i] = Math.sin((2 * Math.PI * 1000 * i) / fromRate);
      aliasTone[i] = Math.sin((2 * Math.PI * 12_000 * i) / fromRate);
    }
    const passOut = downsample(passband, fromRate, toRate);
    const aliasOut = downsample(aliasTone, fromRate, toRate);
    const rms = (arr: Float32Array) => {
      let s = 0;
      // Ignore edge transient samples
      for (let i = 32; i < arr.length - 32; i += 1) s += arr[i]! * arr[i]!;
      return Math.sqrt(s / (arr.length - 64));
    };
    expect(rms(passOut)).toBeGreaterThan(0.68); // ideal 1 kHz sine RMS = 0.707
    expect(rms(aliasOut)).toBeLessThan(0.02); // >30 dB aliasing suppression
  });
});

describe("stitchTranscript", () => {
  it("deduplicates overlapping CJK and English phrases on forced cuts", () => {
    expect(stitchTranscript("帮我看一下历史会话读取", "会话读取逻辑为什么不一致", true)).toBe(
      "帮我看一下历史会话读取逻辑为什么不一致",
    );
    expect(stitchTranscript("Check the GitHub Actions", "GitHub Actions workflow please", true)).toBe(
      "Check the GitHub Actions workflow please",
    );
    expect(stitchTranscript("用 Rust 和", "Tauri 来实现", false)).toBe("用 Rust 和 Tauri 来实现");
  });

  it("avoids duplicate sentence punctuation after overlap removal", () => {
    expect(stitchTranscript("不要提交。", "提交。", true)).toBe("不要提交。");
    expect(stitchTranscript("Run git.", "git. Then test.", true)).toBe("Run git. Then test.");
    expect(stitchTranscript("不要修改", "修改这个文件", true)).toBe("不要修改这个文件");
    expect(stitchTranscript("不要修改。", "修改，然后测试。", true)).toBe("不要修改。然后测试。");
    expect(stitchTranscript("Check Rust!", "rust! Next step.", true)).toBe("Check Rust! Next step.");
  });

  it("does not strip non-overlapping speech when overlapped is false", () => {
    expect(stitchTranscript("第一句", "第一句重复确认", false)).toBe("第一句第一句重复确认");
  });
});

describe("extractContextTerms", () => {
  it("keeps visible project and agent names while ignoring scratch folders", () => {
    expect(extractContextTerms("D:\\Dev\\Projects\\verre", "Claude Code")).toEqual(["verre", "Claude Code"]);
    expect(extractContextTerms("C:\\Users\\Chris\\.verre\\scratch\\2026-12-15-foo-a1b2c3", "Codex")).toEqual(["Codex"]);
    expect(extractContextTerms(null, "Antigravity")).toEqual(["Antigravity"]);
  });
});
