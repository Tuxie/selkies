/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The client's sound card, handed to the session for a DAW.
 *
 * With `daw_input_enabled` on, the page captures the device picked for it as it
 * is: every channel the browser gives, uncompressed, with none of the voice
 * processing a microphone gets. It shares nothing with the microphone, so both
 * can be on at once, on one device or two.
 *
 * An AudioWorklet writes each captured block as the `0x0A` message the server
 * takes (`crates/pcmflux/src/daw/packet.rs`) and posts it straight to the
 * socket's worker, so a page that is busy delays none. Silence is sent too,
 * since the server keeps time by what comes. Each message says where in the
 * capture it belongs, which keeps a gap as long as it was, and how much sound
 * the server is to hold back at the least (`daw_input_buffer`).
 *
 * A connection that ends leaves the capture running, and the next one is given
 * it with its first message marked as a beginning. Where the browser gives no
 * capture, the setting goes off until the user turns it on, on later pages too.
 * It also goes off where the session has no DAW input (`DAW_INPUT_DISABLED`)
 * and as the device goes, but the next page tries again.
 *
 * A second display's page is the same browser, which would play everything
 * twice, and the server takes no viewer's input. Neither captures, however the
 * setting comes to be on there.
 * @module
 */
import { DAW_INPUT_BUFFER_SPEC, DAW_INPUT_ENABLED_SPEC, resolveString, type ServerSettingEntry } from './conditional-settings.ts';
import { errorMessage, hasFields } from './narrow.ts';
import { createSettingToggle, type SettingToggle, type StoredPicks } from './setting-toggle.ts';
import { isCaptureRefusal } from './util.ts';

/** The dashboard messages that pick the settings. */
const PICK = 'setDawInput';
const PICK_BUFFER = 'setDawInputBuffer';
const PICK_DEVICE = 'setDawInputDevice';
const PICK_PACKET = 'setDawInputPacket';
/** Where the page keeps the device and the packet size picked, neither of which is a setting of the server's. */
export const DAW_INPUT_DEVICE_KEY = 'daw_input_device';
export const DAW_INPUT_PACKET_KEY = 'daw_input_packet';
/** The rate of everything sent. */
export const DAW_INPUT_RATE = 48000;
/** The packet sizes a page can pick, in samples. The last is the block every engine captures in. */
export const DAW_INPUT_PACKETS = [32, 64, 96, 128];
const DEFAULT_PACKET = 128;
/** The most channels a message carries. */
const MAX_CHANNELS = 32;
/** Why there is no capture where the session has no DAW input. */
const ABSENT = 'the session has no DAW input';
/** Why there is none where the device picked is not connected. */
const MISSING = 'the chosen device is not connected';
/** What the browser may need before it lets a context run. */
const GESTURES = ['pointerdown', 'keydown'];

/**
 * Whether the browser captures in other blocks than 128 samples where it is
 * asked to.
 */
export const dawInputPacketSelectable = (): boolean =>
  typeof BaseAudioContext !== 'undefined' && 'renderQuantumSize' in BaseAudioContext.prototype;

/**
 * The packet size a stored pick stands for.
 * @param stored The pick as stored, or null for none.
 * @returns The size in samples.
 */
export function dawInputPacket(stored: string | null): number {
  const packet = Number(stored);
  return dawInputPacketSelectable() && DAW_INPUT_PACKETS.includes(packet) ? packet : DEFAULT_PACKET;
}

/**
 * Source of the capture's AudioWorklet. The message is twelve bytes ahead of
 * the samples, so those lie where a Float32Array can be laid over them; every
 * engine's machine is little-endian, as the message is.
 */
export const dawWorkletCode = `
class DawCapture extends AudioWorkletProcessor {
  constructor({ processorOptions }) {
    super();
    this.buffer = processorOptions.buffer;
    this.channels = 0;
    this.line = null;
    this.first = true;
    this.ended = false;
    this.port.onmessage = ({ data }) => {
      if (data.type === 'end') this.ended = true;
      if (data.type === 'buffer') this.buffer = data.buffer;
      if (data.type === 'line') { this.line = data.line; this.first = true; }
    };
  }
  process([input]) {
    if (this.ended) return false;
    const channels = Math.min(input.length, ${MAX_CHANNELS});
    if (channels === 0) return true;
    const frames = input[0].length;
    if (channels !== this.channels) {
      this.channels = channels;
      this.first = true;
      this.port.postMessage({ channels, frames });
    }
    if (!this.line) return true;
    const message = new ArrayBuffer(12 + 4 * channels * frames);
    const header = new DataView(message);
    header.setUint8(0, 0x0A);
    header.setUint8(2, channels);
    header.setUint8(3, this.first ? 1 : 0);
    header.setUint32(4, this.buffer, true);
    header.setUint32(8, currentFrame, true);
    const samples = new Float32Array(message, 12);
    for (let c = 0; c < channels; c++) {
      const channel = input[c];
      for (let f = 0, at = c; f < frames; f++, at += channels) samples[at] = channel[f];
    }
    this.line.postMessage(message, [message]);
    this.first = false;
    return true;
  }
}
registerProcessor('daw-capture', DawCapture);
`;

