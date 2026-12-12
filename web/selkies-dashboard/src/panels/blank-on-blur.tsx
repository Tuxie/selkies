/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Blank on blur: while the page's window lacks focus, the Selkies mark on
 * black covers the whole page, so what the browser keeps of a page it stops
 * rendering (a tab thumbnail, the frame shown on return before the page draws
 * again) is that rather than the desktop as it was when left. The mark is
 * inline SVG already in the page while hidden, so it has no image left to load
 * or decode when the window loses focus. The overlay is shown in the `blur`
 * handler itself, by a style change rather than a React render, so the
 * window's next frame already carries it while the window still shows. It
 * passes pointer events through, so the click that refocuses the window
 * reaches the stream. `blur` blanks without asking `document.hasFocus()`,
 * whose answer during the event browsers do not agree on (focus moving into
 * one of the page's own iframes blanks too); `focus` and a page shown again
 * unblank where the document has focus. A browser preference, kept under the
 * prefixed `blank_on_blur` key, off unless chosen.
 * @module
 */
import * as React from "react";
import { createPortal } from "react-dom";
import { SelkiesLogo } from "@/components/logo";
import { useBlankOnBlur } from "@/state/blank-on-blur";

/**
 * The overlay, whose one row is the page's upper 16:9 part: all a browser's tab
 * thumbnail shows of a taller page. `display` is the focus listeners' to change,
 * so it stays the same here in every render.
 */
const OVERLAY_STYLE: React.CSSProperties = {
  position: "fixed", inset: 0, background: "#000", zIndex: 2147483647,
  pointerEvents: "none", display: "none", placeItems: "center",
  gridTemplateRows: "min(100vh, 56.25vw)",
};

/** The mark's own bounds in its 460-unit canvas, whose margins would leave it smaller and off center. */
const LOGO_BOUNDS = "4.9 50.1 451.1 342.9";

/** The mark takes 90% of that row's height, which leaves it narrower than the page at any size. */
const LOGO_STYLE: React.CSSProperties = { width: "100%", height: "min(90vh, 50.625vw)" };

/** The overlay and its focus listeners, while the pick is on. */
export function BlankOnBlur() {
  const on = useBlankOnBlur();
  const ref = React.useRef<HTMLDivElement>(null);
  React.useEffect(() => {
    const overlay = ref.current;
    if (!on || !overlay) return;
    const blank = (): void => { overlay.style.display = "grid"; };
    const update = (): void => {
      if (document.hasFocus()) overlay.style.display = "none";
      else blank();
    };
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
    };
  }, [on]);
  if (!on) return null;
  return createPortal(
    <div ref={ref} id="blank-on-blur" aria-hidden="true" style={OVERLAY_STYLE}>
      <SelkiesLogo viewBox={LOGO_BOUNDS} style={LOGO_STYLE} />
    </div>,
    document.body,
  );
}
