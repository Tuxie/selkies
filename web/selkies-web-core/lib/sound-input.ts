/**
 * The two sound inputs of a page over the socket: the microphone, one channel
 * with the browser's voice processing, and the stereo input, for music, a
 * mixer, or a good microphone, without it and for a source of the session's own.
 *
 * The capture worklet hands its samples, at 48 kHz, to a worker, which gathers
 * them into packets, codes them, and hands them to the socket's worker, so the
 * page's thread has no part in it. The microphone is Opus behind the opcode
 * `0x02`, and stops while the device gives nothing but silence. The stereo
 * input is coded as the session's sound is (Opus, or plain samples), and each
 * message is the opcode `0x0A` and what `crates/pcmflux/src/stereo/packet.rs`
 * reads. The session holds it back at the least what a packet says: at first
 * the whole Target Buffer, and little by little less, down to half of it.
 * @module
 */

import { INPUT_DISABLED, INPUT_RATE, inputConstraints, voiceBitrate } from './audio-inputs.ts';
import { errorName } from './narrow.ts';
import opusModuleSource from './opus-module.ts?raw';

/** How the sound is packed. */
export interface SoundFormat {
  codec: 'opus' | 'pcm';
  /** Bits per second, for Opus. */
  bitrate: number;
  /** The frames of a packet. */
  frames: number;
  /** The frames the session holds the stereo input back at the least once the capture has settled. */
  least: number;
}

/**
 * The microphone's format: packets of 10 ms, under which a voice loses more to
 * the coding than it gains in time.
 * @param audioBitrate The bitrate of the session's sound.
 * @returns The format.
 */
export const voiceFormat = (audioBitrate: number): SoundFormat => ({ codec: 'opus', bitrate: voiceBitrate(audioBitrate), frames: INPUT_RATE / 100, least: 0 });

/** The longest packet of the stereo input the session takes, in milliseconds. */
const STEREO_PACKET_MAX_MS = 40;

/**
 * The stereo input's format for the settings in force.
 * @param settings.codec The session's audio codec.
 * @param settings.bitrate Its bitrate.
 * @param settings.packetMs The duration of its packets, in milliseconds.
 * @param settings.targetMs The Target Buffer, in milliseconds.
 * @returns The format.
 */
export function stereoFormat(settings: { codec: string; bitrate: number; packetMs: number; targetMs: number }): SoundFormat {
  const frames = (ms: number): number => Math.round(ms * INPUT_RATE / 1000);
  return {
    codec: settings.codec === 'pcm' ? 'pcm' : 'opus',
    bitrate: settings.bitrate,
    frames: frames(Math.min(settings.packetMs, STEREO_PACKET_MAX_MS)),
    least: frames(settings.targetMs / 2),
  };
}

/**
 * Source of the capture worklet: the channels, interleaved, down the line it is
 * handed. A context left at the engine's own rate is brought to 48 kHz by a
 * windowed sinc, whose taps are worked out for each place an output can have
 * between two inputs.
 */
export const soundWorkletCode = `
const RATE = ${INPUT_RATE};
class SoundCapture extends AudioWorkletProcessor {
  constructor({ processorOptions: { channels } }) {
    super();
    this.channels = channels;
    if (sampleRate !== RATE) this.prepare();
    this.port.onmessage = ({ data }) => {
      if (data.type === 'end') this.ended = true;
      if (data.type === 'line') this.line = data.line;
    };
  }
  prepare() {
    let shared = RATE;
    for (let rest = sampleRate; rest;) [shared, rest] = [rest, shared % rest];
    this.up = RATE / shared;
    this.down = sampleRate / shared;
    this.at = 0;
    const n = 32 * Math.max(1, Math.ceil(sampleRate / RATE)), cut = 0.92 * Math.min(1, RATE / sampleRate);
    this.taps = Array.from({ length: this.up }, (_, place) => {
      const taps = Float32Array.from({ length: n }, (_, k) => {
        const x = k - (n / 2 - 1) - place / this.up;
        const sinc = x === 0 ? cut : Math.sin(Math.PI * cut * x) / (Math.PI * x);
        return sinc * (0.5 + 0.5 * Math.cos(2 * Math.PI * x / n));
      });
      const sum = taps.reduce((a, b) => a + b, 0);
      return taps.map((tap) => tap / sum);
    });
    this.history = Array.from({ length: this.channels }, () => new Float32Array(n));
  }
  resample(input) {
    const out = [];
    for (let i = 0; i < input[0].length; i++) {
      this.history.forEach((past, c) => { past.copyWithin(0, 1); past[past.length - 1] = (input[c] || input[0])[i]; });
      for (; this.at < this.up; this.at += this.down) {
        const taps = this.taps[this.at];
        for (const past of this.history) {
          let sum = 0;
          for (let k = 0; k < taps.length; k++) sum += past[k] * taps[k];
          out.push(sum);
        }
      }
      this.at -= this.up;
    }
    return Float32Array.from(out);
  }
  process([input]) {
    if (this.ended) return false;
    if (!this.line || input.length === 0) return true;
    const samples = this.taps ? this.resample(input) : new Float32Array(this.channels * input[0].length);
    if (!this.taps) {
      for (let c = 0; c < this.channels; c++) {
        const side = input[c] || input[0];
        for (let i = 0; i < side.length; i++) samples[this.channels * i + c] = side[i];
      }
    }
    this.line.postMessage(samples, [samples.buffer]);
    return true;
  }
}
registerProcessor('sound-capture', SoundCapture);
`;

