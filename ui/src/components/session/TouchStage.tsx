import { cleanup, computed, effect, host, type JSX, keyboardFrame, safeArea, signal, View, windowSize } from "nsh";
import { activeSession, cursor, imeOpen, pointerMode, SESSION_BAR, typingAt, videoSize } from "../../state/sessionStore";
import { sessionView } from "../../state/sessionView";
import { createGestures, fit } from "./gestures";

/** How much of the picture stays visible around the pointer while the keyboard is up. */
const KEYBOARD_MARGIN = 56;

/** The remote picture and the fingers on it. The picture is `children`. */
export function TouchStage(props: { children?: JSX.Element }) {
  const room = signal({ width: 0, height: 0 });
  const picture = computed(() => fit(room(), videoSize()));
  const gestures = createGestures({
    enabled: () => sessionView() === "ready",
    mode: pointerMode,
    picture,
    // The Mac sends two pixels for each of its points. A screen too large for that gets fewer, and the Mac
    // makes up for it when it scrolls.
    zoom: () => {
      const video = videoSize();
      return video && picture().width ? video.width / 2 / picture().width : 1;
    },
  });
  // Only UIKit's own recognizers hear a wheel, and only UIKit knows one mouse button from the other, so the native
  // picture passes both on.
  cleanup(host.on<{ x: number; y: number; button?: "left" | "right"; down?: boolean }>("pictureMouse", ({ x, y, button, down }) =>
    gestures.onMouse({ x, y }, button, down)));
  cleanup(host.on<{ dx: number; dy: number; vx?: number; vy?: number }>("pictureScroll", ({ dx, dy, vx, vy }) =>
    gestures.onScroll(dx, dy, vx === undefined || vy === undefined ? undefined : { x: vx, y: vy })));
  const spot = computed(() => ({
    x: picture().x + cursor().x * picture().width,
    y: picture().y + cursor().y * picture().height,
  }));
  // Keep the composition point (not the cursor, which moves on hover) above the keyboard.
  const typingSpot = computed(() => ({
    x: picture().x + typingAt().x * picture().width,
    y: picture().y + typingAt().y * picture().height,
  }));
  const lift = computed<number>((previous = 0) => {
    const below = windowSize().height - safeArea().top - SESSION_BAR - room().height;
    const covered = keyboardFrame().height - Math.max(0, below);
    if (!keyboardFrame().height || covered <= 0) return 0;
    const lowest = typingSpot().y + KEYBOARD_MARGIN - (room().height - covered);
    const highest = Math.max(0, typingSpot().y - KEYBOARD_MARGIN);
    return Math.max(0, Math.min(covered, Math.min(highest, Math.max(previous, lowest))));
  });
  effect(() => {
    if (!imeOpen()) return;
    activeSession()?.placeIme?.(
      safeArea().left + typingSpot().x,
      safeArea().top + SESSION_BAR + typingSpot().y - lift(),
    );
  });

  return (
    // What a lifted picture uncovers is behind the keyboard, which lets it shine through.
    <View class="flex-1 overflow-hidden bg-background">
      <View class="flex-1 bg-media transition-transform duration-180 motion-reduce:transition-none"
        style={{ transform: [{ translateY: -lift() }] }}>
        {props.children}
        <View accessible accessibilityLabel="远程画面" class="absolute inset-0"
          onLayout={(e) => room.set({ width: e.bounds.size.width, height: e.bounds.size.height })}
          onTouchStart={gestures.onTouchStart} onTouchMove={gestures.onTouchMove}
          onTouchEnd={gestures.onTouchEnd} onTouchCancel={gestures.onTouchCancel}>
          <If when={gestures.pointer() !== "hidden"}>
            <View testID="local-pointer" class="absolute left-0 top-0 size-7 rounded-full bg-media/40 p-0.5"
              style={{ pointerEvents: "none", transform: [{ translateX: spot().x - 14 }, { translateY: spot().y - 14 }, { scale: gestures.pointer() === "held" ? 1.6 : 1 }] }}>
              <View class="flex-1 rounded-full border-2 border-on-media" />
            </View>
          </If>
        </View>
      </View>
    </View>
  );
}
