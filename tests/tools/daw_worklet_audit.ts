/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What leaves the page of the DAW input, driven as plain logic: the capture
 * worklet (lib/daw-capture.ts) and the socket worker's line for it.
 *
 * Each block the worklet is given has to come out as the message the server
 * reads (`crates/pcmflux/src/daw/packet.rs`), byte for byte, at every channel
 * count and packet size: silence too, a beginning marked where a connection or
 * a channel count begins, and its place in the capture from the context's own
 * clock, past what 32 bits count. The socket worker sends each as it is, and
 * drops them only while the socket holds more than 100 ms of them.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { dawWorkletCode } from '../../web/selkies-web-core/lib/daw-capture.ts';
import { CORE, post, readSource, startWorker, workerSource, type WorkerScope } from './core_source.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (ok) passed++;
    else failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [daw-worklet] ${label}  ${JSON.stringify(detail)}`);
}

/** What the page tells the worklet. */
type Told = { type: 'end' } | { type: 'buffer'; buffer: number } | { type: 'line'; line: { postMessage: (message: ArrayBuffer) => void } | null };

/** The worklet as far as a block of the capture drives it. */
interface Processor {
    port: { onmessage: ((event: { data: Told }) => void) | null };
    process(inputs: Float32Array[][]): boolean;
}

/** A capture under way, whose clock the audit sets. */
class Capture {
    readonly sent: ArrayBuffer[] = [];
    /** What the worklet told the page it captures. */
    readonly said: unknown[] = [];
    readonly scope: Record<string, unknown> = { currentFrame: 0 };
    readonly #processor: Processor;

    constructor(buffer: number) {
        const { said } = this;
        let made: (new (options: { processorOptions: { buffer: number } }) => Processor) | null = null;
        Object.assign(this.scope, {
            registerProcessor: (_name: string, cls: new (options: { processorOptions: { buffer: number } }) => Processor) => { made = cls; },
            AudioWorkletProcessor: class {
                port = { postMessage: (message: unknown) => said.push(message), onmessage: null };
            },
            ArrayBuffer, DataView, Float32Array,
        });
        new vm.Script(dawWorkletCode, { filename: 'daw-worklet.js' }).runInContext(vm.createContext(this.scope));
        if (!made) throw new Error('the worklet registered no processor');
        const Cls: new (options: { processorOptions: { buffer: number } }) => Processor = made;
        this.#processor = new Cls({ processorOptions: { buffer } });
    }

    tell(data: Told): void { this.#processor.port.onmessage?.({ data }); }

    /** Gives the worklet a line, as a new connection does. */
    connect(): void { this.tell({ type: 'line', line: { postMessage: (message) => this.sent.push(message) } }); }

    /** Runs one block at `at`, and tells whether the processor goes on. */
    block(at: number, channels: number, frames: number, sample = (channel: number, frame: number): number => channel + frame / 4096): boolean {
        this.scope.currentFrame = at;
        return this.#processor.process([Array.from({ length: channels }, (_, c) => Float32Array.from({ length: frames }, (__, f) => sample(c, f)))]);
    }
}

/** The message the server's own tests write (`packet` in packet.rs), behind its opcode. */
function expected(first: boolean, buffer: number, position: number, channels: number, samples: number[]): string {
    const head = Buffer.alloc(12);
    head.writeUInt8(0x0a, 0);
    head.writeUInt8(channels, 2);
    head.writeUInt8(first ? 1 : 0, 3);
    head.writeUInt32LE(buffer, 4);
    head.writeUInt32LE(position, 8);
    const body = Buffer.alloc(4 * samples.length);
    samples.forEach((sample, i) => body.writeFloatLE(sample, 4 * i));
    return Buffer.concat([head, body]).toString('hex');
}
const hex = (message: ArrayBuffer | undefined): string => (message ? Buffer.from(message).toString('hex') : '');

for (const channels of [1, 2, 8, 32]) {
    const wrong: number[] = [];
    for (const frames of [32, 64, 96, 128]) {
        const capture = new Capture(128);
        capture.connect();
        capture.block(256, channels, frames);
        const samples = Array.from({ length: channels * frames }, (_, i) => (i % channels) + Math.floor(i / channels) / 4096);
        if (hex(capture.sent.at(0)) !== expected(true, 128, 256, channels, samples)) wrong.push(frames);
    }
    check(`${channels} channels leave as the server reads them, at every packet size`, wrong.length === 0, wrong);
}

const capture = new Capture(64);
check('nothing is sent before there is a connection', capture.block(0, 2, 128) && capture.sent.length === 0);
capture.connect();
capture.block(128, 2, 128, () => 0);
capture.block(256, 2, 128, () => 0);
const silence = Array.from({ length: 256 }, () => 0);
check('silence is sent, and only the first message is a beginning',
    hex(capture.sent[0]) === expected(true, 64, 128, 2, silence) && hex(capture.sent[1]) === expected(false, 64, 256, 2, silence));
capture.block(2 ** 32 + 512, 2, 128, () => 0);
check('a gap stays as long as it was, and the place wraps at 32 bits', hex(capture.sent[2]) === expected(false, 64, 512, 2, silence), hex(capture.sent[2]).slice(0, 24));
capture.tell({ type: 'buffer', buffer: 4096 });
capture.block(640, 2, 128, () => 0);
check('a buffer picked goes out with the next message', hex(capture.sent[3]) === expected(false, 4096, 640, 2, silence));
capture.block(768, 1, 128, () => 0);
check('other channels are a beginning, which the page is told of', hex(capture.sent[4]) === expected(true, 4096, 768, 1, silence.slice(128))
    && JSON.stringify(capture.said) === '[{"channels":2,"frames":128},{"channels":1,"frames":128}]', capture.said);
check('a block with no channels is none', capture.block(896, 0, 128) && capture.sent.length === 5);
capture.tell({ type: 'line', line: null });
capture.block(1024, 1, 128, () => 0);
check('nothing is sent while the connection is gone', capture.sent.length === 5);
capture.connect();
capture.block(1152, 1, 128, () => 0);
check('the next connection is given a beginning, in the same capture', hex(capture.sent[5]) === expected(true, 4096, 1152, 1, silence.slice(128)));
capture.tell({ type: 'end' });
check('told to end, the processor finishes', !capture.block(1280, 1, 128) && capture.sent.length === 6);

/** The worker's socket: it keeps what is sent, and the audit sets what it holds. */
class FakeWebSocket {
    static last: FakeWebSocket | null = null;
    readyState = 1;
    bufferedAmount = 0;
    sent: unknown[] = [];
    constructor() { FakeWebSocket.last = this; }
    send(data: unknown): void { this.sent.push(data); }
    close(): void {}
}
Object.assign(globalThis, { WebSocket: FakeWebSocket });
const scope: WorkerScope = { postMessage: () => {}, onmessage: null };
startWorker(workerSource(readSource(CORE), 'SOCKET_WORKER_SRC'), 'socket-worker.js', scope);
const line: { onmessage: ((event: { data: ArrayBuffer }) => void) | null } = { onmessage: null };
post(scope, { type: 'dawPort', port: line });
const [message] = capture.sent;
line.onmessage?.({ data: message });
check('before the socket is open its worker drops the message', FakeWebSocket.last === null);
post(scope, { type: 'open', url: 'ws://stub', primary: true });
const socket = FakeWebSocket.last;
if (!socket) throw new Error('the worker opened no socket');
line.onmessage?.({ data: message });
check('the open socket is sent the message itself', socket.sent.length === 1 && socket.sent[0] === message);
// 100 ms of two channels.
const most = 4800 * 4 * 2;
socket.bufferedAmount = most;
line.onmessage?.({ data: message });
const mostFrames = socket.sent.filter((data) => data === message).length;
socket.bufferedAmount = most + 1;
line.onmessage?.({ data: message });
const over = socket.sent.filter((data) => data === message).length;
socket.bufferedAmount = 0;
line.onmessage?.({ data: message });
const after = socket.sent.filter((data) => data === message).length;
check('messages are dropped while the socket holds more than 100 ms of them, and no longer', mostFrames === 2 && over === 2 && after === 3, { mostFrames, over, after });

console.log(`[daw-worklet] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