/** Source of the worker that packs and codes. */
export const soundWorkerCode = `
${opusModuleSource.replace(/^export /gm, '')}
const RATE = ${INPUT_RATE}, HEADER_BYTES = 11, MAX_HELD_FRAMES = 4096, GIVEN_UP_PER_SECOND = 24;
// How long the microphone goes on in silence, as a muted device gives, and what counts as it.
const SILENT_FRAMES = 1.6 * RATE, SILENCE = 1 / 32768;
let stereo = false, channels = 1, format = null, opusUrl = '', wire = null, first = true, began = 0, position = 0;
let gathered = new Float32Array(0), fill = 0, encoder = null, starting = 0, silent = 0;

const voiceMessage = (bytes) => {
  const out = new Uint8Array(1 + bytes.byteLength);
  out[0] = 0x02;
  out.set(bytes, 1);
  return out;
};

const stereoMessage = (kind, bytes, at) => {
  const seconds = (performance.now() - began) / 1000;
  const settling = Math.max(0, format.least - seconds * GIVEN_UP_PER_SECOND);
  const held = Math.min(MAX_HELD_FRAMES, Math.round(format.least + settling));
  const out = new Uint8Array(HEADER_BYTES + bytes.byteLength);
  const header = new DataView(out.buffer);
  header.setUint8(0, 0x0A);
  header.setUint8(1, kind);
  header.setUint8(2, first ? 1 : 0);
  header.setUint32(3, held, true);
  header.setUint32(7, at >>> 0, true);
  out.set(bytes, HEADER_BYTES);
  first = false;
  return out;
};

const message = (kind, bytes, at) => {
  if (!wire) return;
  const { buffer } = stereo ? stereoMessage(kind, bytes, at) : voiceMessage(bytes);
  wire.postMessage(buffer, [buffer]);
};

const browserEncoder = async ({ bitrate, frames }) => {
  const base = { codec: 'opus', sampleRate: RATE, numberOfChannels: channels, bitrate };
  const frameDuration = frames * 1000000 / RATE;
  // The microphone's packets have no place to keep, so any duration does for them.
  const ways = [{ opus: { application: 'lowdelay', frameDuration } }, { opus: { frameDuration } }, ...(stereo ? [] : [{}])];
  let config = null;
  for (const way of ways) {
    const supported = await AudioEncoder.isConfigSupported({ ...base, ...way }).catch(() => null);
    if (supported && supported.supported) { config = { ...base, ...way }; break; }
  }
  if (!config) throw new Error('the browser codes no such Opus');
  const places = [];
  const own = new AudioEncoder({
    output: (chunk) => {
      const bytes = new Uint8Array(chunk.byteLength);
      chunk.copyTo(bytes);
      if (!stereo) message(1, bytes, 0);
      else if (places.length) message(1, bytes, places.shift());
    },
    error: (err) => self.postMessage({ type: 'error', message: String(err && err.message) }),
  });
  own.configure(config);
  return {
    encode: (samples, at) => {
      if (own.state !== 'configured') return;
      const data = new AudioData({ format: 'f32', sampleRate: RATE, numberOfFrames: samples.length / channels, numberOfChannels: channels,
        timestamp: Math.round(at * 1000000 / RATE), data: samples });
      if (stereo) places.push(at);
      own.encode(data);
      data.close();
    },
    close: () => { places.length = 0; if (own.state !== 'closed') own.close(); },
  };
};

const wasmEncoder = async ({ bitrate, frames }) => {
  const opus = await loadOpus(opusUrl, () => true);
  const own = await opus.createEncoder({ sampleRate: RATE, channels, frameSize: frames, application: opus.Application.RestrictedLowDelay, bitrate });
  self.postMessage({ type: 'wasm' });
  return {
    encode: (samples, at) => message(1, own.encode(Int16Array.from(samples, (x) => Math.max(-1, Math.min(1, x)) * 32767)), at),
    close: () => own.free(),
  };
};

const apply = async (wanted) => {
  const mine = ++starting;
  const same = format && format.codec === wanted.codec && format.bitrate === wanted.bitrate && format.frames === wanted.frames;
  if (same) { format = wanted; return; }
  let made = null;
  if (wanted.codec === 'opus') {
    try { made = await (typeof AudioEncoder === 'undefined' ? wasmEncoder(wanted) : browserEncoder(wanted)); } catch (err) {
      if (mine === starting) self.postMessage({ type: 'error', message: String(err && err.message) });
      return;
    }
  }
  if (mine !== starting) { if (made) made.close(); return; }
  if (encoder) encoder.close();
  encoder = made;
  format = wanted;
  gathered = new Float32Array(channels * format.frames);
  position += fill / channels;
  fill = 0;
};

const take = (samples) => {
  if (!format) return;
  silent = samples.every((x) => Math.abs(x) < SILENCE) ? silent + samples.length / channels : 0;
  if (!stereo && silent > SILENT_FRAMES) return;
  for (let i = 0; i < samples.length;) {
    const n = Math.min(gathered.length - fill, samples.length - i);
    gathered.set(samples.subarray(i, i + n), fill);
    fill += n;
    i += n;
    if (fill < gathered.length) continue;
    if (encoder) encoder.encode(gathered, position);
    else message(0, new Uint8Array(gathered.buffer), position);
    position += format.frames;
    fill = 0;
  }
};

self.onmessage = ({ data }) => {
  if (data.type === 'init') { stereo = data.stereo; channels = stereo ? 2 : 1; opusUrl = data.opusUrl; }
  if (data.type === 'samples') { data.line.onmessage = (e) => take(e.data); }
  if (data.type === 'wire') { wire = data.line; first = true; began = performance.now(); }
  if (data.type === 'format') void apply(data.format);
};
`;

