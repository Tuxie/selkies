/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a page captures the client's sound input for, one at a time: `voice`,
 * the microphone, or `daw`, the DAW input (lib/daw-capture.ts). The user's pick
 * is kept in the browser and counts while the session offers it. The cores and
 * the dashboards decide it here alike.
 * @module
 */
import type { ServerSettingEntry } from './conditional-settings.ts';

export type AudioInputMode = 'voice' | 'daw';

/** The dashboard message that picks the mode. */
export const PICK_AUDIO_INPUT_MODE = 'setAudioInputMode';
/** Where the page keeps the mode picked, and the device picked for every mode. */
export const AUDIO_INPUT_MODE_KEY = 'audio_input_mode';
export const AUDIO_INPUT_DEVICE_KEY = 'audio_input_device';

/** Whether a value names a mode. */
export const isAudioInputMode = (value: unknown): value is AudioInputMode => value === 'voice' || value === 'daw';

const lockedOff = (entry: ServerSettingEntry | undefined): boolean => entry?.value === false && entry.locked === true;

/**
 * The modes a session offers, the one a page starts in first.
 * @param settings The `server_settings` payload, or null before it came.
 * @param carriesDaw Whether the page is one that plays the DAW input: the
 *     primary display's, over a transport that carries it.
 * @returns None where the server has both locked off.
 */
export function audioInputModes(settings: Record<string, ServerSettingEntry> | null, carriesDaw: boolean): AudioInputMode[] {
  const modes: AudioInputMode[] = [];
  if (!lockedOff(settings?.microphone_enabled)) modes.push('voice');
  // As the server decides it (`DawInput::from_settings`). An older one has no such setting, and takes no DAW input.
  const daw = settings?.daw_input_enabled;
  if (carriesDaw && daw && settings.audio_enabled?.value !== false
    && (daw.value === true || !(daw.locked || lockedOff(settings.microphone_enabled)))) modes.push('daw');
  return modes;
}

/**
 * The mode a page is in.
 * @param stored The pick as stored, or null for none.
 * @param modes The modes the session offers.
 * @returns The pick where it is offered, else the first that is.
 */
export function audioInputMode(stored: string | null, modes: readonly AudioInputMode[]): AudioInputMode {
  return modes.find((mode) => mode === stored) ?? modes.at(0) ?? 'voice';
}
