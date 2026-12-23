import { Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { openuuBridge } from "../state/bridge";
import {
  activeHostId,
  activeHostPlatform,
  appLaunchStatuses,
  appListState,
  drawerOpen,
  launchRemoteApp,
  openWindowPair,
  canOpenWindowPair,
  type WindowEntry,
  remoteAppList,
  requestInstalledApps,
  restorePhysicalDisplayMode,
  switchActiveWindow,
  switchWindowWithConfirmation,
  windowSwitchState,
  windowsList,
  windowsListError,
  type AppLaunchStatus,
} from "../state/sessionStore";

function statusForApp(statuses: AppLaunchStatus[], appId: string): AppLaunchStatus | null {
  for (const s of statuses) {
    if (s.appId === appId) return s;
  }
  return null;
}

export function WindowDrawer() {
  const appQuery = signal("");
  const first = signal<WindowEntry | null>(null);
  const pairing = signal(false);
  const pairError = signal("");

  async function selectPair(w: WindowEntry): Promise<void> {
    if (pairing()) return;
    pairError.set("");
    const selected = first();
    if (!selected || selected.window_id === w.window_id) {
      first.set(selected ? null : w);
      return;
    }
    pairing.set(true);
    try {
      await openWindowPair(selected, w);
    } catch (e) {
      pairError.set(e instanceof Error ? e.message : "双窗连接失败，请刷新窗口列表");
    } finally {
      pairing.set(false);
      first.set(null);
    }
  }
  const openingApp = signal<string | null>(null);
  const openError = signal<{ appId: string; message: string } | null>(null);
  const canOpenIndependentApp = openuuBridge.canOpenRemoteApplication();

  async function openIndependentApp(appId: string, appName: string): Promise<void> {
    if (openingApp()) return;
    openingApp.set(appId);
    openError.set(null);
    try {
      await openuuBridge.openRemoteApplication({ hostId: activeHostId(), appId, appName });
    } catch (error) {
      openError.set({ appId, message: error instanceof Error ? error.message : "无法打开远程应用" });
    } finally {
      openingApp.set(null);
    }
  }

  // Fetch the installed-app catalog every time the drawer opens. Deferred so
  // the host call never happens in the middle of a render pass.
  setTimeout(() => { if (drawerOpen()) requestInstalledApps(); }, 0);

  return (
    <View
      style={{
        position: "absolute",
        top: 56,
        right: 12,
        left: 12,
        maxHeight: 480,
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
          {() => activeHostPlatform() === "windows" ? null : (
            <View
              role="button"
              onPress={() => {
                restorePhysicalDisplayMode();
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
          )}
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

      {() => {
        if (!canOpenWindowPair()) return null;
        const selected = first();
        const status = pairError() || (pairing() ? "正在打开两个窗口…" : selected
          ? `已选 ${selected.app_name}，请再选一个窗口`
          : "点两个窗口旁的「双窗」，在 iPad 上并排操作");
        return <Text style={{ color: pairError() ? "#fca5a5" : "#cbd5e1", fontSize: 13 }}>{status}</Text>;
      }}
      <Scroll style={{ maxHeight: 140 }}>
        <View style={{ gap: 8 }}>
          {() => {
            const list = windowsList();
            const switchSt = windowSwitchState();
            if (list.length === 0) {
              const error = windowsListError();
              return (
                <Text style={{ color: error ? "#f87171" : "#94a3b8", fontSize: 13 }}>
                  {error ?? "当前没有可切换的应用窗口"}
                </Text>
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
                  onPress={() => switchWindowWithConfirmation(w.window_id)}
                  style={{ flex: 1, gap: 2 }}
                >
                  <Text style={{ color: "#ffffff", fontSize: 14, fontWeight: "600" }}>
                    {w.app_name}
                  </Text>
                  <Text style={{ color: "#cbd5e1", fontSize: 12 }}>
                    {w.title || "主窗口"}
                  </Text>
                  {(() => {
                    if (!switchSt || switchSt.windowId !== w.window_id) return null;
                    if (switchSt.phase === "switching") {
                      return <Text style={{ color: "#fbbf24", fontSize: 12 }}>正在切换…</Text>;
                    }
                    return (
                      <Text style={{ color: "#f87171", fontSize: 12 }}>
                        {switchSt.message ?? "切换失败"}
                      </Text>
                    );
                  })()}
                </View>

                {() => activeHostPlatform() === "windows" ? null : (
                  <View style={{ flexDirection: "row", gap: 6 }}>
                    {() => canOpenWindowPair() ? (
                      <View
                        role="button"
                        onPress={() => void selectPair(w)}
                        style={{ paddingHorizontal: 12, paddingVertical: 8, borderRadius: 8, backgroundColor: "#2563eb" }}
                      >
                        <Text style={{ color: "#ffffff", fontSize: 13, fontWeight: "600" }}>
                          {() => first()?.window_id === w.window_id ? "取消选择" : first() ? "并排打开" : "双窗"}
                        </Text>
                      </View>
                    ) : null}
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
                )}
              </View>
            ));
          }}
        </View>
      </Scroll>

      <View
        style={{
          borderTopWidth: 1,
          borderColor: "rgba(255, 255, 255, 0.1)",
          paddingTop: 8,
          gap: 8,
        }}
      >
        <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
          <Text style={{ color: "#ffffff", fontSize: 15, fontWeight: "700" }}>启动应用</Text>
          <View
            role="button"
            onPress={() => requestInstalledApps()}
            style={{
              paddingHorizontal: 10,
              paddingVertical: 5,
              borderRadius: 8,
              backgroundColor: "rgba(255, 255, 255, 0.1)",
            }}
          >
            <Text style={{ color: "#cbd5e1", fontSize: 12, fontWeight: "600" }}>
              {() => (appListState().phase === "loading" ? "刷新中…" : "刷新")}
            </Text>
          </View>
        </View>

        <Input
          onChange={(e) => appQuery.set(e.value)}
          placeholder="搜索应用"
          style={{ color: "#ffffff", minHeight: 32 }}
        />

        {() => {
          const state = appListState();
          if (state.phase === "loading") {
            return <Text style={{ color: "#94a3b8", fontSize: 12 }}>正在获取应用列表…</Text>;
          }
          if (state.phase === "error") {
            return (
              <Text style={{ color: "#f87171", fontSize: 12 }}>
                {state.message ?? "获取应用列表失败"}
              </Text>
            );
          }
          if (state.phase === "ready" && remoteAppList().length === 0) {
            return <Text style={{ color: "#94a3b8", fontSize: 12 }}>电脑上没有找到可启动的应用</Text>;
          }
          return null;
        }}

        <Scroll style={{ maxHeight: 140 }}>
          <View style={{ gap: 6 }}>
            {() => {
              const entries = remoteAppList();
              if (entries.length === 0) return null;
              const q = appQuery().trim().toLowerCase();
              const filtered = q
                ? entries.filter(
                    (e) =>
                      e.name.toLowerCase().includes(q) || e.app_id.toLowerCase().includes(q),
                  )
                : entries;
              if (filtered.length === 0) {
                return <Text style={{ color: "#94a3b8", fontSize: 12 }}>没有匹配的应用</Text>;
              }
              const statuses = appLaunchStatuses();
              return filtered.map((entry) => (
                <View
                  style={{
                    flexDirection: "row",
                    alignItems: "center",
                    padding: 10,
                    borderRadius: 10,
                    backgroundColor: "rgba(255, 255, 255, 0.06)",
                  }}
                >
                  <View
                    role="button"
                    onPress={() => launchRemoteApp(entry.app_id, entry.name)}
                    style={{ flex: 1, gap: 2 }}
                  >
                    <View style={{ flexDirection: "row", alignItems: "center", gap: 6 }}>
                      <Text style={{ color: "#ffffff", fontSize: 14, fontWeight: "600" }}>
                        {entry.name}
                      </Text>
                      {entry.running ? (
                        <Text style={{ color: "#34d399", fontSize: 11, fontWeight: "600" }}>
                          运行中
                        </Text>
                      ) : null}
                    </View>
                    {(() => {
                      const st = statusForApp(statuses, entry.app_id);
                      if (!st) return null;
                      if (st.phase === "launching") {
                        return (
                          <Text style={{ color: "#fbbf24", fontSize: 12 }}>正在启动…</Text>
                        );
                      }
                      if (st.phase === "confirming") {
                        return (
                          <Text style={{ color: "#fbbf24", fontSize: 12 }}>正在打开窗口…</Text>
                        );
                      }
                      return (
                        <Text style={{ color: "#f87171", fontSize: 12 }}>
                          {st.message ?? "启动失败"}
                        </Text>
                      );
                    })()}
                    {() => openError()?.appId === entry.app_id ? (
                      <Text style={{ color: "#f87171", fontSize: 12 }}>{openError()?.message}</Text>
                    ) : null}
                  </View>
                  {() => canOpenIndependentApp && activeHostPlatform() === "windows" ? (
                    <View
                      role="button"
                      onPress={() => void openIndependentApp(entry.app_id, entry.name)}
                      style={{
                        paddingHorizontal: 8,
                        paddingVertical: 6,
                        borderRadius: 6,
                        backgroundColor: "rgba(255, 255, 255, 0.12)",
                      }}
                    >
                      <Text style={{ color: "#ffffff", fontSize: 12 }}>
                        {() => openingApp() === entry.app_id ? "打开中…" : "在 Mac 单独打开"}
                      </Text>
                    </View>
                  ) : null}
                </View>
              ));
            }}
          </View>
        </Scroll>
      </View>
    </View>
  );
}
