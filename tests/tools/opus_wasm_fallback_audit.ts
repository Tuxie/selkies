/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The audio workers on an engine without WebCodecs audio, driven as plain logic.
 *
 * Both worker sources the WebSockets core starts run with no AudioDecoder,
 * AudioEncoder, AudioData or EncodedAudioChunk, their `opusUrl` pointing at a
 * stand-in for libopus-wasm that records what it is asked. It is pinned that
 * the decode worker opens the codec for the stream's layout, plays each
 * packet's PCM in order with the server's quiet mark behind a decode still in
 * flight, and puts a surround packet's channels where the mapping table says;
 * that the sound inputs' worker asks for what the WebCodecs path asks for, gathers
 * the worklet's render quanta into the format's packets, sends each of the
 * microphone as a 0x02 frame and each of the stereo input behind its header, and
 * goes quiet with a microphone that is silent;
 * and that both load a codec whose request failed again, under another address
 * each time and after a longer wait, until they have it or
 * have tried `OPUS_RETRIES` times, but never once per packet, and that a new
 * connection starts the decoder's tries over.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { voiceBitrate } from '../../web/selkies-web-core/lib/audio-inputs.ts';
import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { OPUS_RETRIES } from '../../web/selkies-web-core/lib/opus-module.ts';
import { CORE, SOUND_INPUT, post, readSource, startWorker, workerSource, type WorkerScope } from './core_source.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [opus-wasm-fallback] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

/** A stand-in for libopus-wasm: a decoder whose PCM is its packet's first byte
 *  plus a tenth per channel, and an encoder that keeps its frames. */
const STUB = `
export const Application = { Voip: 2048, Audio: 2049, RestrictedLowDelay: 2051 };
export const made = [];
export async function createDecoder(o) {
  const d = { o, decodeFloat(packet) {
    const out = new Float32Array(960 * o.channels);
    for (let f = 0; f < 960; f++) for (let c = 0; c < o.channels; c++) out[f * o.channels + c] = packet[0] + c / 10;
    return out;
  }, free() { d.freed = true; } };
  made.push(d);
  return d;
}
export async function createEncoder(o) {
  const e = { o, frameSize: o.frameSize, frames: [], encode(frame) {
    e.frames.push(Array.from(frame));
    return new Uint8Array([0xfc, e.frames.length]);
  }, free() { e.freed = true; } };
  made.push(e);
  return e;
}
`;
const dir = mkdtempSync(join(tmpdir(), 'selkies-opus-wasm-'));
writeFileSync(join(dir, 'stub.mjs'), STUB);
/** The stand-in's URL for one scenario: its own module, so what it records starts empty. */
const stubUrl = (scenario: string): string => `${pathToFileURL(join(dir, 'stub.mjs')).href}?${scenario}`;
/** A codec there is no file of until `arrive`, as a request that fails finds it, and
 *  how many codecs the module of its `retry`th further address has made since. */
function absent(name: string): { url: string; arrive: () => void; madeBy: (retry: number) => Promise<number> } {
  const file = join(dir, `${name}.mjs`);
  const url = pathToFileURL(file).href;
  return {
    url,
    arrive: () => { writeFileSync(file, STUB); },
    madeBy: async (retry) => (await stubOf(retry ? `${url}?retry=${retry}` : url)).made().length,
  };
}

/** The stand-in module's record of the codecs it made. */
interface Made {
  o: Record<string, unknown>;
  frames?: number[][];
  freed?: boolean;
}

/** Whether an entry of the stand-in's record is a codec it made. */
const isMade = (m: unknown): m is Made => typeof fields(m).o === 'object';

/** The stand-in's live record for one scenario: what it made so far, and a reset. */
async function stubOf(url: string): Promise<{ made: () => Made[]; clear: () => void }> {
  const record = fields(await import(url)).made;
  if (!Array.isArray(record)) throw new Error('the stand-in exports no record');
  const live: unknown[] = record;
  return { made: () => live.filter(isMade), clear: () => { live.length = 0; } };
}

