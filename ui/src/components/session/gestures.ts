import { cleanup, effect, signal, untracked, type GestureResponderEvent, type Signal, type TouchPoint } from "nsh";
import { Haptics } from "nsh/mobile";
import type { PointerMode } from "../../state/prefs";
import { activeSession, clickMouseButton, cursor, moveCursor, sendWheelDelta } from "../../state/sessionStore";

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

type Phase = "idle" | "press" | "move" | "scroll" | "two" | "held" | "drag" | "mouse" | "done";

interface GestureEngine {
  options: {
    enabled: () => boolean;
    mode: () => PointerMode;
    picture: () => Box;
    zoom: () => number;
  };
  phase: Phase;
  precise: boolean;
  start: Point;
  last: Point;
  startedAt: number;
  moved: boolean;
  tapped: (Point & { at: number }) | null;
  speed: Point;
  sampledAt: number;
  holdTimer: ReturnType<typeof setTimeout> | undefined;
  glideTimer: ReturnType<typeof setTimeout> | undefined;
  pointerTimer: ReturnType<typeof setTimeout> | undefined;
  pointer: Signal<"hidden" | "shown" | "held">;
  mouseButtons: Set<"left" | "right">;
}

/** Where a picture of this size sits, centered and whole, in the room it has. */
export function fit(room: { width: number; height: number }, picture: { width: number; height: number } | null): Box {
  if (!picture || !room.width || !room.height) return { x: 0, y: 0, width: room.width, height: room.height };
  const scale = Math.min(room.width / picture.width, room.height / picture.height);
  const width = picture.width * scale;
  const height = picture.height * scale;
  return { x: (room.width - width) / 2, y: (room.height - height) / 2, width, height };
}

function showPointer(g: GestureEngine, next: "shown" | "held"): void {
  clearTimeout(g.pointerTimer);
  g.pointer.set(next);
  if (next === "shown") g.pointerTimer = setTimeout(() => g.pointer.set("hidden"), POINTER_MS);
}

function pointAt(g: GestureEngine, p: Point): void {
  const box = g.options.picture();
  if (!box.width || !box.height) return;
  moveCursor((p.x - box.x) / box.width, (p.y - box.y) / box.height);
  if (!g.precise) showPointer(g, g.phase === "held" || g.phase === "drag" ? "held" : "shown");
}

function pushBy(g: GestureEngine, dx: number, dy: number): void {
  const box = g.options.picture();
  if (!box.width || !box.height) return;
  const { x, y } = cursor();
  moveCursor(x + dx * TRACKPAD_SPEED / box.width, y + dy * TRACKPAD_SPEED / box.height);
  showPointer(g, g.phase === "held" || g.phase === "drag" ? "held" : "shown");
}

function scrollBy(g: GestureEngine, dx: number, dy: number): void {
  const { width } = g.options.picture();
  if (!width || (!dx && !dy)) return;
  const zoom = g.options.zoom();
  sendWheelDelta(dx * zoom, dy * zoom, width * zoom);
}

function follow(g: GestureEngine, p: Point): void {
  const now = Date.now();
  const elapsed = Math.max(1, now - g.sampledAt);
  const dx = p.x - g.last.x;
  const dy = p.y - g.last.y;
  g.speed = { x: g.speed.x * 0.4 + (dx / elapsed) * 0.6, y: g.speed.y * 0.4 + (dy / elapsed) * 0.6 };
  g.sampledAt = now;
  g.last = p;
  scrollBy(g, dx, dy);
}

function glideStep(g: GestureEngine): void {
  g.speed = { x: g.speed.x * 0.95, y: g.speed.y * 0.95 };
  if (Math.hypot(g.speed.x, g.speed.y) < 0.03 || !g.options.enabled()) return;
  scrollBy(g, g.speed.x * 16, g.speed.y * 16);
  g.glideTimer = setTimeout(() => glideStep(g), 16);
}

/** Keeps scrolling after a flick, slowing down, as a trackpad does. */
function startGlide(g: GestureEngine): void {
  if (Date.now() - g.sampledAt > 60 || Math.hypot(g.speed.x, g.speed.y) < 0.25) return;
  g.glideTimer = setTimeout(() => glideStep(g), 16);
}

function releaseGesture(g: GestureEngine): void {
  clearTimeout(g.holdTimer);
  if (g.phase === "drag") clickMouseButton("left", false);
  if (g.phase !== "idle" && !g.precise) showPointer(g, "shown");
}

