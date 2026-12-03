import { Text, View } from "nsh";
import { railSide, sendWheelDelta } from "../state/sessionStore";

let lastRailY: number | null = null;

export function ScrollWheelRail() {
  return (
    <>
      {() => {
        const isRight = railSide() === "right";
        return (
          <View
            style={{
              position: "absolute",
              top: 92,
              bottom: 112,
              ...(isRight ? { right: 8 } : { left: 8 }),
              width: 46,
              borderRadius: 23,
              backgroundColor: "rgba(24, 29, 44, 0.86)",
              borderWidth: 1,
              borderColor: "rgba(255, 255, 255, 0.16)",
              paddingVertical: 8,
              paddingHorizontal: 4,
              alignItems: "center",
              justifyContent: "space-between",
            }}
          >
            <View
              role="button"
              onPress={() => sendWheelDelta(0, 60)}
              style={{
                width: 36,
                height: 32,
                borderRadius: 16,
                backgroundColor: "rgba(255, 255, 255, 0.12)",
                alignItems: "center",
                justifyContent: "center",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>▲</Text>
            </View>

            <View
              onTouchStart={(e) => {
                lastRailY = e.touches?.[0]?.locationY ?? null;
              }}
              onTouchMove={(e) => {
                const y = e.touches?.[0]?.locationY;
                if (y === undefined || lastRailY === null) return;
                const dy = lastRailY - y;
                lastRailY = y;
                sendWheelDelta(0, dy * 2.4);
              }}
              onTouchEnd={() => {
                lastRailY = null;
              }}
              style={{
                flex: 1,
                width: 34,
                marginVertical: 6,
                borderRadius: 14,
                backgroundColor: "rgba(255, 255, 255, 0.08)",
                alignItems: "center",
                justifyContent: "center",
              }}
            >
              <Text style={{ color: "#cbd5e1", fontSize: 11, fontWeight: "600" }}>滚轮</Text>
            </View>

            <View
              role="button"
              onPress={() => sendWheelDelta(0, -60)}
              style={{
                width: 36,
                height: 32,
                borderRadius: 16,
                backgroundColor: "rgba(255, 255, 255, 0.12)",
                alignItems: "center",
                justifyContent: "center",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>▼</Text>
            </View>

            <View
              role="button"
              onPress={() => railSide.set(isRight ? "left" : "right")}
              style={{
                marginTop: 6,
                width: 36,
                height: 26,
                borderRadius: 12,
                backgroundColor: "rgba(59, 130, 246, 0.28)",
                alignItems: "center",
                justifyContent: "center",
              }}
            >
              <Text style={{ color: "#e0f2fe", fontSize: 10, fontWeight: "600" }}>换侧</Text>
            </View>
          </View>
        );
      }}
    </>
  );
}