/** The core's side of an input. */
export interface SoundInputIO {
  /** The device picked, {@link INPUT_DISABLED} for none, or 'default'. */
  device: () => string;
  /** Whether that device is insisted on: another in its place would be heard in a recording. Otherwise the default one takes the place of one that is gone. */
  insisted: () => boolean;
  /** Whether the page may have the input. */
  offered: () => boolean;
  /** How the sound is to be packed now. */
  format: () => SoundFormat;
  /** Hands the socket the line the messages come down; false while there is no socket. */
  connect: (line: MessagePort) => boolean;
  /** Makes the URL a worklet module is loaded from. */
  moduleURL: (code: string) => string;
  /** Where libopus in WebAssembly is, for a browser that codes no Opus itself. */
  opusUrl: () => string;
  /** Closes a context together with its worklet node. */
  closeContext: (context: AudioContext, node: AudioWorkletNode | null) => Promise<void>;
  /** Called with the device that was opened. */
  opened?: (track: MediaStreamTrack) => void;
  /** Called as the input is turned on, captures, or ends. */
  changed: () => void;
  /**
   * Called where there is no capture.
   * @param err Why.
   * @param asked Whether the user has just asked for one.
   */
  failed: (err: unknown, asked: boolean) => void;
}

/** One sound input of a page. */
export interface SoundInput {
  /** Whether it is on: capturing, or about to. */
  on: () => boolean;
  /** Whether it captures. */
  live: () => boolean;
  /**
   * Switches it. On, it captures the device picked, or nothing where that is none.
   * @param on Whether to.
   * @param [asked] Whether the user has just asked.
   */
  turn: (on: boolean, asked?: boolean) => void;
  /** Captures the device that is the user's pick by now, where it is on. */
  restart: () => void;
  /** Packs the sound as the settings have it by now. */
  retune: () => void;
}

/** One capture, and what there is of it so far. */
interface Hold {
  live: boolean;
  stream?: MediaStream;
  context?: AudioContext;
  node?: AudioWorkletNode;
  worker?: Worker;
}

/**
 * One sound input of a page.
 * @param kind Which.
 * @param io The core's side.
 * @returns The input, off.
 */