/** A finger or button still down, a hold, a glide: all belong to the Mac they began on. */
function forget(g: GestureEngine): void {
  clearTimeout(g.holdTimer);
  clearTimeout(g.glideTimer);
  clearTimeout(g.pointerTimer);
  // A finger that stays down counts for nothing until it lifts. A mouse button has no such finger.
  g.phase = g.phase === "idle" || g.phase === "mouse" ? "idle" : "done";
  g.tapped = null;
  g.mouseButtons.clear();
  g.pointer.set("hidden");
}

function holdGesture(g: GestureEngine): void {
  if (g.phase !== "press") return;
  g.phase = "held";
  showPointer(g, "held");
  Haptics.impact("medium");
}

const fingersOf = (e: GestureResponderEvent) => e.touches.filter((touch) => touch.target === e.target);
const atTouch = (touch: TouchPoint): Point => ({ x: touch.locationX, y: touch.locationY });
const middleOf = (touches: TouchPoint[]): Point => ({
  x: (touches[0].locationX + touches[1].locationX) / 2, y: (touches[0].locationY + touches[1].locationY) / 2,
});

function beginSingleFinger(g: GestureEngine, touch: TouchPoint): void {
  const p = atTouch(touch);
  g.precise = touch.pointerType === "pen";
  g.start = p;
  g.last = p;
  g.startedAt = Date.now();
  g.sampledAt = g.startedAt;
  g.speed = { x: 0, y: 0 };
  if (g.precise) {
    g.phase = "drag";
    pointAt(g, p);
    clickMouseButton("left", true);
    return;
  }
  g.phase = "press";
  if (g.options.mode() === "direct") {
    const again = g.tapped && g.startedAt - g.tapped.at < DOUBLE_MS && Math.hypot(g.tapped.x - p.x, g.tapped.y - p.y) < DOUBLE_SLOP;
    pointAt(g, again && g.tapped ? g.tapped : p);
  } else {
    showPointer(g, "shown");
  }
  g.holdTimer = setTimeout(() => holdGesture(g), HOLD_MS);
}

function beginTwoFingers(g: GestureEngine, down: TouchPoint[]): void {
  clearTimeout(g.holdTimer);
  g.moved = g.phase === "move" || g.phase === "scroll";
  g.phase = "two";
  const m = middleOf(down);
  g.start = m;
  g.last = m;
  g.startedAt = Date.now();
  g.sampledAt = g.startedAt;
  g.speed = { x: 0, y: 0 };
}

function touchStart(g: GestureEngine, e: GestureResponderEvent): void {
  clearTimeout(g.glideTimer);
  if (!g.options.enabled() || g.phase === "mouse") return;
  const down = fingersOf(e);
  if (down.length === 1) return beginSingleFinger(g, down[0]);
  if (down.length === 2 && ["idle", "press", "move", "scroll"].includes(g.phase)) return beginTwoFingers(g, down);
  if (g.phase !== "held" && g.phase !== "drag") {
    clearTimeout(g.holdTimer);
    g.phase = "done";
  }
}

function moveTwoFingers(g: GestureEngine, down: TouchPoint[]): void {
  if (down.length < 2) return;
  const p = middleOf(down);
  if (!g.moved && Math.hypot(p.x - g.start.x, p.y - g.start.y) < SLOP) return;
  if (!g.moved) g.last = g.start;
  g.moved = true;
  follow(g, p);
}

function moveOneFinger(g: GestureEngine, p: Point): void {
  const far = Math.hypot(p.x - g.start.x, p.y - g.start.y) >= SLOP;
  if (g.phase === "press" && far) {
    clearTimeout(g.holdTimer);
    g.phase = g.options.mode() === "direct" ? "scroll" : "move";
    g.tapped = null;
    // `last`/`sampledAt` stay at the touch so travel before SLOP still counts.
  } else if (g.phase === "held" && far) {
    clickMouseButton("left", true);
    g.phase = "drag";
  }
  if (g.phase === "scroll") follow(g, p);
  if (g.phase === "move" || (g.phase === "drag" && !g.precise && g.options.mode() === "trackpad")) {
    pushBy(g, p.x - g.last.x, p.y - g.last.y);
    g.last = p;
  } else if (g.phase === "drag") {
    pointAt(g, p);
  }
}

