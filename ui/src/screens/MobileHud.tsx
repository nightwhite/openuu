import { Input } from "nsh/base";
import { nativeComponent, signal, Text, View } from "nsh";
import { ScrollWheelRail } from "../components/ScrollWheelRail";
import { VirtualMousePad } from "../components/VirtualMousePad";
import { WindowDrawer } from "../components/WindowDrawer";
import {
  activeHostName,
  activeSession,
  audioEnabled,
  clickMouseButton,
  clipboardOpen,
  commitImeText,
  dragLocked,
  drawerOpen,
  endControlSession,
  hudCollapsed,
  imeOpen,
  pointerMode,
  sendClipboardSync,
  sendShortcutKey,
  sessionStats,
  toggleDragLock,
  toggleImeDrawer,
  toggleRemoteAudio,
} from "../state/sessionStore";

const RsdeskVideo = nativeComponent<{ streamId: string }>("rsdesk.video", {
  props: ["streamId"],
});

export function MobileHud() {
  const imeInput = signal("");
  const clipInput = signal("");
  const streamId = activeSession()?.streamId ?? "stream-local";

  const quickKeys: Array<{ label: string; code: number; mods?: number }> = [
    { label: "Esc", code: 0x35 },
    { label: "Tab", code: 0x30 },
    { label: "⌘C", code: 0x08, mods: 0x10_0000 },
    { label: "⌘V", code: 0x09, mods: 0x10_0000 },
    { label: "⌘W", code: 0x0d, mods: 0x10_0000 },
    { label: "⏎", code: 0x24 },
  ];

  return (
    <View style={{ flex: 1, backgroundColor: "#12151f" }}>
      <RsdeskVideo streamId={streamId} style={{ flex: 1 }} />
      <VirtualMousePad />
      <ScrollWheelRail />

      {/* 顶栏状态条 */}
      <View
        style={{
          position: "absolute",
          top: 10,
          left: 12,
          right: 12,
          paddingTop: "env(safe-area-inset-top)",
          flexDirection: "row",
          alignItems: "center",
          justifyContent: "space-between",
          gap: 8,
        }}
      >
        <View
          role="button"
          onPress={() => hudCollapsed.set(!hudCollapsed())}
          style={{
            flexDirection: "row",
            alignItems: "center",
            gap: 8,
            paddingHorizontal: 12,
            paddingVertical: 7,
            borderRadius: 999,
            backgroundColor: "rgba(18, 21, 31, 0.88)",
            borderWidth: 1,
            borderColor: "rgba(255, 255, 255, 0.14)",
          }}
        >
          <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "700" }}>
            {() => activeHostName()}
          </Text>
          {() => {
            if (hudCollapsed()) return null;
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
                {`${pathText} ${stats.rttMs} ms · ${stats.fps} fps`}
              </Text>
            );
          }}
        </View>

        {() => {
          if (hudCollapsed()) return null;
          return (
            <View style={{ flexDirection: "row", gap: 6 }}>
              <View
                role="button"
                onPress={toggleRemoteAudio}
                style={{
                  paddingHorizontal: 10,
                  paddingVertical: 7,
                  borderRadius: 999,
                  backgroundColor: audioEnabled() ? "rgba(255, 255, 255, 0.14)" : "rgba(245, 158, 11, 0.85)",
                }}
              >
                <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>
                  {audioEnabled() ? "静音" : "声音"}
                </Text>
              </View>
              <View
                role="button"
                onPress={() => clipboardOpen.set(!clipboardOpen())}
                style={{
                  paddingHorizontal: 10,
                  paddingVertical: 7,
                  borderRadius: 999,
                  backgroundColor: clipboardOpen() ? "#2563eb" : "rgba(255, 255, 255, 0.14)",
                }}
              >
                <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>剪贴板</Text>
              </View>
              <View
                role="button"
                onPress={() => drawerOpen.set(!drawerOpen())}
                style={{
                  paddingHorizontal: 12,
                  paddingVertical: 7,
                  borderRadius: 999,
                  backgroundColor: "rgba(37, 99, 235, 0.9)",
                }}
              >
                <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "600" }}>窗口</Text>
              </View>
              <View
                role="button"
                onPress={endControlSession}
                style={{
                  paddingHorizontal: 12,
                  paddingVertical: 7,
                  borderRadius: 999,
                  backgroundColor: "rgba(220, 38, 38, 0.88)",
                }}
              >
                <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "600" }}>断开</Text>
              </View>
            </View>
          );
        }}
      </View>

      {() =>
        sessionStats().phase === "locked" ? (
          <View
            style={{
              position: "absolute",
              top: 90,
              left: 24,
              right: 24,
              padding: 14,
              borderRadius: 12,
              backgroundColor: "rgba(24, 29, 44, 0.94)",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 14, fontWeight: "600" }}>
              Mac 已锁屏，请在 Mac 上解锁后继续操作
            </Text>
          </View>
        ) : null
      }

      {() =>
        clipboardOpen() ? (
          <View
            style={{
              position: "absolute",
              bottom: 124,
              left: 12,
              right: 12,
              flexDirection: "row",
              gap: 8,
              padding: 10,
              borderRadius: 12,
              backgroundColor: "rgba(24, 29, 44, 0.96)",
            }}
          >
            <Input
              onChange={(e) => clipInput.set(e.value)}
              placeholder="输入要发送到 Mac 剪贴板的文本"
              style={{ flex: 1, color: "#ffffff" }}
            />
            <View
              role="button"
              onPress={() => {
                sendClipboardSync(clipInput());
                clipInput.set("");
                clipboardOpen.set(false);
              }}
              style={{
                paddingHorizontal: 12,
                paddingVertical: 8,
                borderRadius: 8,
                backgroundColor: "#2563eb",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "600" }}>同步</Text>
            </View>
          </View>
        ) : null
      }

      {() =>
        imeOpen() ? (
          <View
            style={{
              position: "absolute",
              bottom: 124,
              left: 12,
              right: 12,
              flexDirection: "row",
              gap: 8,
              padding: 10,
              borderRadius: 12,
              backgroundColor: "rgba(24, 29, 44, 0.96)",
            }}
          >
            <Input
              onChange={(e) => imeInput.set(e.value)}
              placeholder="输入中文或英文内容后发送至 Mac"
              style={{ flex: 1, color: "#ffffff" }}
            />
            <View
              role="button"
              onPress={() => {
                const err = commitImeText(imeInput());
                if (!err) imeInput.set("");
              }}
              style={{
                paddingHorizontal: 12,
                paddingVertical: 8,
                borderRadius: 8,
                backgroundColor: "#2563eb",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "600" }}>发送</Text>
            </View>
          </View>
        ) : null
      }

      {/* 底部专用虚拟鼠标与快捷按键条 */}
      <View
        style={{
          position: "absolute",
          left: 10,
          right: 10,
          bottom: 10,
          paddingBottom: "env(safe-area-inset-bottom)",
          gap: 8,
          padding: 8,
          borderRadius: 16,
          backgroundColor: "rgba(18, 21, 31, 0.92)",
          borderWidth: 1,
          borderColor: "rgba(255, 255, 255, 0.14)",
        }}
      >
        <View style={{ flexDirection: "row", gap: 6 }}>
          <View
            role="button"
            onPress={() => clickMouseButton("left")}
            style={{
              flex: 1,
              paddingVertical: 10,
              borderRadius: 10,
              backgroundColor: "rgba(255, 255, 255, 0.14)",
              alignItems: "center",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "700" }}>左键</Text>
          </View>
          <View
            role="button"
            onPress={() => clickMouseButton("right")}
            style={{
              flex: 1,
              paddingVertical: 10,
              borderRadius: 10,
              backgroundColor: "rgba(255, 255, 255, 0.14)",
              alignItems: "center",
            }}
          >
            <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "700" }}>右键</Text>
          </View>
          {() => (
            <View
              role="button"
              onPress={toggleDragLock}
              style={{
                flex: 1,
                paddingVertical: 10,
                borderRadius: 10,
                backgroundColor: dragLocked() ? "#2563eb" : "rgba(255, 255, 255, 0.14)",
                alignItems: "center",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "700" }}>
                {dragLocked() ? "拖拽锁定" : "拖拽"}
              </Text>
            </View>
          )}
          <View
            role="button"
            onPress={() =>
              pointerMode.set(pointerMode() === "trackpad" ? "direct" : "trackpad")
            }
            style={{
              flex: 1,
              paddingVertical: 10,
              borderRadius: 10,
              backgroundColor: "rgba(255, 255, 255, 0.1)",
              alignItems: "center",
            }}
          >
            <Text style={{ color: "#e2e8f0", fontSize: 13, fontWeight: "600" }}>
              {() => (pointerMode() === "trackpad" ? "触控板" : "直点")}
            </Text>
          </View>
        </View>

        <View style={{ flexDirection: "row", gap: 6 }}>
          {quickKeys.map((k) => (
            <View
              role="button"
              onPress={() => sendShortcutKey(k.code, k.mods ?? 0)}
              style={{
                flex: 1,
                paddingVertical: 6,
                borderRadius: 8,
                backgroundColor: "rgba(255, 255, 255, 0.08)",
                alignItems: "center",
              }}
            >
              <Text style={{ color: "#cbd5e1", fontSize: 12, fontWeight: "600" }}>
                {k.label}
              </Text>
            </View>
          ))}
          {() => (
            <View
              role="button"
              onPress={toggleImeDrawer}
              style={{
                paddingHorizontal: 10,
                paddingVertical: 6,
                borderRadius: 8,
                backgroundColor: imeOpen() ? "#2563eb" : "rgba(255, 255, 255, 0.12)",
                alignItems: "center",
              }}
            >
              <Text style={{ color: "#ffffff", fontSize: 12, fontWeight: "600" }}>键盘</Text>
            </View>
          )}
        </View>
      </View>

      {() => (drawerOpen() ? <WindowDrawer /> : null)}
    </View>
  );
}
