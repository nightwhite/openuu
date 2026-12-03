import { Text, View } from "nsh";
import {
  clickMouseButton,
  moveCursorDirect,
  moveCursorRelative,
  pointerMode,
} from "../state/sessionStore";

let lastTouchX: number | null = null;
let lastTouchY: number | null = null;
let stageWidth = 390;
let stageHeight = 720;

export function VirtualMousePad() {
  return (
    <View
      onLayout={(e) => {
        if (e.bounds.size.width > 0) stageWidth = e.bounds.size.width;
        if (e.bounds.size.height > 0) stageHeight = e.bounds.size.height;
      }}
      onTouchStart={(e) => {
        const pt = e.touches?.[0];
        if (!pt) return;
        lastTouchX = pt.locationX;
        lastTouchY = pt.locationY;
        if (pointerMode() === "direct") {
          moveCursorDirect(
            pt.locationX / Math.max(1, stageWidth),
            pt.locationY / Math.max(1, stageHeight),
          );
        }
      }}
      onTouchMove={(e) => {
        const pt = e.touches?.[0];
        if (!pt) return;
        if (pointerMode() === "direct") {
          moveCursorDirect(
            pt.locationX / Math.max(1, stageWidth),
            pt.locationY / Math.max(1, stageHeight),
          );
        } else if (lastTouchX !== null && lastTouchY !== null) {
          const dx = (pt.locationX - lastTouchX) / Math.max(1, stageWidth);
          const dy = (pt.locationY - lastTouchY) / Math.max(1, stageHeight);
          moveCursorRelative(dx * 1.35, dy * 1.35);
        }
        lastTouchX = pt.locationX;
        lastTouchY = pt.locationY;
      }}
      onTouchEnd={() => {
        lastTouchX = null;
        lastTouchY = null;
      }}
      onPress={() => {
        clickMouseButton("left");
      }}
      style={{
        position: "absolute",
        top: 0,
        right: 0,
        bottom: 0,
        left: 0,
      }}
    >
      <Text style={{ opacity: 0 }}>触控区域</Text>
    </View>
  );
}