function touchMove(g: GestureEngine, e: GestureResponderEvent): void {
  if (!g.options.enabled()) return;
  const down = fingersOf(e);
  if (!down.length) return;
  if (g.phase === "two") return moveTwoFingers(g, down);
  moveOneFinger(g, atTouch(down[0]));
}

function endTwoFingers(g: GestureEngine, left: number): void {
  if (left) return;
  if (g.moved) startGlide(g);
  else if (Date.now() - g.startedAt < TWO_FINGER_TAP_MS) clickMouseButton("right");
  g.phase = "idle";
}

function endOneFinger(g: GestureEngine): void {
  clearTimeout(g.holdTimer);
  if (g.phase === "press") {
    clickMouseButton("left");
    const box = g.options.picture();
    g.tapped = { x: box.x + cursor().x * box.width, y: box.y + cursor().y * box.height, at: Date.now() };
  } else if (g.phase === "held") {
    clickMouseButton("right");
  } else if (g.phase === "scroll") {
    startGlide(g);
  }
  releaseGesture(g);
  g.phase = "idle";
}

function touchEnd(g: GestureEngine, e: GestureResponderEvent): void {
  if (g.phase === "mouse") return;
  const left = fingersOf(e).length;
  if (g.phase === "two") return endTwoFingers(g, left);
  if (left && g.phase !== "idle") return;
  endOneFinger(g);
}

function touchCancel(g: GestureEngine): void {
  if (g.phase === "mouse") return;
  releaseGesture(g);
  g.phase = "idle";
}

function wheelScroll(g: GestureEngine, dx: number, dy: number, leaving?: Point): void {
  clearTimeout(g.glideTimer);
  if (!g.options.enabled()) return;
  scrollBy(g, dx, dy);
  if (!leaving) return;
  g.speed = { x: leaving.x / 1_000, y: leaving.y / 1_000 };
  g.sampledAt = Date.now();
  startGlide(g);
}

/** UIKit also reports a mouse button as a finger around the same time, so while one is down fingers count for nothing. */
function mouseEvent(g: GestureEngine, p: Point, button?: "left" | "right", down = false): void {
  if (button && down) {
    if (!g.options.enabled()) return;
    clearTimeout(g.glideTimer);
    clearTimeout(g.holdTimer);
    if (g.phase === "drag") clickMouseButton("left", false);
    g.mouseButtons.add(button);
    g.phase = "mouse";
    g.tapped = null;
    g.pointer.set("hidden");
  } else if (g.phase !== "mouse" && (button || g.phase !== "idle" || !g.options.enabled())) {
    return;
  }
  g.precise = true;
  pointAt(g, p);
  if (!button) return;
  clickMouseButton(button, down);
  if (!down) {
    g.mouseButtons.delete(button);
    if (!g.mouseButtons.size) g.phase = "idle";
  }
}

/** Turns fingers into mouse actions (tap, scroll, move, right click, drag), plus native mouse/wheel events. */
export function createGestures(options: {
  enabled: () => boolean;
  mode: () => PointerMode;
  picture: () => Box;
  /** Mac points in one point of the picture, for a Mac that does not work them out from the picture's width. */
  zoom: () => number;
}) {
  const g: GestureEngine = {
    options,
    phase: "idle", precise: false,
    start: { x: 0, y: 0 }, last: { x: 0, y: 0 },
    startedAt: 0, moved: false, tapped: null,
    speed: { x: 0, y: 0 }, sampledAt: 0,
    holdTimer: undefined, glideTimer: undefined, pointerTimer: undefined,
    pointer: signal<"hidden" | "shown" | "held">("hidden"),
    mouseButtons: new Set(),
  };
  effect(() => {
    activeSession();
    untracked(() => forget(g));
  });
  cleanup(() => {
    releaseGesture(g);
    clearTimeout(g.glideTimer);
    clearTimeout(g.pointerTimer);
  });
  return {
    pointer: g.pointer,
    onTouchStart: (e: GestureResponderEvent) => touchStart(g, e),
    onTouchMove: (e: GestureResponderEvent) => touchMove(g, e),
    onTouchEnd: (e: GestureResponderEvent) => touchEnd(g, e),
    onTouchCancel: () => touchCancel(g),
    onScroll: (dx: number, dy: number, leaving?: Point) => wheelScroll(g, dx, dy, leaving),
    onMouse: (p: Point, button?: "left" | "right", down = false) => mouseEvent(g, p, button, down),
  };
}
