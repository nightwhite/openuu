import { computed, effect, nativeComponent, Text, View } from "nsh";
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
  toggleDesktopDisplay,
  toggleRemoteAudio,
} from "../state/sessionStore";
import { SessionIndicator, SessionNotice } from "../components/SessionFeedback";

const OpenuuVideo = nativeComponent<{ streamId: string }>("openuu.video", {
  props: ["streamId"],
});

export function DesktopViewer() {
  const connected = computed(() => sessionStats().phase === "connected");
  effect(() => {
    const session = activeSession();
    if (!session || !connected() || !shortcutPassthrough()) return;
    session.setShortcutPassthrough(true);
    return () => session.setShortcutPassthrough(false);
  });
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
          <SessionIndicator desktop />
        </View>

        <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
          {() => activeHostPlatform() === "windows" ? null : (
            <View
              role="button"
              disabled={!connected()}
              onPress={toggleDesktopDisplay}
              style={{
                paddingHorizontal: 10,
                paddingVertical: 6,
                borderRadius: 8,
                backgroundColor: "rgba(255, 255, 255, 0.12)",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>
                {() => selectedDisplay() === "main" ? "切换到虚拟屏" : "切回主显示器"}
              </Text>
            </View>
          )}

          <View
            role="button"
            disabled={!connected() && !drawerOpen()}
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
            disabled={!connected()}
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
            disabled={!connected()}
            onPress={() => shortcutPassthrough.set(!shortcutPassthrough())}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "#2563eb",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>
              {() => (connected() && shortcutPassthrough() ? "快捷键直达" : "快捷键仅本地")}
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

      {() => <OpenuuVideo streamId={activeSession()?.streamId ?? "stream-local"} style={{ flex: 1 }} />}
      <SessionNotice />
      {() => (drawerOpen() ? <WindowDrawer /> : null)}
    </View>
  );
}
