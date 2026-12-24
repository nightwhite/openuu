import { cleanup, signal, type GestureResponderEvent, type TouchPoint } from "nsh";
import { Haptics } from "nsh/mobile";
import type { PointerMode } from "../../state/prefs";
import { clickMouseButton, cursor, moveCursor, sendWheelDelta } from "../../state/sessionStore";

/** How far a finger may wander and still be a tap or a hold. */
const SLOP = 8;
const HOLD_MS = 450;
/** A second tap this soon and this near lands where the first did, so the Mac sees a double click. */
const DOUBLE_MS = 350;
const DOUBLE_SLOP = 28;
const TRACKPAD_SPEED = 1.35;
const TWO_FINGER_TAP_MS = 400;
/** The local pointer leaves once the Mac's own has caught up. */
const POINTER_MS = 1_200;

interface Point { x: number; y: number }
export interface Box extends Point { width: number; height: number }

/** Where a picture of this size sits, centered and whole, in the room it has. */
export function fit(room: { width: number; height: number }, picture: { width: number; height: number } | null): Box {
  if (!picture || !room.width || !room.height) return { x: 0, y: 0, width: room.width, height: room.height };
  const scale = Math.min(room.width / picture.width, room.height / picture.height);
  const width = picture.width * scale;
  const height = picture.height * scale;
  return { x: (room.width - width) / 2, y: (room.height - height) / 2, width, height };
}

/**
 * Turns fingers into what a mouse does.
 *
 * | fingers              | direct                | trackpad          |
 * | -------------------- | --------------------- | ----------------- |
 * | tap                  | click under it        | click the pointer |
 * | one moves            | scroll                | move the pointer  |
 * | two move             | scroll                | scroll            |
 * | two tap, or one held | right click           | right click       |
 * | one held, then moved | drag                  | drag              |
 *
 * A mouse, a trackpad or a pen on an iPad already points, so its button is the Mac's button.
 */
