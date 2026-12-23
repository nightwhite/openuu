import { platform, Scroll, signal, Text, View } from "nsh";
import { Badge, Button, Card, CardHeader, CardPanel, CardTitle } from "../components/UiPrimitives";
import { accountLoading, accountState, ensureAccountInitialized } from "../state/accountStore";
import { getHostParams } from "../state/bridge";
import { ServiceScreen } from "./ServiceScreen";
import {
  formFactor,
  savedHosts,
  screen,
  startControlSession,
} from "../state/sessionStore";
import { WorkspaceShell } from "./WorkspaceShell";

const serviceSupported = ["macos", "mac_os", "ios", "ipad_os", "ipados"].includes(
  String(getHostParams().platform ?? platform.os),
);
// Keep the legacy list visible when returning from a six-digit pairing.
const moreOpen = signal(false);

function StandaloneDevicesView() {
  return (
    <Scroll style={{ flex: 1 }}>
      <View
        style={{
          padding: 20,
          paddingTop: "calc(env(safe-area-inset-top) + 20px)",
          paddingBottom: "calc(env(safe-area-inset-bottom) + 24px)",
          gap: 16,
        }}
      >
        {serviceSupported ? (
          <Button variant="outline" onPress={() => moreOpen.set(false)}>返回连接</Button>
        ) : null}
        <View
          style={{
            flexDirection: formFactor() === "phone" ? "column" : "row",
            alignItems: formFactor() === "phone" ? "stretch" : "center",
            justifyContent: "space-between",
            gap: 12,
          }}
        >
          <View style={{ gap: 4 }}>
            <Text style={{ fontSize: 22, fontWeight: "700" }}>我的 Mac 设备</Text>
            <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
              登录已有账户，或使用旧版服务器的 6 位配对码。
            </Text>
          </View>
          <View style={{ flexDirection: "row", gap: 8, flexWrap: "wrap" }}>
            <Button variant="outline" onPress={() => screen.set("auth")}>
              登录账户
            </Button>
            {() =>
              formFactor() === "desktop" ? (
                <Button variant="outline" onPress={() => screen.set("host")}>
                  本机共享设置
                </Button>
              ) : null
            }
            <Button onPress={() => screen.set("pairing")}>配对新 Mac</Button>
          </View>
        </View>

        {() => {
          const hosts = savedHosts();
          if (hosts.length === 0) {
            return (
              <Card>
                <CardHeader>
                  <CardTitle>暂无已配对的 Mac</CardTitle>
                </CardHeader>
                <CardPanel>
                  <View style={{ gap: 12 }}>
                    <Text class="text-muted-foreground" style={{ fontSize: 14 }}>
                      可登录统一账户自动同步名下全部设备，或点击“配对新 Mac”通过 6 位配对码单机配对。
                    </Text>
                    <View style={{ flexDirection: "row", gap: 10 }}>
                      <Button onPress={() => screen.set("auth")}>登录或创建账户</Button>
                      <Button variant="outline" onPress={() => screen.set("pairing")}>
                        立即配对
                      </Button>
                    </View>
                  </View>
                </CardPanel>
              </Card>
            );
          }
          return (
            <View style={{ gap: 12 }}>
              {hosts.map((item) => (
                <Card>
                  <CardPanel>
                    <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 12 }}>
                      <View style={{ gap: 4, flex: 1 }}>
                        <View style={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                          <Text style={{ fontSize: 16, fontWeight: "600" }}>{item.hostName}</Text>
                          <Badge variant={item.online ? "success" : "secondary"}>
                            {item.online ? "在线" : "离线"}
                          </Badge>
                        </View>
                        <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                          {`设备指纹 ${item.fingerprint}${item.lastLatencyMs !== null ? ` · ${item.lastLatencyMs} ms` : ""}`}
                        </Text>
                      </View>
                      <Button disabled={!item.online} onPress={() => startControlSession(item)}>
                        连接桌面
                      </Button>
                    </View>
                  </CardPanel>
                </Card>
              ))}
            </View>
          );
        }}
      </View>
    </Scroll>
  );
}

export function DevicesScreen() {
  ensureAccountInitialized();

  return (
    <View style={{ flex: 1 }}>
      {() => {
        if (accountState()) return <WorkspaceShell />;
        if (accountLoading()) return null;
        if (!serviceSupported || moreOpen()) return <StandaloneDevicesView />;
        return <ServiceScreen onMore={() => moreOpen.set(true)} />;
      }}
    </View>
  );
}