/** What the page captures. */
export interface DawCapture {
  channels: number;
  /** The packet size, in samples. */
  packet: number;
  /** The device's own rate, from which the browser converts, or null where it does not say. */
  rate: number | null;
}

/** Whether what the core says it captures is a capture, rather than the null of none. */
export const isDawCapture = (value: unknown): value is DawCapture =>
  hasFields(value, { channels: 'number', packet: 'number', rate: ['number', 'null'] });

/** A core's hold on the DAW input, with the `daw_input_enabled` setting. */
export interface DawInput extends SettingToggle {
  /** What is being captured, or null for nothing. */
  capture: () => DawCapture | null;
  /** Takes the server's word that the session has no DAW input. */
  unavailable: () => void;
  /** Tells that the server has said what the page may do, on which it depends whether it plays. */
  permitted: () => void;
  /** Tells that the connection is gone. */
  disconnected: () => void;
  /** Gives the device back as the core is torn down or its session ends for good, and leaves the user's pick. */
  close: () => void;
}

/** The core's side of the DAW input. */
export interface DawInputIO extends StoredPicks {
  /** Persists a pick that is no switch. */
  storeText: (key: string, value: string) => void;
  /** Whether the page is one that plays it: the primary display's, and no viewer's. */
  plays: () => boolean;
  /** Hands the socket's worker the line the messages come down. */
  connect: (line: MessagePort) => void;
  /** Makes the URL a worklet module is loaded from. */
  moduleURL: (code: string) => string;
  /** Closes a context together with its worklet node. */
  closeContext: (context: AudioContext, node: AudioWorkletNode | null) => Promise<void>;
  /** Called as what is captured changes. */
  changed: () => void;
  /** Called with why there is no capture, where the user has just asked for one. */
  failed: (reason: string) => void;
}

/** One capture, and what there is of it so far. */
interface Hold {
  stream?: MediaStream;
  context?: AudioContext;
  node?: AudioWorkletNode;
  captured?: DawCapture;
}

/**
 * The DAW input of one page, captured while the setting is on.
 * @param io The core's side.
 * @returns The hold.
 */
