const TARGET_SAMPLE_RATE = 16_000;
const PREROLL_CHUNKS = 3;
const TAIL_KEEP_CHUNKS = 2;
const TRAILING_SILENCE_MS = 650;
const MAX_PAUSE_MS = 1_000;
const LONG_PAUSE_MS = 1_200;
const MAX_SEGMENT_MS = 25_000;
const CUT_WINDOW_MS = 10_000;

export interface AudioSegment {
  base64: string;
  durationMs: number;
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

/** Captures microphone audio as 16 kHz mono 16-bit PCM WAV. An utterance of up to 25 seconds stays
 * whole, because the models transcribe a full sentence more accurately than its fragments; longer
 * recordings are cut at a pause when they reach that limit. */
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
  const release = () => {
    for (const track of stream.getTracks()) track.stop();
    void ctx?.close().catch(() => undefined);
  };
  signal.addEventListener("abort", release, { once: true });
  try {
    if (signal.aborted) throw new DOMException("Recording cancelled", "AbortError");
    ctx = new AudioCtx();
    if (ctx.state === "suspended") await ctx.resume();
    if (signal.aborted) throw new DOMException("Recording cancelled", "AbortError");
    return await connectRecorder(stream, ctx, onLevel, onSegment);
  } catch (error) {
    release();
    throw error;
  } finally {
    signal.removeEventListener("abort", release);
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
    if (segment) onSegment(encodeChunks(segment, sampleRate));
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
        ...(rest ? encodeChunks(rest, sampleRate) : { base64: "", durationMs: 0 }),
        capturedMs: Math.round((captured / sampleRate) * 1000),
        heardSpeech: segmenter.heardAnySpeech,
        complete,
      };
    },
  };
}
/** Splits a microphone stream into utterances. Leading silence and long pauses are shortened so they
 * do not use up the length limit; the rest of the audio is kept unchanged. */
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
  private readonly sampleRate: number;

  constructor(sampleRate: number) {
    this.sampleRate = sampleRate;
  }

  get heardAnySpeech() {
    return this.everHeardSpeech;
  }

  push(samples: Float32Array): Float32Array[] | undefined {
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
      ? Math.max(PREROLL_CHUNKS + TAIL_KEEP_CHUNKS, Math.ceil(this.sampleRate * MAX_PAUSE_MS / 1000 / samples.length))
      : PREROLL_CHUNKS;
    if (this.silentRun > pauseLimit) {
      const keepHead = pauseLimit - PREROLL_CHUNKS;
      const [dropped] = this.pending.splice(this.pending.length - this.silentRun + keepHead, 1);
      this.pendingSamples -= dropped!.samples.length;
      this.silentRun -= 1;
    }

    if (this.ms(this.pendingSamples) < MAX_SEGMENT_MS) return undefined;
    const cut = this.cutIndex();
    const segment = this.pending.slice(0, cut);
    this.reset(this.pending.slice(cut));
    return segment.some((chunk) => chunk.speech) ? segment.map((chunk) => chunk.samples) : undefined;
  }

  /** Returns what is left to transcribe when recording stops. */
  finish(): Float32Array[] | undefined {
    if (!this.everHeardSpeech) {
      return this.ms(this.fallbackSamples) >= 250 ? this.fallback : undefined;
    }
    if (!this.heardSpeech) return undefined;
    const trailing = Math.max(0, this.silentRun - TAIL_KEEP_CHUNKS);
    return this.pending.slice(0, this.pending.length - trailing).map((chunk) => chunk.samples);
  }

  /** Cuts in the middle of the last long pause after some speech. Without one it takes the longest
   * pause near the end (the later one on ties), and without any pause the quietest chunk there. */
  private cutIndex(): number {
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
    if (lastLong > 0) return lastLong;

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
    return best >= 0 ? best : quietest + 1;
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

function encodeChunks(chunks: Float32Array[], sampleRate: number): AudioSegment {
  const total = chunks.reduce((sum, chunk) => sum + chunk.length, 0);
  const merged = new Float32Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    merged.set(chunk, offset);
    offset += chunk.length;
  }
  const wav = encodeWav(downsample(merged, sampleRate, TARGET_SAMPLE_RATE), TARGET_SAMPLE_RATE);
  return { base64: bytesToBase64(wav), durationMs: Math.round((total / Math.max(1, sampleRate)) * 1000) };
}

function downsample(samples: Float32Array, fromRate: number, toRate: number): Float32Array {
  if (samples.length === 0 || fromRate <= toRate) return samples;
  const ratio = fromRate / toRate;
  const length = Math.max(1, Math.round(samples.length / ratio));
  const out = new Float32Array(length);
  for (let index = 0; index < length; index += 1) {
    const start = Math.floor(index * ratio);
    const end = Math.min(samples.length, Math.floor((index + 1) * ratio));
    let sum = 0;
    let count = 0;
    for (let pos = start; pos < end; pos += 1) {
      sum += samples[pos]!;
      count += 1;
    }
    out[index] = count > 0 ? sum / count : 0;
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