/** Starts a worker source over a fresh scope and keeps what it posts. */
function start(source: string, filename: string): { scope: WorkerScope; posted: Record<string, unknown>[] } {
  const posted: Record<string, unknown>[] = [];
  const scope: WorkerScope = { postMessage: (m) => posted.push(fields(m)), onmessage: null, close() {} };
  startWorker(source, filename, scope);
  return { scope, posted };
}

/** Hands a worker a message on its own port. */
const message = post;

const near = (got: number[], want: number[]): boolean =>
  got.length === want.length && got.every((g, i) => Math.abs(g - want[i]) < 1e-4);
const tick = (): Promise<void> => new Promise((resolve) => { setTimeout(resolve, 20); });
const text = readSource(CORE);
const decoderSource = workerSource(text, 'audioDecoderWorkerCode');
const soundSource = workerSource(readSource(SOUND_INPUT), 'soundWorkerCode');
/** The microphone's format beside sound at the default bitrate. */
const VOICE = { codec: 'opus', bitrate: voiceBitrate(128000), frames: 480, least: 0 };
/** Waits until a worker has posted anything, 5 s at the most. */
async function answered(posted: unknown[]): Promise<void> {
  for (const until = Date.now() + 5000; !posted.length && Date.now() < until;) await new Promise((resolve) => { setImmediate(resolve); });
}
/** How many messages of a type a worker posted. */
const count = (posted: Record<string, unknown>[], type: string): number => posted.filter((m) => m.type === type).length;

// The decode worker over the stand-in: stereo, then 5.1.
{
  const url = stubUrl('decode');
  const stub = await stubOf(url);
  const { scope, posted } = start(decoderSource, 'audio-decoder-worker.js');
  const toWorklet: Record<string, unknown>[] = [];
  await message(scope, { type: 'init', data: { initialPipelineStatus: true, channels: 2, opusUrl: url } });
  const stereoInit = posted.slice();
  const stereoDecoders = stub.made().map((d) => d.o);
  message(scope, { type: 'pcmPort', port: { postMessage: (m: unknown) => toWorklet.push(fields(m)) } });
  const audioIn: { onmessage: ((event: { data: { buffer: ArrayBuffer } }) => void) | null } = { onmessage: null };
  message(scope, { type: 'audioIn', port: audioIn });
  const send = (bytes: number[]): void => {
    if (!audioIn.onmessage) throw new Error('the worker listens on no audio port');
    audioIn.onmessage({ data: { buffer: new Uint8Array(bytes).buffer } });
  };
  send([0x01, 0x00, 0x10, 1, 2]);
  send([0x01, 0x80]);
  send([0x01, 0x80, 0x20, 9]);
  await tick();
  const seq = toWorklet.map((m) => m.audioData instanceof ArrayBuffer
    ? [m.quiet ? 'ending' : 'audio', Array.from(new Float32Array(m.audioData).slice(0, 2)), new Float32Array(m.audioData).length]
    : [m.quiet ? 'mark' : 'other']);

  // 5.1: streams 4, coupled 2, mapping 0 4 1 2 3 5, each elementary packet a
  // one-frame packet whose TOC byte names its stream, all but the last
  // self-delimited.
  toWorklet.length = 0;
  stub.clear();
  const head = new Uint8Array(27);
  head.set([0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 1, 6]);
  head[18] = 1; head[19] = 4; head[20] = 2;
  head.set([0, 4, 1, 2, 3, 5], 21);
  await message(scope, { type: 'init', data: { initialPipelineStatus: true, channels: 6, description: head.buffer } });
  const surroundDecoders = stub.made().map((d) => d.o);
  send([0x01, 0x00, 0x10, 1, 7, 0x20, 1, 7, 0x30, 1, 7, 0x40, 7]);
  await tick();
  const audio = toWorklet.length ? toWorklet[0].audioData : undefined;
  const pcm = audio instanceof ArrayBuffer ? new Float32Array(audio) : new Float32Array(0);
  const surround = { length: pcm.length, first: Array.from(pcm.slice(0, 6)), last: Array.from(pcm.slice(-6)) };

  const initialized = stereoInit.filter((m) => m.type === 'decoderInitialized');
  check('the codec is loaded and said to be WASM',
        initialized.length === 1 && initialized[0].wasm === true && Object.keys(initialized[0]).length === 2, stereoInit);
  check('one stereo decoder at 48 kHz',
        JSON.stringify(stereoDecoders) === JSON.stringify([{ sampleRate: 48000, channels: 2 }]), stereoDecoders);
  const want: [string, number[]?, number?][] = [['audio', [16, 16.1], 1920], ['mark'], ['ending', [32, 32.1], 1920]];
  check('the sound, the mark that waited for its decode, then the frame that ends it, marked quiet',
        seq.length === 3 && seq.every((s, i) => s[0] === want[i][0])
        && seq.every((s, i) => s.length === 1
          || (Array.isArray(s[1]) && near(s[1], want[i][1] ?? []) && s[2] === want[i][2])), seq);
  check('5.1 opens a decoder per elementary stream, the coupled ones stereo',
        JSON.stringify(surroundDecoders) === JSON.stringify([2, 2, 1, 1].map((channels) => ({ sampleRate: 48000, channels }))),
        surroundDecoders);
  const want6 = [16, 48, 16.1, 32, 32.1, 64];
  check('each surround channel comes from the stream and channel its mapping names',
        surround.length === 960 * 6 && near(surround.first, want6) && near(surround.last, want6), surround);
}