export function createSoundInput(kind: 'voice' | 'stereo', io: SoundInputIO): SoundInput {
  const stereo = kind === 'stereo';
  const name = stereo ? 'Stereo input' : 'Microphone';
  let hold: Hold | null = null;

  function release(): void {
    const old = hold;
    if (!old) return;
    hold = null;
    old.stream?.getTracks().forEach((track) => { track.stop(); });
    if (old.context) void io.closeContext(old.context, old.node ?? null).catch(() => { /* closed already */ });
    old.worker?.terminate();
    io.changed();
  }

  async function open(stillWanted: () => boolean): Promise<MediaStream> {
    const ask = (device: string): Promise<MediaStream> => navigator.mediaDevices.getUserMedia({ audio: inputConstraints(stereo, device) });
    try {
      return await ask(io.device());
    } catch (err) {
      // Not asked for as `ideal`: Chromium opens its default device over that.
      if (!stillWanted() || io.insisted() || errorName(err) !== 'OverconstrainedError') throw err;
      return ask('default');
    }
  }

  /** The stream in a context of 48 kHz, or of the engine's own rate where it resamples none into another (Firefox before 148). */
  async function sourceOf(mine: Hold, stream: MediaStream): Promise<MediaStreamAudioSourceNode> {
    const context = mine.context = new AudioContext({ sampleRate: INPUT_RATE });
    try {
      return context.createMediaStreamSource(stream);
    } catch (err) {
      if (errorName(err) !== 'NotSupportedError') throw err;
      const own = mine.context = new AudioContext();
      await context.close();
      console.info(`${name} captured at ${own.sampleRate} Hz and resampled, the engine refusing a context of ${INPUT_RATE} Hz.`);
      return own.createMediaStreamSource(stream);
    }
  }

  async function take(asked: boolean): Promise<void> {
    const mine: Hold = { live: false };
    hold = mine;
    const wanted = (): boolean => hold === mine;
    const giveUp = (err: unknown): void => {
      if (!wanted()) return;
      console.warn(`${name} is off:`, err);
      release();
      io.failed(err, asked);
    };
    try {
      io.changed();
      const stream = await open(wanted);
      if (!wanted()) {
        stream.getTracks().forEach((track) => { track.stop(); });
        return;
      }
      mine.stream = stream;
      const [track] = stream.getAudioTracks();
      track.addEventListener('ended', () => { if (wanted()) release(); });
      io.opened?.(track);
      const source = await sourceOf(mine, stream);
      const { context } = mine;
      if (!wanted() || !context) return;
      await context.audioWorklet.addModule(io.moduleURL(soundWorkletCode));
      if (!wanted()) return;
      const channels = stereo ? 2 : 1;
      const node = mine.node = new AudioWorkletNode(context, 'sound-capture', {
        numberOfOutputs: 0,
        channelCount: channels,
        channelCountMode: 'explicit',
        channelInterpretation: 'speakers',
        processorOptions: { channels },
      });
      const url = URL.createObjectURL(new Blob([soundWorkerCode], { type: 'application/javascript' }));
      const worker = mine.worker = new Worker(url);
      URL.revokeObjectURL(url);
      worker.onmessage = ({ data }: MessageEvent<{ type: string; message?: string }>): void => {
        if (data.type === 'wasm') console.log(`${name} encodes Opus on libopus in WASM, the engine having no AudioEncoder.`);
        else giveUp(new Error(data.message));
      };
      worker.onerror = (e: ErrorEvent): void => { giveUp(new Error(e.message)); };
      worker.postMessage({ type: 'init', stereo, opusUrl: io.opusUrl() });
      worker.postMessage({ type: 'format', format: io.format() });
      const samples = new MessageChannel();
      node.port.postMessage({ type: 'line', line: samples.port1 }, [samples.port1]);
      worker.postMessage({ type: 'samples', line: samples.port2 }, [samples.port2]);
      const wire = new MessageChannel();
      worker.postMessage({ type: 'wire', line: wire.port1 }, [wire.port1]);
      if (!io.connect(wire.port2)) throw new Error('there is no connection');
      source.connect(node);
      if (context.state !== 'running') await context.resume();
      if (!wanted()) return;
      mine.live = true;
      io.changed();
    } catch (err) {
      giveUp(err);
    }
  }

  function turn(on: boolean, asked = false): void {
    if (on && io.offered() && io.device() !== INPUT_DISABLED && typeof navigator.mediaDevices?.getUserMedia === 'function') {
      if (!hold) void take(asked);
      return;
    }
    release();
  }

  return {
    on: () => hold !== null,
    live: () => hold?.live === true,
    turn,
    restart: () => {
      if (!hold) return;
      release();
      turn(true, true);
    },
    retune: () => { hold?.worker?.postMessage({ type: 'format', format: io.format() }); },
  };
}
