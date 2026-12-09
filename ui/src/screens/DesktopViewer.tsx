import { nativeComponent, Text, View } from "nsh";
import { WindowDrawer } from "../components/WindowDrawer";
import {
  activeHostName,
  activeHostPlatform,
  activeSession,
  audioEnabled,
  drawerOpen,
  endControlSession,
  selectedDisplay,
  sessionStats,
  shortcutPassthrough,
  toggleRemoteAudio,
} from "../state/sessionStore";

const OpenuuVideo = nativeComponent<{ streamId: string }>("openuu.video", {
  props: ["streamId"],
});

export function DesktopViewer() {
  const streamId = activeSession()?.streamId ?? "stream-local";
  return (
    <View style={{ flex: 1, backgroundColor: "#12151f" }}>
      <View
        style={{
          flexDirection: "row",
          flexWrap: "wrap",
          alignItems: "center",
          justifyContent: "space-between",
          paddingHorizontal: 16,
          paddingVertical: 10,
          backgroundColor: "rgba(18, 21, 31, 0.96)",
          borderBottomWidth: 1,
          borderColor: "rgba(255, 255, 255, 0.12)",
          gap: 12,
        }}
      >
        <View style={{ flexDirection: "row", alignItems: "center", gap: 10 }}>
          <Text style={{ color: "#ffffff", fontSize: 14, fontWeight: "700" }}>
            {() => activeHostName()}
          </Text>
          {() => {
            const stats = sessionStats();
            if (stats.phase === "failed") {
              return (
                <Text style={{ color: "#f87171", fontSize: 12, fontWeight: "600" }}>
                  {stats.reason ?? "连接失败"}
                </Text>
              );
            }
            const pathText = stats.path === "relay" ? "中继" : "直连";
            return (
              <Text
                style={{
                  color: stats.path === "relay" ? "#fbbf24" : "#34d399",
                  fontSize: 12,
                  fontWeight: "600",
                }}
              >
                {`${pathText} ${stats.rttMs} ms · ${stats.fps} fps · ${(stats.bitrateKbps / 1000).toFixed(1)} Mbps`}
              </Text>
            );
          }}
        </View>

        <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
          {() => activeHostPlatform() === "windows" ? null : (
            <View
              role="button"
              onPress={() => {
                const order: Array<"main" | "secondary" | "virtual"> = ["main", "secondary", "virtual"];
                const next = order[(order.indexOf(selectedDisplay()) + 1) % order.length];
                selectedDisplay.set(next);
                activeSession()?.connect(
                  JSON.stringify({
                    width: 2560,
                    height: 1440,
                    scale: 2.0,
                    orientation: "landscape",
                    virtual_display: next === "virtual",
                  }),
                );
              }}
              style={{
                paddingHorizontal: 10,
                paddingVertical: 6,
                borderRadius: 8,
                backgroundColor: "rgba(255, 255, 255, 0.12)",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>
                {() =>
                  selectedDisplay() === "main"
                    ? "主显示器"
                    : selectedDisplay() === "secondary"
                      ? "副显示器"
                      : "虚拟显示器"
                }
              </Text>
            </View>
          )}

          <View
            role="button"
            onPress={() => drawerOpen.set(!drawerOpen())}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "rgba(255, 255, 255, 0.12)",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>窗口与应用</Text>
          </View>

          <View
            role="button"
            onPress={toggleRemoteAudio}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "rgba(255, 255, 255, 0.12)",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>
              {() => (audioEnabled() ? "静音" : "声音")}
            </Text>
          </View>

          <View
            role="button"
            onPress={() => {
              const next = !shortcutPassthrough();
              shortcutPassthrough.set(next);
              activeSession()?.setShortcutPassthrough(next);
            }}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "#2563eb",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>
              {() => (shortcutPassthrough() ? "快捷键直达" : "快捷键仅本地")}
            </Text>
          </View>

          <View
            role="button"
            onPress={endControlSession}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "rgba(220, 38, 38, 0.88)",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>断开</Text>
          </View>
        </View>
      </View>

      <OpenuuVideo streamId={streamId} style={{ flex: 1 }} />
      {() => (drawerOpen() ? <WindowDrawer /> : null)}
    </View>
  );
}