// A codec whose request fails. The waits between the tries pass at once here, `during` running in each.
{
  const wait = globalThis.setTimeout;
  const waits: number[] = [];
  let during = (): void => {};
  Object.assign(globalThis, { setTimeout: (done: () => void, ms: number) => { waits.push(ms); during(); return wait(done, 0); } });
  const packets = async (scope: WorkerScope): Promise<void> => {
    for (let i = 0; i < 50; i++) await message(scope, { type: 'decode', data: { opusBuffer: new Uint8Array([0x10, 1]).buffer } });
  };
  const grow = JSON.stringify(Array.from({ length: OPUS_RETRIES }, (_, i) => 500 * 2 ** i));

  const never = absent('never');
  const { scope, posted } = start(decoderSource, 'audio-decoder-worker.js');
  await message(scope, { type: 'init', data: { initialPipelineStatus: true, channels: 2, opusUrl: never.url } });
  await packets(scope);
  check('a codec that cannot be loaded fails once after its retries, not once per packet',
        count(posted, 'decoderInitFailed') === 1 && JSON.stringify(waits) === grow, waits);
  waits.length = 0;
  await message(scope, { type: 'reinitialize' });
  check('and is tried again when the page asks', count(posted, 'decoderInitFailed') === 2 && JSON.stringify(waits) === grow, waits);
  never.arrive();
  waits.length = 0;
  await message(scope, { type: 'reconnected' });
  check('and once the session has connected again', count(posted, 'decoderInitialized') === 1 && waits.length === 0, posted.length);
  // Firefox 129 repeats the failure of an address without asking for it, so no try may have an old one.
  const failures = 2 * (OPUS_RETRIES + 1);
  check('under an address none of the failed tries had', await never.madeBy(failures) === 1, await never.madeBy(failures));
  await message(scope, { type: 'reconnected' });
  check('while a decoder that works plays on through a reconnect', await never.madeBy(failures) === 1 && count(posted, 'decoderInitialized') === 1, posted.length);

  const late = absent('late');
  const decoder = start(decoderSource, 'audio-decoder-worker.js');
  waits.length = 0;
  during = () => { if (waits.length === 2) late.arrive(); };
  await message(decoder.scope, { type: 'init', data: { initialPipelineStatus: true, channels: 2, opusUrl: late.url } });
  check('the decode worker has its codec once a retry finds it, under that try\'s address',
        count(decoder.posted, 'decoderInitialized') === 1 && count(decoder.posted, 'decoderInitFailed') === 0 && waits.length === 2
        && await late.madeBy(2) === 1 && await late.madeBy(0) === 0, waits);
  await message(decoder.scope, { type: 'reinitialize' });
  check('and keeps to the module it has', await late.madeBy(2) === 2 && waits.length === 2, await late.madeBy(2));

  const spoken = absent('spoken');
  const mic = start(soundSource, 'sound-worker.js');
  waits.length = 0;
  during = () => { spoken.arrive(); };
  await message(mic.scope, { type: 'init', stereo: false, opusUrl: spoken.url });
  await message(mic.scope, { type: 'format', format: VOICE });
  await answered(mic.posted);
  check('and so has the worker of the sound inputs', count(mic.posted, 'wasm') === 1 && count(mic.posted, 'error') === 0 && waits.length === 1, mic.posted);
  Object.assign(globalThis, { setTimeout: wait });
}

