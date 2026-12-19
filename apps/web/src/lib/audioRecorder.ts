const TARGET_SAMPLE_RATE = 16_000;
const PREROLL_CHUNKS = 4; // ~340 ms at 48 kHz / 4096 samples so soft first syllables ("不要") are preserved
const TAIL_KEEP_CHUNKS = 4; // ~340 ms trailing audio kept after speech so soft sentence endings are preserved
const TRAILING_SILENCE_MS = 650;
const NATURAL_PAUSE_MS = 850;
const PREFERRED_SEGMENT_MS = 18_000;
const MAX_PAUSE_MS = 1_100;
const LONG_PAUSE_MS = 1_200;
const MAX_SEGMENT_MS = 28_000;
const CUT_WINDOW_MS = 10_000;
const OVERLAP_MS = 600;

export interface AudioSegment {
  base64: string;
  durationMs: number;
  /** True when a forced mid-speech cut carried overlapping boundary audio into the next segment. */
  overlapped: boolean;
}

export interface Recording extends AudioSegment {
  /** Audio the microphone delivered, speech or not. */
  capturedMs: number;
  /** Whether any of it was loud enough to count as speech. */
  heardSpeech: boolean;
  /** Whether it ran to the moment recording stopped; false when its last moments may be missing. */
  complete: boolean;
}

export interface RecordingSession {
  stop: () => Promise<Recording>;
  cancel: () => void;
}

interface Chunk {
  samples: Float32Array;
  rms: number;
  speech: boolean;
  /** Length of the pause ending at this chunk, counting chunks dropped from it. */
  quietFor: number;
}

export interface EmittedSegment {
  chunks: Float32Array[];
  /** True when this segment begins with overlapping audio carried from a forced cut. */
  overlapped: boolean;
}

/** How long the audio engine may take to start once the microphone is granted. iOS can leave
 * `AudioContext.resume()` pending forever. */
const START_TIMEOUT_MS = 6000;

/** Captures microphone audio as 16 kHz mono 16-bit PCM WAV. Normal utterances up to ~18–28 s stay
 * whole for maximum ASR context; longer dictations split cleanly on natural pauses (~0.85 s) or
 * carry 600 ms of overlap when forced to cut nonstop speech. */
