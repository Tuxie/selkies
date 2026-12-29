/**
 * The names the page and the dashboard share for the devices of the two sound
 * inputs, the microphone and the stereo input, and how both cores capture
 * them: lib/sound-input.ts over the socket, lib/webrtc.ts on a track.
 * @module
 */

import { errorMessage, errorName } from './narrow.ts';

/** What a device list has for no device. */
export const INPUT_DISABLED = 'disabled';
/** The stored pick of the microphone's device. */
export const VOICE_DEVICE_KEY = 'audio_input_device';
/** The stored pick of the stereo input's device. */
export const STEREO_DEVICE_KEY = 'stereo_input_device';

/** The rate the inputs are captured and sent at, in Hz. */
export const INPUT_RATE = 48000;

/**
 * The microphone's bitrate: a quarter of the session's sound, as one channel of
 * speech needs less, between 32 and 96 kbit/s.
 * @param audioBitrate The session's, in bits per second.
 * @returns In bits per second.
 */
export const voiceBitrate = (audioBitrate: number): number => Math.min(96000, Math.max(32000, Math.round(audioBitrate / 4)));

/**
 * What the browser is asked for an input: one channel with its processing for
 * a voice, or two as the device has them, with none.
 * @param stereo Whether for the stereo input.
 * @param device The device, which is insisted on, or 'default'.
 * @returns The constraints.
 */
export const inputConstraints = (stereo: boolean, device: string): MediaTrackConstraints => ({
  deviceId: device === 'default' ? undefined : { exact: device },
  echoCancellation: !stereo,
  noiseSuppression: !stereo,
  autoGainControl: !stereo,
  channelCount: { ideal: stereo ? 2 : 1 },
  sampleRate: { ideal: INPUT_RATE },
});

/**
 * Why the stereo input could not be captured, in words for the user.
 * @param err What the browser threw. Its own error need not have a message, and
 *   only the device is insisted on.
 * @returns
 */
export const stereoFailure = (err: unknown): string => (errorName(err) === 'OverconstrainedError'
  ? 'the chosen device is not connected' : errorMessage(err));