export function createDawInput(io: DawInputIO): DawInput {
  const setting = createSettingToggle(DAW_INPUT_ENABLED_SPEC, PICK, io, apply);
  let hold: Hold | null = null;
  let refused = false;
  let connected = false;
  /** Whether the server has said that the session has no DAW input, which it does once a connection. */
  let absent = false;
  /** Whether the user asked for the capture on this page, and so is told why there is none. */
  let asked = false;
  let buffer = Number(DAW_INPUT_BUFFER_SPEC.fallback);

  /** Has the capture send to the connection there is, or to none. */
  function route({ node }: Hold): void {
    if (!node) return;
    if (!connected) {
      node.port.postMessage({ type: 'line', line: null });
      return;
    }
    const { port1, port2 } = new MessageChannel();
    node.port.postMessage({ type: 'line', line: port1 }, [port1]);
    io.connect(port2);
  }

  function wake(): void {
    const context = hold?.context;
    if (context && context.state !== 'running') void context.resume().catch(() => { /* closed meanwhile */ });
  }

  async function take(): Promise<void> {
    const mine: Hold = {};
    hold = mine;
    const device = io.readStored(DAW_INPUT_DEVICE_KEY);
    const packet = dawInputPacket(io.readStored(DAW_INPUT_PACKET_KEY));
    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        audio: {
          // Insisted on: another device in its place would be heard in a recording.
          deviceId: device ? { exact: device } : undefined,
          echoCancellation: false,
          noiseSuppression: false,
          autoGainControl: false,
          channelCount: { ideal: MAX_CHANNELS },
          sampleRate: { ideal: DAW_INPUT_RATE },
          latency: { ideal: 0 },
        },
      });
      if (hold !== mine) {
        stopTracks(stream);
        return;
      }
      mine.stream = stream;
      for (const track of stream.getAudioTracks()) {
        track.addEventListener('ended', () => { if (hold === mine) giveUp('the device is gone', false); });
      }
      const context = new AudioContext({
        latencyHint: 0,
        sampleRate: DAW_INPUT_RATE,
        ...(packet === DEFAULT_PACKET ? {} : { renderSizeHint: packet }),
      });
      mine.context = context;
      await context.audioWorklet.addModule(io.moduleURL(dawWorkletCode));
      if (hold !== mine) return;
      const node = new AudioWorkletNode(context, 'daw-capture', {
        numberOfOutputs: 0,
        channelInterpretation: 'discrete',
        processorOptions: { buffer },
      });
      node.port.onmessage = ({ data }: MessageEvent<{ channels: number; frames: number }>): void => {
        if (hold !== mine) return;
        mine.captured = { channels: data.channels, packet: data.frames, rate: stream.getAudioTracks().at(0)?.getSettings().sampleRate ?? null };
        io.changed();
      };
      context.createMediaStreamSource(stream).connect(node);
      mine.node = node;
      route(mine);
      wake();
    } catch (err) {
      if (hold !== mine) return;
      if (isCaptureRefusal(err)) io.store(DAW_INPUT_ENABLED_SPEC.storageKey, false);
      // Only the device is insisted on, and the browser's own error need not have a message.
      giveUp(hasFields(err, { name: 'string' }) && err.name === 'OverconstrainedError' ? MISSING : errorMessage(err), asked);
    }
  }

  function release(): void {
    const old = hold;
    if (!old) return;
    hold = null;
    if (old.stream) stopTracks(old.stream);
    if (old.context) void io.closeContext(old.context, old.node ?? null);
    io.changed();
  }

  /** Captures or stops, as the setting says. */
  function apply(): void {
    if (setting.on() && io.plays()) {
      if (hold || refused) return;
      if (absent) giveUp(ABSENT, asked);
      else void take();
    } else {
      release();
    }
  }

  function turnOff(): void {
    setting.push({ [DAW_INPUT_ENABLED_SPEC.serverKey]: false });
  }

  function giveUp(reason: string, tell: boolean): void {
    console.warn(`No DAW input: ${reason}`);
    asked = false;
    refused = true;
    turnOff();
    if (tell) io.failed(reason);
  }

  function restart(): void {
    if (!hold) return;
    release();
    asked = true;
    apply();
  }

  /** Takes a pick of the device, the packet size, or the buffer; false for a message that is none of them. */
  function pickText(type: string | undefined, value: unknown): boolean {
    if (type !== PICK_BUFFER && type !== PICK_DEVICE && type !== PICK_PACKET) return false;
    if (typeof value !== 'string') {
      console.warn(`Invalid value received for ${type}:`, value);
    } else if (type === PICK_BUFFER) {
      io.storeText(DAW_INPUT_BUFFER_SPEC.storageKey, value);
      setBuffer(value);
    } else {
      io.storeText(type === PICK_DEVICE ? DAW_INPUT_DEVICE_KEY : DAW_INPUT_PACKET_KEY, value);
      restart();
    }
    return true;
  }

  function setBuffer(value: string): void {
    buffer = Number(value);
    hold?.node?.port.postMessage({ type: 'buffer', buffer });
  }

  for (const type of GESTURES) window.addEventListener(type, wake, { capture: true, passive: true });

  return {
    on: setting.on,
    pick: (type, value) => {
      if (pickText(type, value)) return true;
      // Tried again after a refusal, though the setting may have been on all along.
      if (type === PICK && value === true) {
        refused = false;
        asked = true;
      }
      if (!setting.pick(type, value)) return false;
      apply();
      return true;
    },
    push: setting.push,
    resolve: (serverSettings: Record<string, ServerSettingEntry>) => {
      setBuffer(resolveString(DAW_INPUT_BUFFER_SPEC, serverSettings, { allowedDawInputBuffer: serverSettings.daw_input_buffer?.allowed }, io.readStored));
      if (!connected) {
        connected = true;
        absent = false;
        if (hold) route(hold);
      }
      setting.resolve(serverSettings);
    },
    capture: () => hold?.captured ?? null,
    unavailable: () => {
      absent = true;
      if (hold) giveUp(ABSENT, asked);
    },
    permitted: apply,
    disconnected: () => {
      connected = false;
      if (hold) route(hold);
    },
    close: () => {
      connected = false;
      turnOff();
    },
  };
}

function stopTracks(stream: MediaStream): void {
  for (const track of stream.getTracks()) track.stop();
}
