/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The DAW input end to end: the client's sound card, switched on from the
// dashboard with DAW as its input mode, must be a source of the session's
// PipeWire graph in which each channel the browser captured has a port of its
// own, over the WebSocket and over WebTransport. Chromium captures a WAV with
// one tone in each channel as its sound card, and what the ports carry is
// recorded with PipeWire's own tools and checked for each tone, so channels that
// were mixed or swapped are told apart from ones that arrived.
//
// What the source was linked to must stay linked through a reload, a dropped
// connection, another buffer, and a while in the voice mode, in which the
// microphone alone is captured. Switched off it must go quiet, and it must go
// off by itself as the device goes. An operator who locks one mode off leaves
// the other, and WebRTC, which does not carry the DAW input, offers the
// microphone alone.
import { type ChildProcess, spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import type { Page } from '@playwright/test';
import { chromium, test } from '@playwright/test';

import { analyze, toneWav } from '../lib/audio.ts';
import { BROWSER_ARGS } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { openAudioSettings, sidebarOpen } from '../lib/dashboard.ts';
import { onPath } from '../lib/desktop.ts';
import { DASHBOARD_DIST, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { MIC_JS, waitFor, waitStatus } from '../lib/microphone.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** The tone in each channel of the browser's sound card. */
const TONES = [1000, 1700];
/** The source the server publishes, by its node's name. */
const SOURCE = 'selkies-daw-input';
/** The recorder's node. */
const RECORDER = 'daw-recorder';
/** How much of a recording's last second is judged: all of it, once it is there. */
const RECORDED_S = 1.5;

/** What the core says it captures, by its newest word on it, and the tracks the browser gave. */
const DAW_JS = `
  window.__daw = { said: null, tracks: [] };
  window.addEventListener('message', ({ data }) => { if (data?.dawInput !== undefined) window.__daw.said = data.dawInput; });
  const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
  navigator.mediaDevices.getUserMedia = async (constraints) => {
    const stream = await ask(constraints);
    if (constraints.audio?.channelCount?.ideal === 32) window.__daw.tracks.push(...stream.getTracks());
    return stream;
  };
`;

/** A PipeWire daemon of the suite's own, and what records from it. */
class Graph {
    readonly dir = mkdtempSync(join(tmpdir(), 'selkies-daw-'));
    // With no session bus to ask for real-time priority.
    readonly #env = { ...process.env, PIPEWIRE_RUNTIME_DIR: this.dir, XDG_STATE_HOME: this.dir, DBUS_SESSION_BUS_ADDRESS: `unix:path=${this.dir}/no-bus` };
    readonly #running: ChildProcess[] = [];
    /** What the recorder has written, not taken yet. */
    #recorded: Buffer[] = [];

    #spawn(program: string, ...args: string[]): ChildProcess {
        const child = spawn(program, args, { env: this.#env, stdio: ['ignore', 'pipe', 'ignore'] });
        this.#running.push(child);
        return child;
    }

    #ports(which: '-i' | '-o', node: string): string[] {
        const { stdout } = spawnSync('pw-link', [which], { env: this.#env, encoding: 'utf8', timeout: 10_000 });
        return (stdout ?? '').split('\n').filter((port) => port.startsWith(`${node}:`));
    }

    /**
     * Start the daemon, its session manager, and the recorder.
     * @returns Why they do not run, or ''.
     */
    async start(): Promise<string> {
        for (const tool of ['pipewire', 'wireplumber', 'pw-link', 'pw-record']) if (!onPath(tool)) return `${tool} not installed`;
        this.#spawn('pipewire').stdout?.resume();
        if (!(await waitFor(() => existsSync(join(this.dir, 'pipewire-0')), 10, 0.1))) return 'PipeWire did not come up';
        // Gives the source and the recorder their ports.
        this.#spawn('wireplumber').stdout?.resume();
        // Told of no target, it is linked by hand, as a DAW's inputs are.
        this.#spawn('pw-record', '--target', '0', '--properties', JSON.stringify({ 'node.name': RECORDER }), '--channels', String(TONES.length),
            '--rate', '48000', '--format', 's16', '--raw', '-').stdout?.on('data', (chunk: Buffer) => { this.#recorded.push(chunk); });
        return (await waitFor(() => this.#ports('-i', RECORDER).length === TONES.length, 10, 0.1)) ? '' : 'pw-record has no ports';
    }

    /** @returns The source's ports, in order. */
    ports(): string[] { return this.#ports('-o', SOURCE); }

    /**
     * Link each port of the source to a channel of the recorder.
     * @returns Whether they were there to link.
     */
    listen(): boolean {
        const [from, to] = [this.ports(), this.#ports('-i', RECORDER)];
        return from.length === to.length && from.every((port, i) => spawnSync('pw-link', [port, to[i]], { env: this.#env, timeout: 10_000 }).status === 0);
    }

    /**
     * Record each port anew.
     * @returns How loud each is, and how much of it is each of the tones.
     */
    async hear(): Promise<{ rms: number; tones: number[] }[]> {
        this.#recorded = [];
        const size = 48_000 * RECORDED_S * TONES.length * 2;
        await waitFor(() => this.#recorded.reduce((sum, chunk) => sum + chunk.length, 0) >= size, 10, 0.1);
        const all = Buffer.concat(this.#recorded);
        return TONES.map((_, c) => {
            const samples = Int16Array.from({ length: Math.floor(all.length / 2 / TONES.length) }, (__, i) => all.readInt16LE((i * TONES.length + c) * 2));
            return { rms: analyze(samples).rms, tones: TONES.map((hz) => analyze(samples, hz).ratio) };
        });
    }

    /** Whether each port carries its own tone and nothing of the others, within ten seconds. */
    hears(): Promise<boolean> {
        return waitFor(async () => (await this.hear()).every(({ rms, tones }, c) => rms > 150 && tones.every((ratio, i) => (i === c ? ratio > 0.95 : ratio < 0.1))), 10, 0);
    }

    stop(): void {
        for (const child of this.#running.reverse()) child.kill('SIGKILL');
        rmSync(this.dir, { recursive: true, force: true });
    }
}

const inPage = (page: Page, script: string): Promise<unknown> => within(page.evaluate(script));
/** What the core says it captures, as JSON. */
const captures = async (page: Page): Promise<string> => JSON.stringify(await inPage(page, 'window.__daw.said'));
const isOn = (page: Page): Promise<boolean> => waitFor(async () => (await captures(page)).includes(`"channels":${TONES.length}`), 20, 0.1);
const isOff = (page: Page): Promise<boolean> => waitFor(async () => (await captures(page)) === 'null', 10, 0.1);

/** The sidebar's sound input switch, as it reads while on or off. */
const inputSwitch = (page: Page, on: boolean): ReturnType<Page['locator']> =>
    page.locator(`button[title="${on ? 'Disable' : 'Enable'} Microphone"]`);
/** The audio settings' choice of what the sound input is captured for. */
const modeSelect = (page: Page): ReturnType<Page['locator']> => page.locator('#audioInputModeSelect');

/** What a round has: the browser on the stream page, with the sidebar open, and what it showed in dialogs. */
interface Session { page: Page; dialogs: string[]; close: () => Promise<void> }

async function open(url: string, transport: string): Promise<Session> {
    const dir = mkdtempSync(join(tmpdir(), 'selkies-daw-wav-'));
    const wav = join(dir, 'tones.wav');
    toneWav(wav, 2, 11_000, TONES);
    const executablePath = process.env.E2E_CHROME || undefined;
    const browser = await chromium.launch({
        headless: true, args: [...BROWSER_ARGS, '--use-fake-device-for-media-stream', `--use-file-for-fake-audio-capture=${wav}`],
        ...(executablePath ? { executablePath } : { channel: 'chromium' }),
    });
    const context = await browser.newContext({ viewport: { width: 1280, height: 720 }, permissions: ['microphone'] });
    for (const content of [`window.__SELKIES_STREAMING_MODE__ = '${transport}';`, MIC_JS, DAW_JS]) await context.addInitScript({ content });
    const page = await context.newPage();
    const dialogs: string[] = [];
    page.on('dialog', (dialog) => {
        dialogs.push(dialog.message());
        void dialog.dismiss();
    });
    await page.goto(`${url}/`, { waitUntil: 'load' });
    await (transport === 'webrtc' ? waitWrVideo(page) : waitWsVideo(page));
    await sidebarOpen(page);
    return {
        page, dialogs,
        close: async () => {
            await browser.close();
            rmSync(dir, { recursive: true, force: true });
        },
    };
}

/** What every round's server is started with. */
const env = (more: Record<string, string>): Record<string, string> => ({ SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: 'default', ...more });

async function playedRound(host: Host, graph: Graph, res: Checks, transport: string): Promise<void> {
    const { url } = await host.start({ label: transport, mode: transport, env: env({ PIPEWIRE_RUNTIME_DIR: graph.dir, SELKIES_MICROPHONE_ENABLED: 'true' }) });
    const { page, dialogs, close } = await open(url, transport);
    try {
        res.check('off, nothing is captured and the session has no source', (await inPage(page, 'window.__daw.tracks.length')) === 0 && graph.ports().length === 0, graph.ports());
        await openAudioSettings(page, 'default');
        const slider = page.locator('#dawInputBufferSlider');
        res.check('the page starts in the voice mode, without the settings of the other', (await modeSelect(page).inputValue()) === 'voice' && (await slider.count()) === 0);
        await modeSelect(page).selectOption('daw');
        res.check('a mode picked with the input off captures nothing', (await slider.count()) === 1 && (await inPage(page, 'window.__daw.tracks.length')) === 0);
        await inputSwitch(page, false).click();
        res.check('switched on, the sound card is captured with its channels', await isOn(page), await captures(page));
        res.check('and each is a port of the session', await waitFor(() => graph.ports().length === TONES.length, 15), graph.ports());
        res.check('which other programs can link to', graph.listen());
        res.check('and carries its own channel alone', await graph.hears(), await graph.hear());

        res.check('the buffer slider starts at 128 samples', (await slider.getAttribute('aria-valuetext')) === '128 samples (2.7 ms)', await slider.getAttribute('aria-valuetext'));
        await slider.fill('5');
        res.check('and goes to another, which the page keeps', (await slider.getAttribute('aria-valuetext')) === '256 samples (5.3 ms)'
            && (await inPage(page, "Object.entries(localStorage).some(([key, value]) => key.endsWith('daw_input_buffer_samples') && value === '256')")) === true);
        res.check('what is captured is shown', (await page.locator('#dawInputCapturing').innerText()).startsWith(`Channels: ${TONES.length}`));

        await modeSelect(page).selectOption('voice');
        res.check('the voice mode turns the input over to the microphone', (await waitStatus(page, true)) && (await isOff(page))
            && (await inPage(page, "window.__daw.tracks.every((track) => track.readyState === 'ended')")) === true, await captures(page));
        res.check('with the switch still on, and the source there and quiet', (await inputSwitch(page, true).count()) === 1
            && graph.ports().length === TONES.length && (await waitFor(async () => (await graph.hear()).every(({ rms }) => rms === 0), 5, 0)), await graph.hear());
        await modeSelect(page).selectOption('daw');
        res.check('and the DAW mode back, still linked', (await waitStatus(page, false)) && (await isOn(page)) && (await graph.hears()), await graph.hear());

        await inPage(page, "window.selkiesTransport.close(3001, 'dropped')");
        res.check('it is heard over the next connection, still linked', await waitFor(() => graph.hears(), 30, 0), await graph.hear());
        res.check('from the same capture', (await inPage(page, "window.__daw.tracks.at(-1).readyState")) === 'live', await inPage(page, 'window.__daw.tracks.length'));
        await page.reload({ waitUntil: 'load' });
        res.check('a page that comes back captures by itself, as it did', await isOn(page), await captures(page));
        res.check('and is heard, still linked', await waitFor(() => graph.hears(), 30, 0), await graph.hear());

        await sidebarOpen(page);
        await inputSwitch(page, true).click();
        const gone = (await isOff(page)) && (await inPage(page, "window.__daw.tracks.every((track) => track.readyState === 'ended')"));
        res.check('switched off, the device is given back', gone, await captures(page));
        res.check('and the source is there still, and quiet', graph.ports().length === TONES.length && (await waitFor(async () => (await graph.hear()).every(({ rms }) => rms === 0), 5, 0)), await graph.hear());

        await inputSwitch(page, false).click();
        res.check('switched on again it is heard', (await isOn(page)) && (await graph.hears()), await graph.hear());
        await inPage(page, "window.__daw.tracks.at(-1).dispatchEvent(new Event('ended'))");
        res.check('a device that goes turns the switch off', (await isOff(page)) && (await waitFor(async () => (await inputSwitch(page, false).count()) === 1, 5)));
        res.check('nothing was said to have failed', dialogs.length === 0, dialogs);
    } finally {
        await close();
        await host.stop();
    }
}

/** Sessions that have one of the modes alone: the DAW input locked off, and the microphone. */
async function lockedRounds(host: Host, res: Checks, transport: string): Promise<void> {
    const locked = await host.start({ label: `${transport}-locked`, mode: transport, env: env({ SELKIES_DAW_INPUT_ENABLED: 'false|locked' }) });
    const off = await open(locked.url, transport);
    try {
        await openAudioSettings(off.page, 'default');
        const offered = [await modeSelect(off.page).count(), await off.page.locator('#dawInputBufferSlider').count()];
        await inPage(off.page, "window.postMessage({ type: 'setAudioInputMode', value: 'daw' }, window.location.origin)");
        await inputSwitch(off.page, false).click();
        res.check('locked off, the dashboard offers nothing of it', offered.every((count) => count === 0), offered);
        res.check('and the input is the microphone, whatever mode a page asks for', (await waitStatus(off.page, true)) && (await inPage(off.page, 'window.__daw.tracks.length')) === 0);
    } finally {
        await off.close();
        await host.stop();
    }
    const alone = await host.start({ label: `${transport}-alone`, mode: transport, env: env({ SELKIES_MICROPHONE_ENABLED: 'false|locked', SELKIES_DAW_INPUT_ENABLED: 'true' }) });
    const daw = await open(alone.url, transport);
    try {
        await openAudioSettings(daw.page, 'default');
        const offered = [await modeSelect(daw.page).count(), await daw.page.locator('#dawInputBufferSlider').count()];
        res.check('with the microphone locked off and the DAW input on, that is the mode, and on from the start', (await isOn(daw.page)) && (await inputSwitch(daw.page, true).count()) === 1 && offered.join() === '0,1', offered);
    } finally {
        await daw.close();
        await host.stop();
    }
}

/** A session over WebRTC. */
async function webrtcRound(host: Host, res: Checks): Promise<void> {
    const { url } = await host.start({ label: 'webrtc', mode: 'webrtc', env: env({ SELKIES_DAW_INPUT_ENABLED: 'true' }) });
    const { page, close } = await open(url, 'webrtc');
    try {
        const button = await waitFor(async () => (await inputSwitch(page, false).count()) === 1, 15);
        await openAudioSettings(page, 'default');
        const [modes, devices] = [await modeSelect(page).count(), await page.locator('#audioInputSelect').count()];
        res.check('the input is the microphone, with no other mode offered', button && modes === 0 && devices === 1, { button, modes, devices });
    } finally {
        await close();
        await host.stop();
    }
}

for (const transport of ['websockets', 'webtransport', 'webrtc']) {
    test(transport, async () => {
        const res = new Checks(`daw-input-${transport}`);
        const host = new Host(suiteOf(import.meta.filename));
        const graph = new Graph();
        try {
            if (transport === 'webrtc') {
                await webrtcRound(host, res);
            } else {
                const why = await graph.start();
                if (why) res.skip('the source in the session', why);
                else await playedRound(host, graph, res, transport);
                await lockedRounds(host, res, transport);
            }
        } finally {
            graph.stop();
            await host.close();
        }
        res.finish();
    });
}
