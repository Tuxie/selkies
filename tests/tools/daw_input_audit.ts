/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * When a page captures the client's sound card for a DAW (lib/daw-capture.ts):
 * nothing asked of the browser until the setting is on; the device picked asked
 * for and no other, unprocessed; the capture handed to each connection in turn;
 * none on a page that is not to play it; what a prompt answered too late gave
 * let go of; and the setting turned off, until the user turns it on, where the
 * browser refuses, the device goes, or the session has no DAW input. The
 * browser's capture is a stand-in the checks step by hand. Also which input
 * modes a session offers a page, and which of them it is in (lib/audio-input-mode.ts).
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import type { ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import { standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [daw-input] ${label}  ${JSON.stringify(detail)}`);
}

/** One capture the browser gave. */
class FakeTrack {
    stopped = false;
    ended: (() => void) | null = null;
    stop(): void { this.stopped = true; }
    addEventListener(_type: string, fn: () => void): void { this.ended = fn; }
    getSettings(): MediaTrackSettings { return { sampleRate: 44100 }; }
}
const tracks: FakeTrack[] = [];
/** Whether the capture given last is held. */
const captures = (): boolean => tracks.at(-1)?.stopped === false;

/** What the browser is asked for, and how it answers. */
const asked: MediaTrackConstraints[] = [];
let answer = (): Promise<void> => Promise.resolve();
Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: standIn<Navigator>({
        mediaDevices: standIn<MediaDevices>({
            getUserMedia: async (constraints?: MediaStreamConstraints) => {
                if (typeof constraints?.audio === 'object') asked.push(constraints.audio);
                await answer();
                const track = new FakeTrack();
                tracks.push(track);
                const all = [standIn<MediaStreamTrack>(track)];
                return standIn<MediaStream>({ getTracks: () => all, getAudioTracks: () => all });
            },
        }),
    }),
});

/** What the worklet of the capture made last was told. */
let told: { type: string; line?: object | null; buffer?: number }[] = [];
const worklet: { says: ((event: { data: { channels: number } }) => void) | null } = { says: null };
const contexts: AudioContextOptions[] = [];
Object.assign(globalThis, {
    window: { addEventListener: () => {} },
    AudioContext: class {
        state = 'running';
        audioWorklet = { addModule: () => Promise.resolve() };
        constructor(options: AudioContextOptions) { contexts.push(options); }
        createMediaStreamSource(): object { return { connect: () => {} }; }
    },
    AudioWorkletNode: class {
        port = {
            postMessage: (message: { type: string }) => { told.push(message); },
            set onmessage(fn: typeof worklet.says) { worklet.says = fn; },
        };
        constructor() { told = []; }
    },
});

const { createDawInput } = await import('../../web/selkies-web-core/lib/daw-capture.ts');
const { audioInputMode, audioInputModes } = await import('../../web/selkies-web-core/lib/audio-input-mode.ts');

const stored = new Map<string, string>();
const lines: MessagePort[] = [];
const reasons: string[] = [];
let device: string | null = null;
let closed = 0;
let changes = 0;
const page = (plays = (): boolean => true): ReturnType<typeof createDawInput> => createDawInput({
    plays,
    device: () => device,
    connect: (line) => { lines.push(line); },
    readStored: (key) => stored.get(key) ?? null,
    store: (key, on) => { stored.set(key, String(on)); },
    storeText: (key, value) => { stored.set(key, value); },
    moduleURL: (code) => code,
    closeContext: () => { closed++; return Promise.resolve(); },
    changed: () => { changes++; },
    failed: (reason) => { reasons.push(reason); },
});
/** Lets the promises an answer settles run. */
const settle = async (): Promise<void> => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
const settings = (value: boolean, locked = false, buffer = '128'): Record<string, ServerSettingEntry> => ({
    daw_input_enabled: { value, locked },
    daw_input_buffer_samples: { value: buffer, allowed: ['64', '128', '256'] },
});
const refuse = (name: string, message = 'no') => (): Promise<void> => Promise.reject(new DOMException(message, name));

let daw = page();
daw.resolve(settings(false));
await settle();
check('off, the browser is not asked', asked.length === 0 && daw.capture() === null);
check('another message is not the setting', !daw.pick('setMidi', true));
check('the setting is taken and stored', daw.pick('setDawInput', true) && stored.get('daw_input_enabled') === 'true', [...stored]);
await settle();
const [first] = asked;
check('the browser is asked once, for the sound as it is', asked.length === 1 && first.echoCancellation === false && first.noiseSuppression === false
    && first.autoGainControl === false && first.deviceId === undefined, asked);
check('in a context at 48 kHz', contexts.at(-1)?.sampleRate === 48000, contexts);
check('and what it gives is handed to the connection', lines.length === 1 && told.at(-1)?.type === 'line' && Boolean(told.at(-1)?.line));
worklet.says?.({ data: { channels: 2 } });
check('the page is told what is captured', JSON.stringify(daw.capture()) === '{"channels":2,"rate":44100}' && changes === 1, daw.capture());

daw.pick('setDawInputBufferSamples', '256');
check('a buffer picked is stored, and the capture goes on with it', stored.get('daw_input_buffer_samples') === '256' && told.at(-1)?.buffer === 256 && asked.length === 1);
daw.disconnected();
check('with the connection gone the capture stays, and sends nowhere', captures() && told.at(-1)?.line === null);
daw.resolve(settings(false));
await settle();
check('the next connection is handed it', asked.length === 1 && lines.length === 2 && told.some(({ buffer }) => buffer === 256));

device = 'card';
daw.restart();
await settle();
check('another device is captured in place of the last, and insisted on', tracks[0].stopped && captures() && closed === 1
    && JSON.stringify(asked.at(-1)?.deviceId) === '{"exact":"card"}', asked.at(-1)?.deviceId);

tracks.at(-1)?.ended?.();
check('a device that goes turns the setting off, and it is no pick of the user\'s', !daw.on() && daw.capture() === null && stored.get('daw_input_enabled') === 'true' && reasons.length === 0, reasons);
daw.resolve(settings(true));
await settle();
check('which stays so until the user turns it on', !captures());
// Chrome's has no message.
answer = refuse('OverconstrainedError', '');
daw.pick('setDawInput', true);
await settle();
check('a device that is not there is said, and no other taken', !captures() && reasons.length === 1 && reasons[0].includes('not connected') && stored.get('daw_input_enabled') === 'true', reasons);
answer = refuse('NotAllowedError');
daw.pick('setDawInput', true);
await settle();
check('a refusal is said, and later pages do not ask again', !captures() && reasons.length === 2 && stored.get('daw_input_enabled') === 'false', reasons);

let give = (): void => {};
answer = (): Promise<void> => new Promise((resolve) => { give = resolve; });
daw.pick('setDawInput', true);
daw.pick('setDawInput', false);
give();
await settle();
check('turned off while the user is asked, what the browser gives is let go of', !captures() && daw.capture() === null);
answer = (): Promise<void> => Promise.resolve();

daw.pick('setDawInput', true);
await settle();
daw.unavailable();
check('a session with no DAW input turns it off, and says so', !captures() && !daw.on() && reasons.length === 3, reasons);
const before = asked.length;
daw.pick('setDawInput', true);
await settle();
check('again without a capture on the same connection', asked.length === before && !daw.on() && reasons.length === 4, reasons);
daw.disconnected();
daw.resolve(settings(false));
daw.pick('setDawInput', true);
await settle();
check('the next connection is tried', captures());
daw.close();
check('a session that is over has the device given back, and the pick stays', !captures() && stored.get('daw_input_enabled') === 'true');

stored.clear();
let primary = false;
daw = page(() => primary);
const earlier = asked.length;
daw.resolve(settings(true, true));
await settle();
check('a page that is not to play it does not ask', asked.length === earlier);
primary = true;
daw.permitted();
await settle();
check('until it is', asked.length === earlier + 1 && captures());
primary = false;
daw.permitted();
check('and gives the device back as it no longer is', !captures());

stored.set('daw_input_buffer_samples', '512');
daw = page();
daw.resolve(settings(true, false, '64'));
await settle();
daw.pick('setDawInputBufferSamples', 64);
check('a buffer the server does not allow gives way to its own', !told.some(({ buffer }) => buffer !== undefined) && stored.get('daw_input_buffer_samples') === '512');
daw.close();

const offered = (voice: ServerSettingEntry, input?: ServerSettingEntry, carries = true, audio = true): string =>
    audioInputModes({ microphone_enabled: voice, audio_enabled: { value: audio }, ...(input ? { daw_input_enabled: input } : {}) }, carries).join();
const [free, off, on] = [{ value: false, locked: false }, { value: false, locked: true }, { value: true, locked: false }];
check('a session offers each mode it does not lock off, voice first', offered(free, free) === 'voice,daw' && offered(off, on) === 'daw' && offered(free, off) === 'voice' && offered(off, off) === '');
check('a microphone locked off takes a DAW input along that nobody turned on', offered(off, free) === '');
check('and no DAW input from an older server, without audio, or on a page that does not carry it',
    offered(free) === 'voice' && offered(free, free, true, false) === 'voice' && offered(free, free, false) === 'voice' && audioInputModes(null, true).join() === 'voice');
check('a page is in the mode picked while it is offered', audioInputMode('daw', ['voice', 'daw']) === 'daw' && audioInputMode('daw', ['voice']) === 'voice'
    && audioInputMode(null, ['voice', 'daw']) === 'voice' && audioInputMode('voice', ['daw']) === 'daw' && audioInputMode('other', []) === 'voice');

for (const line of lines) line.close();
console.log(`[daw-input] ${failed ? `${failed} failed` : 'all passed'}`);
process.exit(failed ? 1 : 0);