export async function startRecording(
  signal: AbortSignal,
  onLevel: (level: number) => void,
  onSegment: (segment: AudioSegment) => void,
): Promise<RecordingSession> {
  if (!navigator.mediaDevices?.getUserMedia) {
    throw new Error("Microphone recording is not available in this browser.");
  }
  const stream = await navigator.mediaDevices.getUserMedia({
    audio: {
      channelCount: 1,
      echoCancellation: true,
      noiseSuppression: true,
      autoGainControl: true,
    },
  });

  const AudioCtx = window.AudioContext ?? (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
  let ctx: AudioContext | undefined;
  const start = async () => {
    if (signal.aborted) throw new DOMException("Recording cancelled", "AbortError");
    ctx = new AudioCtx();
    if (ctx.state !== "running") await ctx.resume();
    return connectRecorder(stream, ctx, onLevel, onSegment);
  };
  let interrupt = () => undefined as void;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const interrupted = new Promise<never>((_, reject) => {
    interrupt = () => reject(new DOMException("Recording cancelled", "AbortError"));
    timer = setTimeout(() => reject(new DOMException("The microphone did not start", "TimeoutError")), START_TIMEOUT_MS);
  });
  signal.addEventListener("abort", interrupt, { once: true });
  try {
    return await Promise.race([start(), interrupted]);
  } catch (error) {
    for (const track of stream.getTracks()) track.stop();
    void ctx?.close().catch(() => undefined);
    throw error;
  } finally {
    clearTimeout(timer);
    signal.removeEventListener("abort", interrupt);
  }
}

interface Tap {
  node: AudioNode;
  /** Resolves true once every captured sample has been delivered, or false when the audio thread
   * did not hand over the last of them in time. */
  flush: () => Promise<boolean>;
  close: () => void;
}

const FLUSH_TIMEOUT_MS = 3000;

/** Delivers the microphone's samples. An AudioWorklet reads them on the audio thread; the page's own
 * thread is busy while an agent streams its reply, and ScriptProcessorNode, which runs there,
 * then repeats some blocks and drops others. Pages that cannot load the worklet fall back to it. */
async function audioTap(ctx: AudioContext, receive: (samples: Float32Array) => void): Promise<Tap> {
  const worklet = await workletNode(ctx);
  if (worklet) {
    let flushed = () => undefined as void;
    worklet.port.onmessage = (event: MessageEvent<Float32Array | "flushed">) => {
      if (event.data === "flushed") flushed();
      else receive(event.data);
    };
    return {
      node: worklet,
      flush: () =>
        new Promise<boolean>((resolve) => {
          const timer = setTimeout(() => resolve(false), FLUSH_TIMEOUT_MS);
          flushed = () => {
            clearTimeout(timer);
            resolve(true);
          };
          worklet.port.postMessage("flush");
        }),
      close: () => {
        worklet.port.onmessage = null;
        worklet.port.close();
      },
    };
  }
  const processor = ctx.createScriptProcessor(4096, 1, 1);
  processor.onaudioprocess = (event) => receive(new Float32Array(event.inputBuffer.getChannelData(0)));
  return {
    node: processor,
    flush: async () => true,
    close: () => {
      processor.onaudioprocess = null;
    },
  };
}

async function workletNode(ctx: AudioContext): Promise<AudioWorkletNode | null> {
  if (!ctx.audioWorklet) return null;
  try {
    await ctx.audioWorklet.addModule("/recorder-worklet.js");
    return new AudioWorkletNode(ctx, "verre-recorder", { channelCount: 1, channelCountMode: "explicit" });
  } catch {
    return null;
  }
}

async function connectRecorder(
  stream: MediaStream,
  ctx: AudioContext,
  onLevel: (level: number) => void,
  onSegment: (segment: AudioSegment) => void,
): Promise<RecordingSession> {
  const source = ctx.createMediaStreamSource(stream);
  const silentGain = ctx.createGain();
  silentGain.gain.value = 0;
  const sampleRate = ctx.sampleRate || 48_000;
  const segmenter = new Segmenter(sampleRate);
  let closed = false;
  let captured = 0;

  const tap = await audioTap(ctx, (samples) => {
    if (closed) return;
    captured += samples.length;
    const segment = segmenter.push(samples);
    onLevel(Math.min(1, segmenter.lastRms * 4.5));
    if (segment) onSegment(encodeChunks(segment.chunks, sampleRate, segment.overlapped));
  });

  source.connect(tap.node);
  tap.node.connect(silentGain);
  silentGain.connect(ctx.destination);

  const cleanup = () => {
    if (closed) return;
    closed = true;
    tap.close();
    try {
      source.disconnect();
      tap.node.disconnect();
      silentGain.disconnect();
    } catch {
      // Ignore already disconnected nodes.
    }
    for (const track of stream.getTracks()) track.stop();
    void ctx.close().catch(() => undefined);
  };

  return {
    cancel: cleanup,
    stop: async () => {
      let complete;
      try {
        complete = closed || (await tap.flush());
      } finally {
        cleanup();
      }
      const rest = segmenter.finish();
      return {
        ...(rest
          ? encodeChunks(rest.chunks, sampleRate, rest.overlapped)
          : { base64: "", durationMs: 0, overlapped: false }),
        capturedMs: Math.round((captured / sampleRate) * 1000),
        heardSpeech: segmenter.heardAnySpeech,
        complete,
      };
    },
  };
}

/** Splits a microphone stream into low-latency phrases. Once a phrase reaches ~7.5 seconds, a
 * natural pause dispatches it immediately for background transcription; nonstop speech hits a
 * 20-second ceiling and carries ~600 ms of overlap when forced to cut mid-speech. */
export class Segmenter {
  lastRms = 0;
  private pending: Chunk[] = [];
  private pendingSamples = 0;
  private silentRun = 0;
  private quietFor = 0;
  private silenceSamples = 0;
  private speaking = false;
  private heardSpeech = false;
  private everHeardSpeech = false;
  private noiseFloor = 0.008;
  private fallback: Float32Array[] = [];
  private fallbackSamples = 0;
  private nextOverlapped = false;
  private readonly sampleRate: number;

  constructor(sampleRate: number) {
    this.sampleRate = sampleRate;
  }

  get heardAnySpeech() {
    return this.everHeardSpeech;
  }

  push(samples: Float32Array): EmittedSegment | undefined {
    let sum = 0;
    for (let index = 0; index < samples.length; index += 1) sum += samples[index]! * samples[index]!;
    const rms = Math.sqrt(sum / Math.max(1, samples.length));
    this.lastRms = rms;

    const onsetThreshold = Math.max(0.015, this.noiseFloor * 2.5);
    const continueThreshold = Math.max(0.01, this.noiseFloor * 1.7);
    const speech = rms > (this.speaking ? continueThreshold : onsetThreshold);
    if (speech) {
      this.speaking = true;
      this.silenceSamples = 0;
    } else if (this.speaking) {
      this.silenceSamples += samples.length;
      if (this.ms(this.silenceSamples) >= TRAILING_SILENCE_MS) this.speaking = false;
    } else {
      this.noiseFloor = Math.min(0.035, Math.max(0.004, this.noiseFloor * 0.96 + rms * 0.04));
    }

    if (!this.everHeardSpeech) {
      this.fallback.push(samples);
      this.fallbackSamples += samples.length;
      while (this.ms(this.fallbackSamples) > MAX_SEGMENT_MS && this.fallback.length > 1) {
        this.fallbackSamples -= this.fallback.shift()!.length;
      }
    }
    if (speech) {
      this.heardSpeech = true;
      this.everHeardSpeech = true;
      this.fallback = [];
      this.fallbackSamples = 0;
    }

    this.quietFor = speech ? 0 : this.quietFor + 1;
    this.pending.push({ samples, rms, speech, quietFor: this.quietFor });
    this.pendingSamples += samples.length;
    this.silentRun = speech ? 0 : this.silentRun + 1;
    const pauseLimit = this.heardSpeech
      ? Math.max(PREROLL_CHUNKS + TAIL_KEEP_CHUNKS, Math.ceil((this.sampleRate * MAX_PAUSE_MS) / 1000 / samples.length))
      : PREROLL_CHUNKS;
    if (this.silentRun > pauseLimit) {
      const keepHead = pauseLimit - PREROLL_CHUNKS;
      const [dropped] = this.pending.splice(this.pending.length - this.silentRun + keepHead, 1);
      this.pendingSamples -= dropped!.samples.length;
      this.silentRun -= 1;
    }

    // Active natural-pause cut once a phrase has enough context (~7.5 s).
    if (
      this.heardSpeech &&
      !speech &&
      this.ms(this.pendingSamples) >= PREFERRED_SEGMENT_MS &&
      this.ms(this.quietFor * samples.length) >= NATURAL_PAUSE_MS &&
      this.silentRun >= TAIL_KEEP_CHUNKS
    ) {
      const cut = Math.max(1, this.pending.length - Math.min(PREROLL_CHUNKS, Math.floor(this.silentRun / 2)));
      const segment = this.pending.slice(0, cut);
      const overlapped = this.nextOverlapped;
      this.nextOverlapped = false;
      this.reset(this.pending.slice(cut));
      return segment.some((chunk) => chunk.speech)
        ? { chunks: segment.map((chunk) => chunk.samples), overlapped }
        : undefined;
    }

    if (this.ms(this.pendingSamples) < MAX_SEGMENT_MS) return undefined;
    const { index: cut, forced } = this.cutIndex();
    const segment = this.pending.slice(0, cut);
    const overlapped = this.nextOverlapped;
    let restStart = cut;
    if (forced) {
      // Carry ~600 ms of overlap into the next segment so mid-speech cuts do not split a word.
      let overlapSamples = 0;
      while (restStart > 0 && this.ms(overlapSamples) < OVERLAP_MS) {
        restStart -= 1;
        overlapSamples += this.pending[restStart]!.samples.length;
      }
      this.nextOverlapped = restStart < cut;
    } else {
      this.nextOverlapped = false;
    }
    this.reset(this.pending.slice(restStart));
    return segment.some((chunk) => chunk.speech)
      ? { chunks: segment.map((chunk) => chunk.samples), overlapped }
      : undefined;
  }

  /** Returns what is left to transcribe when recording stops. */
  finish(): EmittedSegment | undefined {
    const overlapped = this.nextOverlapped;
    this.nextOverlapped = false;
    if (!this.everHeardSpeech) {
      return this.ms(this.fallbackSamples) >= 250 ? { chunks: this.fallback, overlapped: false } : undefined;
    }
    if (!this.heardSpeech) return undefined;
    const trailing = Math.max(0, this.silentRun - TAIL_KEEP_CHUNKS);
    const slice = this.pending.slice(0, this.pending.length - trailing);
    if (slice.length === 0) return undefined;
    return { chunks: slice.map((chunk) => chunk.samples), overlapped };
  }

  /** Cuts in the middle of the last long pause after some speech. Without one it takes the longest
   * pause near the end (the later one on ties), and without any pause the quietest chunk there. */
  private cutIndex(): { index: number; forced: boolean } {
    let lastLong = -1;
    let spoke = false;
    for (let index = 0, run = 0; index < this.pending.length; index += 1) {
      const chunk = this.pending[index]!;
      spoke ||= chunk.speech;
      run = chunk.speech ? 0 : run + 1;
      if (spoke && run > 0 && this.ms(chunk.quietFor * chunk.samples.length) >= LONG_PAUSE_MS) {
        lastLong = index - Math.floor(run / 2);
      }
    }
    if (lastLong > 0) return { index: lastLong, forced: false };

    let windowStart = this.pending.length;
    for (let samples = 0; windowStart > 1 && this.ms(samples) < CUT_WINDOW_MS; ) {
      windowStart -= 1;
      samples += this.pending[windowStart]!.samples.length;
    }
    let best = -1;
    let bestQuiet = 0;
    let quietest = windowStart;
    for (let index = windowStart, run = 0; index < this.pending.length; index += 1) {
      const chunk = this.pending[index]!;
      if (chunk.rms <= this.pending[quietest]!.rms) quietest = index;
      run = chunk.speech ? 0 : run + 1;
      if (run > 0 && chunk.quietFor >= bestQuiet) {
        bestQuiet = chunk.quietFor;
        best = index - Math.floor(run / 2);
      }
    }
    if (best >= 0 && this.ms(bestQuiet * this.pending[windowStart]!.samples.length) >= 200) {
      return { index: best, forced: false };
    }
    return { index: Math.min(this.pending.length - 1, quietest + 1), forced: true };
  }

  private reset(rest: Chunk[]) {
    this.pending = rest;
    this.pendingSamples = rest.reduce((sum, chunk) => sum + chunk.samples.length, 0);
    this.heardSpeech = rest.some((chunk) => chunk.speech);
    let run = 0;
    while (run < rest.length && !rest[rest.length - 1 - run]!.speech) run += 1;
    this.silentRun = run;
  }

  private ms(samples: number): number {
    return (samples / this.sampleRate) * 1000;
  }
}

const CJK_CHAR = /[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7af]/;
const EDGE_PUNCT = /^[\s,，.。、;；:：!！?？…~～-]+|[\s,，.。、;；:：!！?？…~～-]+$/g;

/** Joins two transcribed segments cleanly. When `overlapped` is true (a forced mid-speech cut
 * carried ~600 ms of audio into the next segment), removes duplicated suffix/prefix text across
 * the boundary without altering non-overlapping speech. */
export function stitchTranscript(existing: string, incoming: string, overlapped: boolean): string {
  const left = existing.trimEnd();
  let right = incoming.trimStart();
  if (!left) return right;
  if (!right) return left;

  if (overlapped) {
    right = trimOverlapPrefix(left, right);
    if (!right) return left;
  }

  const last = left[left.length - 1]!;
  const first = right[0]!;
  const needSpace =
    (/[A-Za-z0-9.,!?;:]$/.test(last) && /^[A-Za-z0-9]/.test(first)) ||
    (CJK_CHAR.test(last) && /^[A-Za-z0-9]/.test(first)) ||
    (/[A-Za-z0-9]$/.test(last) && CJK_CHAR.test(first));
  return `${left}${needSpace ? " " : ""}${right}`;
}

function trimOverlapPrefix(left: string, right: string): string {
  // Build normalized (lowercased, punctuation-stripped) suffix of left and prefix of right while
  // mapping normalized indices back to original offsets in `right`.
  const leftTail = left.slice(-40);
  const leftNorm = leftTail.replace(EDGE_PUNCT, "").replace(/\s+/g, " ").toLowerCase();
  if (leftNorm.length < 2) return right;

  const rightMap: number[] = [];
  let rightNorm = "";
  let inSpace = false;
  for (let i = 0; i < right.length && rightNorm.length < 40; i += 1) {
    const ch = right[i]!;
    if (/\s/.test(ch)) {
      if (rightNorm.length > 0 && !inSpace) {
        rightNorm += " ";
        rightMap.push(i);
        inSpace = true;
      }
      continue;
    }
    if (rightNorm.length === 0 && /[,，.。、;；:：!！?？…~～-]/.test(ch)) {
      continue;
    }
    inSpace = false;
    rightNorm += ch.toLowerCase();
    rightMap.push(i);
  }
  const maxLen = Math.min(28, leftNorm.length, rightNorm.length);
  for (let len = maxLen; len >= 2; len -= 1) {
    const candidate = rightNorm.slice(0, len);
    if (!leftNorm.endsWith(candidate)) continue;
    // For pure ASCII overlaps, require at least 3 chars and a word boundary so single letters do
    // not get clipped.
    const isAscii = /^[\x00-\x7f]+$/.test(candidate);
    if (isAscii) {
      if (candidate.trim().length < 3) continue;
      const nextNorm = rightNorm[len];
      if (nextNorm && /[a-z0-9]/.test(nextNorm)) continue;
      const prevIdx = leftNorm.length - len - 1;
      if (prevIdx >= 0 && /[a-z0-9]/.test(leftNorm[prevIdx]!)) continue;
    }
    const lastMatchedIndex = rightMap[len - 1]!;
    const tail = right.slice(lastMatchedIndex + 1);
    const leftEndsWithPunct = /[.。!！?？;；:：,，、…~～-]$/.test(left);
    return leftEndsWithPunct ? tail.replace(/^[\s.。!！?？;；:：,，、…~～-]+/, "") : tail.replace(/^\s+/, "");
  }
  return right;
}

const SCRATCH_DIR_NAME = /^\d{4}-\d{2}-\d{2}-.*-[0-9a-f]{6}$/i;

/** Derives short, already-visible local context terms (project folder name and active agent name)
 * to bias local voice recognition without reading repository contents or conversation history. */
export function extractContextTerms(cwd?: string | null, agentName?: string | null): string[] {
  const out: string[] = [];
  const push = (value?: string | null) => {
    const trimmed = value?.trim();
    if (!trimmed || trimmed.length > 48 || /[/\\,=\r\n]/.test(trimmed)) return;
    if (!out.some((seen) => seen.toLowerCase() === trimmed.toLowerCase())) out.push(trimmed);
  };
  if (cwd) {
    const normalized = cwd.replace(/[\\/]+$/, "");
    const base = normalized.split(/[\\/]/).pop();
    if (base && !SCRATCH_DIR_NAME.test(base) && base !== "scratch" && base !== ".verre") {
      push(base);
    }
  }
  push(agentName);
  return out;
}

function encodeChunks(chunks: Float32Array[], sampleRate: number, overlapped: boolean): AudioSegment {
  const total = chunks.reduce((sum, chunk) => sum + chunk.length, 0);
  const merged = new Float32Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    merged.set(chunk, offset);
    offset += chunk.length;
  }
  const wav = encodeWav(downsample(merged, sampleRate, TARGET_SAMPLE_RATE), TARGET_SAMPLE_RATE);
  return {
    base64: bytesToBase64(wav),
    durationMs: Math.round((total / Math.max(1, sampleRate)) * 1000),
    overlapped,
  };
}

