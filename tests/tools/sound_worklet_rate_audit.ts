/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The capture worklet of the sound inputs at a context rate other than 48 kHz, driven as
 * plain logic.
 *
 * An engine that cannot resample a stream into a context of another rate
 * leaves the capture context at its own rate, and the worklet brings it to the
 * 48 kHz the encoders take. The worklet source the page hands `addModule` runs
 * at 44.1, 16, and 96 kHz, each rate in a context of its own: a tone has to come
 * out at its own pitch and level, with nothing beside it, one above 24 kHz has
 * to be filtered out rather than fold back into the band, and at 48 kHz the
 * samples pass through untouched, two channels interleaved. Told that it ends,
 * the processor finishes.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { SOUND_INPUT, readSource, workerSource } from './core_source.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [sound-worklet-rate] ${label}  ${String(detail)}`);
}

/** The worklet as far as a render quantum drives it. */
interface Processor {
  port: { onmessage: ((event: { data: { type: string; line?: { postMessage: (samples: Float32Array) => void } } }) => void) | null };
  process(inputs: Float32Array[][]): boolean;
}

const WORKLET = workerSource(readSource(SOUND_INPUT), 'soundWorkletCode');

/** A Goertzel filter's amplitude at `f` over `xs`, read as 48 kHz. */
function tone(f: number, xs: number[]): number {
  const c = 2 * Math.cos(2 * Math.PI * f / 48000);
  let s1 = 0, s2 = 0;
  for (const x of xs) { const s0 = x + c * s1 - s2; s2 = s1; s1 = s0; }
  return Math.sqrt(Math.max(s1 * s1 + s2 * s2 - c * s1 * s2, 0)) * 2 / xs.length;
}

/** What a second of a tone in each channel comes out as, a channel each, and whether the processor ends when told. */
function runCase(rate: number, tones: number[]): { fed: number; out: number[][]; ends: boolean } {
  let registered: (new (options: object) => Processor) | null = null;
  const scope = vm.createContext({
    sampleRate: rate,
    registerProcessor: (_name: string, cls: new (options: object) => Processor) => { registered = cls; },
    AudioWorkletProcessor: class { port = { onmessage: null }; },
  });
  new vm.Script(WORKLET, { filename: 'sound-worklet.js' }).runInContext(scope);
  if (!registered) throw new Error('the worklet registered no processor');
  const Cls: new (options: object) => Processor = registered;
  const p = new Cls({ processorOptions: { channels: tones.length } });
  const posted: number[] = [];
  p.port.onmessage?.({ data: { type: 'line', line: { postMessage: (samples) => { for (const x of samples) posted.push(x); } } } });
  const blocks = Math.ceil(rate / 128);
  for (let q = 0; q < blocks; q++) {
    p.process([tones.map((hz) => Float32Array.from({ length: 128 }, (_, i) => 0.5 * Math.sin(2 * Math.PI * hz * (q * 128 + i) / rate)))]);
  }
  const runs = p.process([[]]);
  p.port.onmessage?.({ data: { type: 'end' } });
  const ends = runs && !p.process([[]]);
  return { fed: blocks * 128, out: tones.map((_, c) => posted.filter((_x, i) => i % tones.length === c)), ends };
}

/** The level of everything but the tone at `hz`, against the tone's. */
function beside(hz: number, xs: number[]): number {
  const power = 2 * xs.reduce((sum, x) => sum + x * x, 0) / xs.length;
  return Math.sqrt(Math.max(0, power - tone(hz, xs) ** 2)) / 0.5;
}

/** A tenth of a second in, whole periods of every tone asked for here. */
const settled = (xs: number[]): number[] => xs.slice(4800, 4800 + 38400);

for (const [rate, high] of [[44100, 15000], [16000, 5000], [96000, 15000]]) {
  const { fed, out: [low, treble] } = runCase(rate, [1000, high]);
  const want = fed * 48000 / rate;
  check(`${rate} Hz in, a second's samples come out as a second at 48 kHz`, Math.abs(low.length - want) <= 2 && treble.length === low.length,
        `${low.length} of ${want.toFixed(0)}`);
  for (const [hz, xs] of [[1000, settled(low)], [high, settled(treble)]] as const) {
    check(`${rate} Hz in, a ${hz} Hz tone keeps its pitch and level, with nothing beside it`,
          Math.abs(tone(hz, xs) - 0.5) < 0.01 && beside(hz, xs) < 0.01, `${tone(hz, xs).toFixed(4)}, beside ${beside(hz, xs).toFixed(4)}`);
  }
}
const [folded] = runCase(96000, [30000]).out;
check('96000 Hz in, a 30 kHz tone is filtered, not folded to 18000 Hz', tone(18000, settled(folded)) < 0.005, tone(18000, settled(folded)).toFixed(5));
const straight = runCase(48000, [1000, 3000]);
const want = (hz: number, i: number): number => Math.fround(0.5 * Math.sin(2 * Math.PI * hz * i / 48000));
check('at 48 kHz the samples pass straight through, each channel its own',
      straight.out.every((xs, c) => xs.length === 48000 && xs.every((x, i) => x === want([1000, 3000][c], i))), straight.out.map((xs) => xs.length));
check('a processor told to end finishes', straight.ends);
console.log(`[sound-worklet-rate] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