export function createGestures(options: {
  enabled: () => boolean;
  mode: () => PointerMode;
  picture: () => Box;
  /** Mac points in one point of the picture, so content follows the finger. */
  zoom: () => number;
}) {
  let phase: "idle" | "press" | "move" | "scroll" | "two" | "held" | "drag" | "mouse" | "done" = "idle";
  let precise = false;
  let start: Point = { x: 0, y: 0 };
  let last: Point = start;
  let startedAt = 0;
  let moved = false;
  let tapped: (Point & { at: number }) | null = null;
  let speed: Point = { x: 0, y: 0 };
  let sampledAt = 0;
  let holdTimer: ReturnType<typeof setTimeout> | undefined;
  let glideTimer: ReturnType<typeof setTimeout> | undefined;
  let pointerTimer: ReturnType<typeof setTimeout> | undefined;
  const pointer = signal<"hidden" | "shown" | "held">("hidden");

  function show(next: "shown" | "held") {
    clearTimeout(pointerTimer);
    pointer.set(next);
    if (next === "shown") pointerTimer = setTimeout(() => pointer.set("hidden"), POINTER_MS);
  }

  function pointAt(p: Point) {
    const box = options.picture();
    if (!box.width || !box.height) return;
    moveCursor((p.x - box.x) / box.width, (p.y - box.y) / box.height);
    if (!precise) show(phase === "held" || phase === "drag" ? "held" : "shown");
  }

  function pushBy(dx: number, dy: number) {
    const box = options.picture();
    if (!box.width || !box.height) return;
    const { x, y } = cursor();
    moveCursor(x + dx * TRACKPAD_SPEED / box.width, y + dy * TRACKPAD_SPEED / box.height);
    show(phase === "held" || phase === "drag" ? "held" : "shown");
  }

  function scrollBy(dx: number, dy: number) {
    const zoom = options.zoom();
    if (dx || dy) sendWheelDelta(dx * zoom, dy * zoom);
  }

  function follow(p: Point) {
    const now = Date.now();
    const elapsed = Math.max(1, now - sampledAt);
    const dx = p.x - last.x;
    const dy = p.y - last.y;
    speed = { x: speed.x * 0.4 + (dx / elapsed) * 0.6, y: speed.y * 0.4 + (dy / elapsed) * 0.6 };
    sampledAt = now;
    last = p;
    scrollBy(dx, dy);
  }

  /** Keeps scrolling after a flick, slowing down, as a trackpad does. */
  function glide() {
    if (Date.now() - sampledAt > 60 || Math.hypot(speed.x, speed.y) < 0.25) return;
    const step = () => {
      speed = { x: speed.x * 0.95, y: speed.y * 0.95 };
      if (Math.hypot(speed.x, speed.y) < 0.03 || !options.enabled()) return;
      scrollBy(speed.x * 16, speed.y * 16);
      glideTimer = setTimeout(step, 16);
    };
    glideTimer = setTimeout(step, 16);
  }

  function release() {
    clearTimeout(holdTimer);
    if (phase === "drag") clickMouseButton("left", false);
    if (phase !== "idle" && !precise) show("shown");
  }

  function hold() {
    if (phase !== "press") return;
    phase = "held";
    show("held");
    Haptics.impact("medium");
  }

  /** The fingers that went down on the picture. One on the toolbar is not part of the gesture. */
  const fingers = (e: GestureResponderEvent) => e.touches.filter((touch) => touch.target === e.target);
  const at = (touch: TouchPoint): Point => ({ x: touch.locationX, y: touch.locationY });
  const middle = (touches: TouchPoint[]): Point => ({
    x: (touches[0].locationX + touches[1].locationX) / 2, y: (touches[0].locationY + touches[1].locationY) / 2,
  });

  cleanup(() => {
    release();
    clearTimeout(glideTimer);
    clearTimeout(pointerTimer);
  });

  return {
    pointer,

    onTouchStart(e: GestureResponderEvent) {
      clearTimeout(glideTimer);
      if (!options.enabled() || phase === "mouse") return;
      const down = fingers(e);
      if (down.length === 1) {
        const p = at(down[0]);
        precise = down[0].pointerType === "pen";
        start = last = p;
        startedAt = sampledAt = Date.now();
        speed = { x: 0, y: 0 };
        if (precise) {
          phase = "drag";
          pointAt(p);
          clickMouseButton("left", true);
          return;
        }
        phase = "press";
        if (options.mode() === "direct") {
          const again = tapped && startedAt - tapped.at < DOUBLE_MS && Math.hypot(tapped.x - p.x, tapped.y - p.y) < DOUBLE_SLOP;
          pointAt(again ? tapped! : p);
        } else {
          show("shown");
        }
        holdTimer = setTimeout(hold, HOLD_MS);
      } else if (down.length === 2 && ["idle", "press", "move", "scroll"].includes(phase)) {
        // Two fingers can land in the same event, with no first one before.
        clearTimeout(holdTimer);
        moved = phase === "move" || phase === "scroll";
        phase = "two";
        start = last = middle(down);
        startedAt = sampledAt = Date.now();
        speed = { x: 0, y: 0 };
      } else if (phase !== "held" && phase !== "drag") {
        clearTimeout(holdTimer);
        phase = "done";
      }
    },

    onTouchMove(e: GestureResponderEvent) {
      if (!options.enabled()) return;
      const down = fingers(e);
      if (!down.length) return;
      if (phase === "two") {
        if (down.length < 2) return;
        const p = middle(down);
        if (!moved && Math.hypot(p.x - start.x, p.y - start.y) < SLOP) return;
        if (!moved) last = start;
        moved = true;
        follow(p);
        return;
      }
      const p = at(down[0]);
      const far = Math.hypot(p.x - start.x, p.y - start.y) >= SLOP;
      if (phase === "press" && far) {
        clearTimeout(holdTimer);
        phase = options.mode() === "direct" ? "scroll" : "move";
        tapped = null;
        // `last` and `sampledAt` stay at the touch: the travel before SLOP is real movement, and a single
        // move past SLOP must still produce it.
      } else if (phase === "held" && far) {
        clickMouseButton("left", true);
        phase = "drag";
      }
      if (phase === "scroll") follow(p);
      if (phase === "move" || (phase === "drag" && !precise && options.mode() === "trackpad")) {
        pushBy(p.x - last.x, p.y - last.y);
        last = p;
      } else if (phase === "drag") {
        pointAt(p);
      }
    },

    onTouchEnd(e: GestureResponderEvent) {
      if (phase === "mouse") return;
      const left = fingers(e).length;
      if (phase === "two") {
        if (left) return;
        if (moved) glide();
        else if (Date.now() - startedAt < TWO_FINGER_TAP_MS) clickMouseButton("right");
        phase = "idle";
        return;
      }
      if (left && phase !== "idle") return;
      clearTimeout(holdTimer);
      if (phase === "press") {
        clickMouseButton("left");
        const box = options.picture();
        tapped = { x: box.x + cursor().x * box.width, y: box.y + cursor().y * box.height, at: Date.now() };
      } else if (phase === "held") {
        clickMouseButton("right");
      } else if (phase === "scroll") {
        glide();
      }
      release();
      phase = "idle";
    },

    onTouchCancel() {
      if (phase === "mouse") return;
      release();
      phase = "idle";
    },

    /** A mouse wheel or a trackpad. `leaving` is how fast it still moved, in points a second, as the fingers left. */
    onScroll(dx: number, dy: number, leaving?: Point) {
      clearTimeout(glideTimer);
      if (!options.enabled()) return;
      scrollBy(dx, dy);
      if (!leaving) return;
      speed = { x: leaving.x / 1_000, y: leaving.y / 1_000 };
      sampledAt = Date.now();
      glide();
    },

    /**
     * Where a mouse or a trackpad points and, when one of its buttons goes down or up, which. UIKit also reports a
     * button as a finger, just before or after this, so while one is down fingers count for nothing.
     */
    onMouse(p: Point, button?: "left" | "right", down = false) {
      if (button && down) {
        if (!options.enabled()) return;
        clearTimeout(glideTimer);
        clearTimeout(holdTimer);
        phase = "mouse";
        tapped = null;
        pointer.set("hidden");
      } else if (phase !== "mouse" && (button || phase !== "idle" || !options.enabled())) {
        return;
      }
      precise = true;
      pointAt(p);
      if (!button) return;
      clickMouseButton(button, down);
      if (!down) phase = "idle";
    },
  };
}
