/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The stereo input end to end, over every transport: a
// sound card the browser captures through PulseAudio, and what the session's
// programs record. The client and the session have a PipeWire graph each, as on
// two computers: on one graph the session's sources would be offered to the
// browser. The card plays another tone in each channel, which tells them apart.
//
// Off, and in a session that has none, the stereo input must leave no trace.
// Over WebRTC the browser packs the sound itself, so what is asked there is what
// its sender was set to.
import { type ChildProcess, spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import type { Page } from '@playwright/test';
import { chromium, test } from '@playwright/test';

import { analyze, CAPTURE_RATE, writeWav } from '../lib/audio.ts';
import { BROWSER_ARGS } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { openAudioSettings, sidebarOpen } from '../lib/dashboard.ts';
import { onPath } from '../lib/desktop.ts';
import { DASHBOARD_DIST, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { MIC_JS, waitFor, waitStatus } from '../lib/microphone.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** The tone in each channel of the card. */
const TONES = [1000, 1700];
/** The sources of the session, by their nodes' names. */
const STEREO = 'selkies-stereo';
const VOICE = 'output.SelkiesVirtualMic';
const RECORDER = 'stereo-recorder';

/**
 * What the page says of the stereo input, the tracks it was given, and the newest
 * packet's header on its way to the socket, or how WebRTC's sender codes it, and
 * of the microphone the size of its newest packet, or its sender's bitrate.
 */
const STEREO_JS = `
  window.__stereo = { on: false, tracks: [], packet: null, voice: 0 };
  window.addEventListener('message', ({ data }) => { if (data?.stereoInput !== undefined) window.__stereo.on = data.stereoInput; });
  const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
  navigator.mediaDevices.getUserMedia = async (constraints) => {
    const stream = await ask(constraints);
    if (constraints.audio?.channelCount?.ideal === 2) window.__stereo.tracks.push(...stream.getTracks());
    return stream;
  };
  const post = Worker.prototype.postMessage;
  Worker.prototype.postMessage = function (message, transfer) {
    if (message?.type !== 'soundPort') return post.call(this, message, transfer);
    const tap = new MessageChannel();
    message.port.onmessage = ({ data }) => {
      const header = new DataView(data);
      if (header.getUint8(0) === 0x02) window.__stereo.voice = data.byteLength - 1;
      else window.__stereo.packet = { opus: header.getUint8(1) === 1, held: header.getUint32(3, true), bytes: data.byteLength };
      tap.port1.postMessage(data, [data]);
    };
    return post.call(this, { type: 'soundPort', port: tap.port2 }, [tap.port2]);
  };
  const peers = [];
  window.RTCPeerConnection = class extends RTCPeerConnection { constructor(...args) { super(...args); peers.push(this); } };
  window.__voiceBitrate = () => peers.flatMap((peer) => peer.getSenders())
    .findLast(({ track }) => track?.kind === 'audio' && !window.__stereo.tracks.includes(track))?.getParameters().encodings[0]?.maxBitrate ?? null;
  window.__sender = () => {
    const sender = peers.flatMap((peer) => peer.getSenders()).findLast(({ track }) => track && window.__stereo.tracks.includes(track));
    const parameters = sender?.getParameters();
    return parameters ? { codecs: parameters.codecs.map(({ mimeType, sdpFmtpLine }) => mimeType + ' ' + sdpFmtpLine), bitrate: parameters.encodings[0]?.maxBitrate } : null;
  };
`;

interface Packet { opus: boolean; held: number; bytes: number }

/** A PipeWire graph of the suite's own, with a PulseAudio server on it. */
class Graph {
    readonly dir = mkdtempSync(join(tmpdir(), 'selkies-stereo-'));
    // With no session bus to ask for real-time priority.
    readonly env = {
        PIPEWIRE_RUNTIME_DIR: this.dir, PULSE_RUNTIME_PATH: join(this.dir, 'pulse'), PULSE_SERVER: `unix:${this.dir}/pulse/native`,
        XDG_STATE_HOME: this.dir, DBUS_SESSION_BUS_ADDRESS: `unix:path=${this.dir}/no-bus`,
    };
    readonly #running: ChildProcess[] = [];

    protected spawn(program: string, ...args: string[]): ChildProcess {
        const child = spawn(program, args, { env: { ...process.env, ...this.env }, stdio: ['ignore', 'pipe', 'ignore'] });
        this.#running.push(child);
        return child;
    }

    protected run(program: string, ...args: string[]): string {
        return spawnSync(program, args, { env: { ...process.env, ...this.env, LC_ALL: 'C' }, encoding: 'utf8', timeout: 10_000 }).stdout ?? '';
    }

    /**
     * Start the graph, with a sink the sound of the session or the browser goes to.
     * @returns Why it does not run, or ''.
     */
    async start(): Promise<string> {
        for (const tool of ['pipewire', 'pipewire-pulse', 'wireplumber', 'pw-link', 'pw-record', 'pactl', 'paplay']) if (!onPath(tool)) return `${tool} not installed`;
        this.spawn('pipewire').stdout?.resume();
        if (!(await waitFor(() => existsSync(join(this.dir, 'pipewire-0')), 10, 0.1))) return 'PipeWire did not come up';
        this.spawn('wireplumber').stdout?.resume();
        this.spawn('pipewire-pulse').stdout?.resume();
        if (!(await waitFor(() => this.run('pactl', 'info') !== '', 10, 0.1))) return 'its PulseAudio server did not come up';
        this.run('pactl', 'load-module', 'module-null-sink', 'sink_name=output');
        return '';
    }

    stop(): void {
        for (const child of this.#running.reverse()) child.kill('SIGKILL');
        rmSync(this.dir, { recursive: true, force: true });
    }
}

/** The client's graph, with the card playing. */
class Client extends Graph {
    override async start(): Promise<string> {
        const why = await super.start();
        if (why) return why;
        // Chromium offers no monitor, so the card is a source that takes one.
        this.run('pactl', 'load-module', 'module-null-sink', 'sink_name=player');
        this.run('pactl', 'load-module', 'module-remap-source', 'source_name=card', 'master=player.monitor', 'source_properties=device.description=Card');
        this.run('pactl', 'set-default-sink', 'output');
        const wav = join(this.dir, 'tones.wav');
        writeWav(wav, TONES.map((hz) => Int16Array.from({ length: CAPTURE_RATE * 60 }, (_, i) => 14_000 * Math.sin(2 * Math.PI * hz * i / CAPTURE_RATE))));
        this.spawn('sh', '-c', `while paplay --device=player '${wav}'; do :; done`).stdout?.resume();
        return '';
    }
}

/** The session's graph, and a recorder of the stereo input's source. */
class Session extends Graph {
    #recorded: Buffer[] = [];
    /** How many bytes the recorder has written, by which a recording begins with a whole frame. */
    #written = 0;
    /** What the last check of the channels heard: how loud each is, and how much of it is each tone. */
    heard: { rms: number; tones: number[] }[] = [];

    override async start(): Promise<string> {
        const why = await super.start();
        if (why) return why;
        this.spawn('pw-record', '--target', '0', '--properties', JSON.stringify({ 'node.name': RECORDER }), '--channels', '2',
            '--rate', String(CAPTURE_RATE), '--format', 's16', '--raw', '-').stdout?.on('data', (chunk: Buffer) => {
            this.#recorded.push(chunk);
            this.#written += chunk.length;
        });
        return (await waitFor(() => this.#ports('-i', RECORDER).length === 2, 10, 0.1)) ? '' : 'pw-record has no ports';
    }

    /** @returns How many ports the stereo input's source has. */
    channels(): number { return this.#ports('-o', STEREO).length; }

    /** @returns The source a program records from that asks for none. */
    defaultSource(): string { return this.run('pactl', 'get-default-source').trim(); }

    /** @returns The sources a PulseAudio program is offered. */
    sources(): string { return this.run('pactl', 'list', 'sources'); }

    /** Link the source to the recorder, where it is there. */
    listen(): void {
        for (const side of ['FL', 'FR']) this.run('pw-link', `${STEREO}:capture_${side}`, `${RECORDER}:input_${side}`);
    }

    /**
     * Record it anew.
     * @param seconds How long.
     * @returns Left and right.
     */
    async record(seconds: number): Promise<Int16Array[]> {
        const frame = 4;
        this.#recorded = [];
        const skipped = (frame - this.#written % frame) % frame;
        await waitFor(() => this.#recorded.reduce((sum, chunk) => sum + chunk.length, 0) >= CAPTURE_RATE * seconds * frame, seconds + 10, 0.1);
        const all = Buffer.concat(this.#recorded).subarray(skipped);
        return [0, 1].map((c) => Int16Array.from({ length: Math.floor(all.length / frame) }, (_, i) => all.readInt16LE(i * frame + c * 2)));
    }

    /** Whether each channel of the stereo input carries its own tone alone, within ten seconds. */
    hears(): Promise<boolean> {
        return waitFor(async () => {
            this.listen();
            this.heard = (await this.record(1.5)).map((samples) => ({ rms: analyze(samples).rms, tones: TONES.map((hz) => analyze(samples, hz).ratio) }));
            return this.heard.every(({ rms, tones }, c) => rms > 100 && tones.every((ratio, i) => (i === c ? ratio > 0.8 : ratio < 0.2)));
        }, 15, 0);
    }

    #ports(which: '-i' | '-o', node: string): string[] {
        return this.run('pw-link', which).split('\n').filter((port) => port.startsWith(`${node}:`));
    }
}

const inPage = (page: Page, script: string): Promise<unknown> => within(page.evaluate(script));
const packet = (page: Page): Promise<Packet | null> => within(page.evaluate<Packet | null>('window.__stereo.packet'));
const sender = (page: Page): Promise<{ codecs: string[]; bitrate?: number } | null> => within(page.evaluate<{ codecs: string[]; bitrate?: number } | null>('window.__sender()'));
const stereoIs = (page: Page, on: boolean): Promise<boolean> => waitFor(async () => (await inPage(page, 'window.__stereo.on')) === on, 20, 0.1);
const released = (page: Page): Promise<unknown> => inPage(page, "window.__stereo.tracks.every((track) => track.readyState === 'ended')");
const setting = (page: Page, settings: string): Promise<unknown> => inPage(page, `window.postMessage({ type: 'settings', settings: ${settings} }, window.location.origin)`);
/** The sidebar's button for the inputs, as it reads while on or off. */
const button = (page: Page, on: boolean): ReturnType<Page['locator']> => page.locator(`button[title="${on ? 'Disable' : 'Enable'} Microphone"]`);
const voicePick = (page: Page): ReturnType<Page['locator']> => page.locator('#audioInputSelect');
const stereoPick = (page: Page): ReturnType<Page['locator']> => page.locator('#audioStereoSelect');

interface Open { page: Page; dialogs: string[]; close: () => Promise<void> }

async function open(url: string, transport: string, client: Client | null): Promise<Open> {
    const executablePath = process.env.E2E_CHROME || undefined;
    const browser = await chromium.launch({
        headless: true, args: [...BROWSER_ARGS, ...(client ? [] : ['--use-fake-device-for-media-stream'])],
        env: { ...process.env, ...client?.env }, ...(executablePath ? { executablePath } : { channel: 'chromium' }),
    });
    const context = await browser.newContext({ viewport: { width: 1280, height: 720 }, permissions: ['microphone'] });
    for (const content of [`window.__SELKIES_STREAMING_MODE__ = '${transport}';`, MIC_JS, STEREO_JS]) await context.addInitScript({ content });
    const page = await context.newPage();
    const dialogs: string[] = [];
    page.on('dialog', (dialog) => {
        dialogs.push(dialog.message());
        void dialog.dismiss();
    });
    await page.goto(`${url}/`, { waitUntil: 'load' });
    await (transport === 'webrtc' ? waitWrVideo(page) : waitWsVideo(page));
    await sidebarOpen(page);
    await openAudioSettings(page, 'default');
    return { page, dialogs, close: () => browser.close() };
}

const env = (more: Record<string, string>): Record<string, string> => ({ SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: 'default', SELKIES_AUDIO_DEVICE_NAME: 'output.monitor', ...more });

/** The value the lists have for the card. */
const card = async (page: Page): Promise<string> => {
    await waitFor(async () => (await stereoPick(page).locator('option', { hasText: 'Card' }).count()) > 0, 10, 0.1);
    return (await stereoPick(page).locator('option', { hasText: 'Card' }).first().getAttribute('value')) ?? '';
};

/** The stereo input as the page packs it, for the socket. */
async function codedByThePage(page: Page, graph: Session, res: Checks, transport: string): Promise<void> {
    res.check('coded in Opus', (await packet(page))?.opus === true, await packet(page));
    // 10 ms are 160 bytes at the server's 128 kbit/s.
    const near = async (): Promise<boolean> => { const { bytes = 0 } = (await packet(page)) ?? {}; return bytes > 80 && bytes < 260; };
    res.check('at the bitrate the server has', await waitFor(near, 5, 0.1), await packet(page));
    res.check('held back by half of the Target Buffer once it has settled', await waitFor(async () => (await packet(page))?.held === 240, 20, 0.2), await packet(page));
    await setting(page, "{ audio_codec: 'pcm' }");
    const plain = transport === 'websockets';
    res.check(plain ? 'uncoded as the sound is' : 'in Opus still, which is all WebTransport carries', (await waitFor(async () => (await packet(page))?.opus === !plain, 5, 0.1)) && (await graph.hears()), { packet: await packet(page), heard: graph.heard });
    await setting(page, "{ audio_codec: 'opus', audio_bitrate: 510000 }");
    res.check('and again in Opus, of another bitrate', (await waitFor(async () => (await packet(page))?.opus === true, 5, 0.1)) && (await graph.hears()), { packet: await packet(page), heard: graph.heard });
}

/** The stereo input as WebRTC's sender has it. */
async function codedByTheBrowser(page: Page, graph: Session, res: Checks): Promise<void> {
    const coded = await sender(page);
    res.check('coded in Opus alone, in stereo', coded?.codecs.length === 1 && coded.codecs[0].includes('audio/opus') && /\bstereo=1/.test(coded.codecs[0]), coded);
    await setting(page, '{ audio_bitrate: 510000 }');
    res.check('and at the bitrate of the sound', (await waitFor(async () => (await sender(page))?.bitrate === 510_000, 5, 0.1)) && (await graph.hears()), { sender: await sender(page), heard: graph.heard });
}

/** Both inputs, each switched on and off. */
async function playedRound(host: Host, client: Client, graph: Session, res: Checks, transport: string): Promise<void> {
    const { url } = await host.start({ label: transport, mode: transport, env: env(graph.env) });
    const { page, dialogs, close } = await open(url, transport, client);
    const webrtc = transport === 'webrtc';
    try {
        res.check('the microphone is on the default device and the stereo input disabled', (await voicePick(page).inputValue()) === 'default' && (await stereoPick(page).inputValue()) === 'disabled');
        const device = await card(page);
        await voicePick(page).selectOption('disabled');
        res.check('with both disabled there is nothing to turn on', await waitFor(async () => (await page.locator('button[title="No input is chosen in the audio settings"]').isDisabled()), 5, 0.1));
        await stereoPick(page).selectOption(device);
        res.check('a device picked with the input off is not captured', (await inPage(page, 'window.__stereo.tracks.length')) === 0 && graph.channels() === 0);

        await button(page, false).click();
        res.check('the stereo input comes on alone', (await stereoIs(page, true)) && !(await waitStatus(page, true, 1)));
        res.check('as a source with two channels', await waitFor(() => graph.channels() === 2, 15, 0.1), graph.channels());
        res.check('which programs are offered as Selkies Stereo', graph.sources().includes('Description: Selkies Stereo'));
        res.check('and carries each channel alone', await graph.hears(), graph.heard);
        res.check('and is what a program records that asks for no source', await waitFor(() => graph.defaultSource() === STEREO, 10, 0.2), graph.defaultSource());
        if (webrtc) await codedByTheBrowser(page, graph, res);
        else await codedByThePage(page, graph, res, transport);

        await voicePick(page).selectOption(device);
        res.check('the microphone comes on beside it, once it has a device', await waitStatus(page, true));
        res.check('and is then what such a program records', await waitFor(() => graph.defaultSource() === VOICE, 10, 0.2), graph.defaultSource());
        res.check('while the stereo input is heard', await graph.hears(), graph.heard);
        // 10 ms are 120 bytes at 96 kbit/s, and 40 at the default 32.
        const voice = (): Promise<unknown> => inPage(page, webrtc ? 'window.__voiceBitrate()' : 'window.__stereo.voice');
        res.check('coded at its most beside sound of 510 kbit/s', await waitFor(async () => Number(await voice()) >= (webrtc ? 96_000 : 80), 5, 0.1), await voice());

        if (!webrtc) {
            await inPage(page, "window.selkiesTransport.close(3001, 'dropped')");
            res.check('it is heard over the next connection', await waitFor(() => graph.hears(), 30, 0), graph.heard);
        }
        await stereoPick(page).selectOption('disabled');
        res.check('disabled, its device is given back and the microphone stays', (await stereoIs(page, false)) && (await released(page)) === true && (await button(page, true).count()) === 1);
        await stereoPick(page).selectOption(device);
        res.check('and comes back as it is picked', (await stereoIs(page, true)) && (await graph.hears()), graph.heard);
        await button(page, true).click();
        res.check('the button turns both off', (await stereoIs(page, false)) && (await waitStatus(page, false)) && (await released(page)) === true);
        res.check('and the source stays, for what records from it', graph.channels() === 2, graph.channels());

        await page.reload({ waitUntil: 'load' });
        await (webrtc ? waitWrVideo(page) : waitWsVideo(page));
        await sidebarOpen(page);
        await openAudioSettings(page, 'default');
        res.check('the picks are kept', (await waitFor(async () => (await stereoPick(page).inputValue()) === device, 10, 0.1)) && (await voicePick(page).inputValue()) === device);
        await button(page, false).click();
        res.check('and used', (await stereoIs(page, true)) && (await waitStatus(page, true)) && (await graph.hears()), graph.heard);
        res.check('nothing was said to have failed', dialogs.length === 0, dialogs);
    } finally {
        await close();
        await host.stop();
    }
}

/** A session that offers no stereo input. */
async function withoutRound(host: Host, res: Checks, transport: string, more: Record<string, string>): Promise<void> {
    const { url } = await host.start({ label: `${transport}-without`, mode: transport, env: env(more) });
    const { page, close } = await open(url, transport, null);
    try {
        res.check('the microphone is the one input offered', (await waitFor(async () => (await voicePick(page).count()) === 1, 10, 0.1)) && (await stereoPick(page).count()) === 0);
        await inPage(page, "window.postMessage({ type: 'audioDeviceSelected', context: 'stereo', deviceId: 'default' }, window.location.origin)");
        await button(page, false).click();
        res.check('and all that comes on, whatever a page asks for', (await waitStatus(page, true)) && (await inPage(page, 'window.__stereo.tracks.length')) === 0);
    } finally {
        await close();
        await host.stop();
    }
}

for (const transport of ['websockets', 'webtransport', 'webrtc']) {
    test(transport, async () => {
        const res = new Checks(`stereo-input-${transport}`);
        const host = new Host(suiteOf(import.meta.filename));
        const [client, graph] = [new Client(), new Session()];
        try {
            const why = (await client.start()) || (await graph.start());
            if (why) {
                res.skip('the source in the session', why);
            } else {
                await playedRound(host, client, graph, res, transport);
            }
            await withoutRound(host, res, transport, { ...(why ? {} : graph.env), SELKIES_STEREO_INPUT_ENABLED: 'false' });
        } finally {
            graph.stop();
            client.stop();
            await host.close();
        }
        res.finish();
    });
}