/** Anti-aliased Hann-windowed sinc low-pass FIR decimator for clean 16 kHz speech resampling.
 * Unlike boxcar averaging, this attenuates above-Nyquist energy (>7.2 kHz) so sibilants and
 * fricatives ("Rust", "只读") are not degraded by aliasing distortion. Uses a precomputed
 * polyphase table so a 25-second 48 kHz or 44.1 kHz clip resamples in a few milliseconds. */
export function downsample(samples: Float32Array, fromRate: number, toRate: number): Float32Array {
  if (samples.length === 0 || fromRate <= toRate) return samples;
  const ratio = fromRate / toRate;
  const length = Math.max(1, Math.round(samples.length / ratio));
  const out = new Float32Array(length);
  // Cutoff slightly below Nyquist (0.45 * toRate) in input-rate normalized cycles/sample.
  const cutoff = 0.45 / ratio;
  const halfWidth = Math.max(8, Math.ceil(4 * ratio));
  const taps = halfWidth * 2 + 1;
  const phases = Math.abs(ratio - Math.round(ratio)) < 1e-6 ? 1 : 64;
  const twoPiFc = 2 * Math.PI * cutoff;
  const piOverHw = Math.PI / halfWidth;

  const kernels = new Float32Array(phases * taps);
  for (let p = 0; p < phases; p += 1) {
    const frac = p / phases;
    const base = p * taps;
    let wSum = 0;
    for (let k = -halfWidth; k <= halfWidth; k += 1) {
      const dx = k - frac;
      if (Math.abs(dx) >= halfWidth) continue;
      const sinc = Math.abs(dx) < 1e-6 ? 2 * cutoff : Math.sin(twoPiFc * dx) / (Math.PI * dx);
      const hann = 0.5 * (1 + Math.cos(piOverHw * dx));
      const w = sinc * hann;
      kernels[base + k + halfWidth] = w;
      wSum += w;
    }
    if (wSum > 0) {
      for (let k = 0; k < taps; k += 1) kernels[base + k] = kernels[base + k]! / wSum;
    }
  }

  const last = samples.length - 1;
  for (let index = 0; index < length; index += 1) {
    const center = index * ratio;
    const centerInt = Math.floor(center);
    const phase = phases === 1 ? 0 : Math.min(phases - 1, Math.floor((center - centerInt) * phases));
    const base = phase * taps;
    const start = centerInt - halfWidth;
    if (start >= 0 && start + taps <= samples.length) {
      let sum = 0;
      for (let k = 0; k < taps; k += 1) sum += samples[start + k]! * kernels[base + k]!;
      out[index] = sum;
    } else {
      let sum = 0;
      let wSum = 0;
      for (let k = 0; k < taps; k += 1) {
        const pos = start + k;
        if (pos < 0 || pos > last) continue;
        const w = kernels[base + k]!;
        sum += samples[pos]! * w;
        wSum += w;
      }
      out[index] = wSum > 0 ? sum / wSum : 0;
    }
  }
  return out;
}

function encodeWav(samples: Float32Array, sampleRate: number): Uint8Array {
  const dataLength = samples.length * 2;
  const buffer = new ArrayBuffer(44 + dataLength);
  const view = new DataView(buffer);
  writeAscii(view, 0, "RIFF");
  view.setUint32(4, 36 + dataLength, true);
  writeAscii(view, 8, "WAVE");
  writeAscii(view, 12, "fmt ");
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, 1, true);
  view.setUint32(24, sampleRate, true);
  view.setUint32(28, sampleRate * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  writeAscii(view, 36, "data");
  view.setUint32(40, dataLength, true);
  let offset = 44;
  for (let index = 0; index < samples.length; index += 1) {
    const clamped = Math.max(-1, Math.min(1, samples[index]!));
    view.setInt16(offset, clamped < 0 ? clamped * 0x8000 : clamped * 0x7fff, true);
    offset += 2;
  }
  return new Uint8Array(buffer);
}

function writeAscii(view: DataView, offset: number, text: string) {
  for (let index = 0; index < text.length; index += 1) view.setUint8(offset + index, text.charCodeAt(index));
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  const step = 0x8000;
  for (let offset = 0; offset < bytes.length; offset += step) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + step));
  }
  return btoa(binary);
}
