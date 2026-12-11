/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Blank on blur: while the page's window lacks focus, a black overlay covers
 * the whole page, so what the browser keeps of a page it stops rendering (a
 * tab thumbnail, the frame shown on return before the page draws again) is
 * black rather than the desktop as it was when left. The overlay is shown in
 * the `blur` handler itself, by a style change rather than a React render, so
 * the window's next frame already carries it while the window still shows.
 * It passes pointer events through, so the click that refocuses the window
 * reaches the stream. `blur` blanks without asking `document.hasFocus()`,
 * whose answer during the event browsers do not agree on (focus moving into
 * one of the page's own iframes blanks too); `focus` and a page shown again
 * unblank where the document has focus. A browser preference, kept
 * under the prefixed `blank_on_blur` key, off unless chosen.
 * @module
 */
import * as React from "react";
import { useBlankOnBlur } from "@/state/blank-on-blur";

/** The overlay and its focus listeners, while the pick is on. Renders nothing itself. */
export function BlankOnBlur() {
  const on = useBlankOnBlur();
  React.useEffect(() => {
    if (!on) return;
    const overlay = document.createElement("div");
    overlay.id = "blank-on-blur";
    overlay.setAttribute("aria-hidden", "true");
    Object.assign(overlay.style, {
      position: "fixed", inset: "0", background: "#000", zIndex: "2147483647",
      pointerEvents: "none", display: "none",
    });
    document.body.appendChild(overlay);
    const update = (): void => {
      overlay.style.display = document.hasFocus() ? "none" : "block";
    };
    const blank = (): void => { overlay.style.display = "block"; };
    window.addEventListener("blur", blank);
    window.addEventListener("focus", update);
    window.addEventListener("pagehide", blank);
    window.addEventListener("pageshow", update);
    document.addEventListener("visibilitychange", update);
    update();
    return () => {
      window.removeEventListener("blur", blank);
      window.removeEventListener("focus", update);
      window.removeEventListener("pagehide", blank);
      window.removeEventListener("pageshow", update);
      document.removeEventListener("visibilitychange", update);
      overlay.remove();
    };
  }, [on]);
  return null;
}
