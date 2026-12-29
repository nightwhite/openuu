import { Badge, Button, Card, CardHeader, CardPanel, CardTitle } from "../components/UiPrimitives";
import { platform, Scroll, signal, Text, View } from "nsh";
import { getHostParams, openuuBridge } from "../state/bridge";
import { type HostStatus, screen, type TrustedDevice } from "../state/sessionStore";

/** The older screen also opens on Windows, which has no such permission. */
const mac = ["macos", "mac_os"].includes(String(getHostParams().platform ?? platform.os));

/** Sharing over the older account and six-digit server. */
export function HostMenuScreen() {
  const busy = signal(false);
  const status = signal<HostStatus | null>(null);
  const daemonOffline = signal<boolean>(false);
  const statusMessage = signal<string>("");
  const pairingCode = signal<string>("");
  const pairingUri = signal<string>("");
  const devices = signal<TrustedDevice[]>([]);

  const refresh = async () => {
    busy.set(true);
    statusMessage.set("");
    // Whether the background service answers and whether this Mac's device records can be read are two separate facts.
    // One failing must not claim the other stopped, and a failed read must not look like an empty list.
    try {
      status.set(JSON.parse(await openuuBridge.hostStatus()) as HostStatus);
      daemonOffline.set(false);
    } catch {
      status.set(null);
      daemonOffline.set(true);
    }
    try {
      const parsed = JSON.parse(await openuuBridge.listTrustedDevices());
      if (!Array.isArray(parsed)) throw new Error();
      devices.set(parsed as TrustedDevice[]);
    } catch {
      devices.set([]);
      statusMessage.set("无法读取已授权设备，请重试");
    } finally {
      busy.set(false);
    }
  };

  void refresh();

  const startHostDaemon = async () => {
    try {
      await openuuBridge.installAndStartHostd();
      await refresh();
    } catch (e) {
      statusMessage.set(e instanceof Error ? e.message : "启动后台共享服务失败");
    }
  };

  const startPair = async () => {
    try {
      const allowed = await openuuBridge.authorizeOwner("授权新设备连接此 Mac");
      if (allowed !== true) {
        statusMessage.set("未通过本机身份验证");
        return;
      }
      const raw = await openuuBridge.startPairing();
      const tok = JSON.parse(raw) as {
        code_6digit?: string;
        host_id?: string;
        host_name?: string;
        signal_url?: string;
        expires_at_unix?: number;
      };
      if (tok.code_6digit) pairingCode.set(tok.code_6digit);
      if (tok.host_id && tok.signal_url && tok.code_6digit) {
        pairingUri.set(
          `rsdesk://pair?hid=${encodeURIComponent(tok.host_id)}&name=${encodeURIComponent(tok.host_name ?? tok.host_id)}&sig=${encodeURIComponent(tok.signal_url)}&code=${tok.code_6digit}`,
        );
      }
    } catch {
      pairingCode.set("");
      statusMessage.set("后台共享服务未运行，请先启动本机共享服务");
    }
  };

  const revoke = async (id: string) => {
    if (busy()) return;
    busy.set(true);
    try {
      const allowed = await openuuBridge.authorizeOwner("撤销此设备对本机的控制权限");
      if (allowed !== true) {
        statusMessage.set("未通过本机身份验证");
        return;
      }
      if (!(await openuuBridge.revokeDevice(id))) throw new Error();
      await refresh();
    } catch {
      statusMessage.set("撤销权限失败，请重试");
    } finally {
      busy.set(false);
    }
  };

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
        <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
          <Text style={{ fontSize: 22, fontWeight: "700" }}>本机共享设置</Text>
          <Button variant="outline" disabled={busy()} onPress={() => screen.set("devices")}>
            返回
          </Button>
        </View>

        <Card>
          <CardHeader>
            <CardTitle>系统权限与连接状态</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 10 }}>
              {() => {
                if (daemonOffline()) {
                  return (
                    <View style={{ flexDirection: "row", gap: 8 }}>
                      <Badge variant="warning">后台服务未启动</Badge>
                    </View>
                  );
                }
                const st = status();
                return (
                  <View style={{ flexDirection: "row", gap: 8 }}>
                    <Badge variant={st?.screen_recording ? "success" : "warning"}>
                      {st?.screen_recording ? "屏幕录制已开启" : "需要屏幕录制权限"}
                    </Badge>
                    <Badge variant={st?.accessibility ? "success" : "warning"}>
                      {st?.accessibility ? "辅助功能已开启" : "需要辅助功能权限"}
                    </Badge>
                  </View>
                );
              }}
              {mac ? (
                <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                  同一网络里连不上？到「系统设置 › 隐私与安全性 › 本地网络」打开 OpenUU。
                </Text>
              ) : null}
              <View style={{ flexDirection: "row", gap: 10 }}>
                {() =>
                  daemonOffline() ? (
                    <Button onPress={() => void startHostDaemon()}>启动共享服务</Button>
                  ) : (
                    <Button onPress={() => void startPair()}>生成配对码</Button>
                  )
                }
                <Button variant="outline" onPress={() => void refresh()}>
                  刷新状态
                </Button>
              </View>
              {() =>
                pairingCode() ? (
                  <View style={{ gap: 4 }}>
                    <Text style={{ fontSize: 18, fontWeight: "700" }}>
                      {`一次性配对码：${pairingCode()}`}
                    </Text>
                    {pairingUri() ? (
                      <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
                        {pairingUri()}
                      </Text>
                    ) : null}
                  </View>
                ) : null
              }
            </View>
          </CardPanel>
        </Card>

        {() => statusMessage() ? <Text class="text-destructive-foreground">{statusMessage()}</Text> : null}
        <Card>
          <CardHeader>
            <CardTitle>已授权设备</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 10 }}>
              {() => {
                const list = devices();
                if (list.length === 0) {
                  if (busy()) return <Text>正在读取设备…</Text>;
                  if (statusMessage()) return null;
                  return (
                    <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                      暂无已授权的控制端设备
                    </Text>
                  );
                }
                return list.map((d) => (
                  <View
                    style={{
                      flexDirection: "row",
                      alignItems: "center",
                      justifyContent: "space-between",
                    }}
                  >
                    <View style={{ gap: 2, flex: 1 }}>
                      <Text style={{ fontSize: 15, fontWeight: "600", numberOfLines: 1 }}>{d.name}</Text>
                      <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                        {d.revoked ? "已撤销" : "正常授权"}
                      </Text>
                    </View>
                    {!d.revoked ? (
                      <Button variant="outline" disabled={busy()} onPress={() => void revoke(d.device_id)}>
                        撤销权限
                      </Button>
                    ) : null}
                  </View>
                ));
              }}
            </View>
          </CardPanel>
        </Card>
      </View>
    </Scroll>
  );
}