check('the microphone has a quarter of the bitrate of the sound, between 32 and 96 kbit/s',
      [64000, 128000, 256000, 510000].map(voiceBitrate).join() === '32000,32000,64000,96000', [64000, 128000, 256000, 510000].map(voiceBitrate));

// The sound inputs' worker over the stand-in, as either.
for (const stereo of [false, true]) {
  const name = stereo ? 'the stereo input' : 'the microphone';
  const channels = stereo ? 2 : 1;
  const url = stubUrl(stereo ? 'encode-stereo' : 'encode');
  const stub = await stubOf(url);
  const { scope, posted } = start(soundSource, 'sound-worker.js');
  const wire: number[][] = [];
  const line: { onmessage: ((event: { data: Float32Array }) => void) | null } = { onmessage: null };
  message(scope, { type: 'init', stereo, opusUrl: url });
  message(scope, { type: 'format', format: { ...VOICE, least: 240 } });
  message(scope, { type: 'samples', line });
  message(scope, { type: 'wire', line: { postMessage: (buf: ArrayBuffer) => wire.push(Array.from(new Uint8Array(buf))) } });
  await answered(posted);
  const feed = (blocks: number, sample: (i: number) => number): void => {
    for (let q = 0; q < blocks; q++) line.onmessage?.({ data: Float32Array.from({ length: 128 * channels }, (_, i) => sample(q * 128 * channels + i)) });
  };
  // Fifteen render quanta of 128 frames: four packets of 480.
  feed(15, (i) => (i + 1) / 32767);
  const enc = stub.made()[0];
  const frames = enc.frames ?? [];
  const opts = enc.o;
  check(`${name}'s encoder is asked for what WebCodecs is: 48 kHz, restricted low delay, the format's bitrate and packet`,
        opts.sampleRate === 48000 && opts.channels === channels && opts.application === 2051 && opts.frameSize === 480 && opts.bitrate === VOICE.bitrate, opts);
  check('the worker says it is on WASM', count(posted, 'wasm') === 1 && posted.length === 1, posted);
  check('fifteen render quanta become four whole packets, in order',
        JSON.stringify(frames.map((f) => f.length)) === JSON.stringify(Array(4).fill(480 * channels)) && frames.flat().every((v, i) => Math.abs(v - (i + 1)) <= 1),
        frames.map((f) => f.length));
  if (!stereo) {
    check('each goes out as a 0x02 frame around its packet', JSON.stringify(wire) === JSON.stringify([1, 2, 3, 4].map((k) => [0x02, 0xfc, k])), wire);
    feed(1000, () => 0);
    const quiet = wire.length;
    feed(100, () => 0);
    check('a microphone that stays silent stops sending', quiet > 4 && wire.length === quiet && quiet < 4 + 170, quiet);
    feed(8, () => 0.5);
    check('and is heard at once when it is not', wire.length >= quiet + 2, wire.length - quiet);
  } else {
    const places = wire.map((m) => new DataView(Uint8Array.from(m).buffer).getUint32(7, true));
    check('each goes out as 0x0A behind its header, the first marked, each at its place',
          wire.every((m, k) => m[0] === 0x0A && m[1] === 1 && m[2] === (k ? 0 : 1) && m.length === 13) && JSON.stringify(places) === '[0,480,960,1440]', wire);
  }
}

console.log(`[opus-wasm-fallback] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
