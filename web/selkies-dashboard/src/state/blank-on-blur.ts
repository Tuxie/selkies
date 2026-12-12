/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The blank-on-blur pick (`panels/blank-on-blur.tsx`): a browser preference
 * under the prefixed `blank_on_blur` key, off unless chosen, shared by the
 * settings switch and the overlay.
 * @module
 */
import * as React from "react";
import { getPrefixedKey, storedBool } from "@/utils";

const KEY = "blank_on_blur";
const listeners = new Set<() => void>();
let enabled = storedBool(KEY, false);

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

function snapshot(): boolean {
  return enabled;
}

/** Turns the blanking on or off and stores the pick. */
export function setBlankOnBlur(value: boolean): void {
  enabled = value;
  localStorage.setItem(getPrefixedKey(KEY), String(value));
  listeners.forEach((listener) => listener());
}

/** The current pick, following later changes. */
export function useBlankOnBlur(): boolean {
  return React.useSyncExternalStore(subscribe, snapshot);
}
