import { Scroll, Text, View } from "nsh";
import { activeSession, drawerOpen, switchActiveWindow, windowsList } from "../state/sessionStore";

export function WindowDrawer() {
  return (
    <View
      style={{
        position: "absolute",
        top: 56,
        right: 12,
        left: 12,
        maxHeight: 380,
        borderRadius: 14,
        backgroundColor: "rgba(24, 29, 44, 0.96)",
        borderWidth: 1,
        borderColor: "rgba(255, 255, 255, 0.16)",
        padding: 12,
        gap: 10,
      }}
    >
      <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
        <Text style={{ color: "#ffffff", fontSize: 15, fontWeight: "700" }}>切换窗口</Text>
        <View style={{ flexDirection: "row", gap: 8 }}>
          <View
            role="button"
            onPress={() => {
              activeSession()?.restorePhysicalDisplay();
              drawerOpen.set(false);
            }}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "rgba(255, 255, 255, 0.12)",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>切回 Mac 物理屏</Text>
          </View>
          <View
            role="button"
            onPress={() => drawerOpen.set(false)}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 6,
              borderRadius: 8,
              backgroundColor: "rgba(255, 255, 255, 0.08)",
            }}
          >
            <Text style={{ color: "#cbd5e1", fontSize: 12 }}>关闭</Text>
          </View>
        </View>
      </View>

      <Scroll style={{ maxHeight: 280 }}>
        <View style={{ gap: 8 }}>
          {() => {
            const list = windowsList();
            if (list.length === 0) {
              return (
                <Text style={{ color: "#94a3b8", fontSize: 13 }}>当前没有可切换的应用窗口</Text>
              );
            }
            return list.map((w) => (
              <View
                style={{
                  flexDirection: "row",
                  alignItems: "center",
                  justifyContent: "space-between",
                  padding: 10,
                  borderRadius: 10,
                  backgroundColor: w.is_on_virtual_display
                    ? "rgba(59, 130, 246, 0.22)"
                    : "rgba(255, 255, 255, 0.06)",
                }}
              >
                <View
                  role="button"
                  onPress={() => {
                    switchActiveWindow(w.window_id);
                    drawerOpen.set(false);
                  }}
                  style={{ flex: 1, gap: 2 }}
                >
                  <Text style={{ color: "#ffffff", fontSize: 14, fontWeight: "600" }}>
                    {w.app_name}
                  </Text>
                  <Text style={{ color: "#cbd5e1", fontSize: 12 }}>
                    {w.title || "主窗口"}
                  </Text>
                </View>

                <View style={{ flexDirection: "row", gap: 6 }}>
                  <View
                    role="button"
                    onPress={() => switchActiveWindow(w.window_id, 1)}
                    style={{
                      paddingHorizontal: 8,
                      paddingVertical: 5,
                      borderRadius: 6,
                      backgroundColor: "rgba(255, 255, 255, 0.12)",
                    }}
                  >
                    <Text style={{ color: "#ffffff", fontSize: 12 }}>字号 +</Text>
                  </View>
                  <View
                    role="button"
                    onPress={() => switchActiveWindow(w.window_id, -1)}
                    style={{
                      paddingHorizontal: 8,
                      paddingVertical: 5,
                      borderRadius: 6,
                      backgroundColor: "rgba(255, 255, 255, 0.12)",
                    }}
                  >
                    <Text style={{ color: "#ffffff", fontSize: 12 }}>字号 -</Text>
                  </View>
                </View>
              </View>
            ));
          }}
        </View>
      </Scroll>
    </View>
  );
}
