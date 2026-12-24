import { signal, Text, View } from "nsh";
import { Page } from "../components/Page";
import { Button, Notice } from "../components/UiPrimitives";
import { openuuBridge } from "../state/bridge";
import { screen, type TrustedDevice } from "../state/sessionStore";

const kinds: Record<string, string> = { ios: "iPhone", ipad_os: "iPad", mac_os: "Mac", android: "Android 设备", windows: "Windows 电脑" };

/** Tells devices with the same name apart. */
function detail(device: TrustedDevice): string {
  const added = device.created_at ? new Date(device.created_at * 1000) : null;
  return [kinds[device.platform], added ? `${added.getFullYear()} 年 ${added.getMonth() + 1} 月 ${added.getDate()} 日添加` : ""]
    .filter(Boolean).join("，");
}

/** The devices that can control this Mac without a code, and taking that back. */
export function AllowedDevicesScreen() {
  const devices = signal<TrustedDevice[]>([]);
  const state = signal<"loading" | "ready" | "failed">("loading");
  const busy = signal("");
  const error = signal("");

  async function load() {
    state.set("loading");
    try {
      const list = JSON.parse(await openuuBridge.listTrustedDevices()) as TrustedDevice[];
      if (!Array.isArray(list)) throw new Error();
      devices.set(list.filter((device) => !device.revoked));
      state.set("ready");
    } catch {
      devices.set([]);
      state.set("failed");
    }
  }
  void load();

  async function revoke(device: TrustedDevice) {
    if (busy()) return;
    busy.set(device.device_id);
    error.set("");
    try {
      if (await openuuBridge.authorizeOwner(`不再允许「${device.name}」控制这台 Mac`) !== true) {
        error.set("没有通过本机身份验证，什么都没有改");
        return;
      }
      if (!await openuuBridge.revokeDevice(device.device_id)) throw new Error();
      devices.update((list) => list.filter((item) => item.device_id !== device.device_id));
      await load();
    } catch {
      error.set(`没能移除「${device.name}」，请再试一次`);
    } finally {
      busy.set("");
    }
  }

  return (
    <Page title="允许控制这台 Mac 的设备" onBack={() => screen.set("devices")}>
      <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>
      <If when={state() === "failed"}>
        <Notice>没能读取设备列表，请再试一次。</Notice>
        <Button large onPress={() => void load()}>再试一次</Button>
      </If>
      <If when={state() === "loading" && !devices().length}>
        <Text class="text-muted-foreground" style={{ fontSize: 15 }}>正在读取设备…</Text>
      </If>
      <If when={state() === "ready"}>
        <Text class="text-muted-foreground" style={{ fontSize: 15 }}>
          {devices().length ? "这些设备点名字就能连，不用授权码。移除后要重新输一次授权码。"
            : "还没有设备。在首页点「显示授权码」，在另一台设备上输入，它就会出现在这里。"}
        </Text>
      </If>
      <If when={devices().length}>
        <View class="overflow-hidden rounded-(--radius-container) border border-border bg-card">
          <Each of={devices()} key={(device) => device.device_id}>{(device, index) => (
            <View class={`flex-row items-center gap-3 px-4 py-3 ${index() ? "border-t border-border" : ""}`} style={{ minHeight: 60 }}>
              <View style={{ flex: 1, minWidth: 0, gap: 2 }}>
                <Text class="text-foreground" style={{ fontSize: 16, fontWeight: "600", numberOfLines: 1 }}>{device().name}</Text>
                <If when={detail(device())}>
                  {(text) => <Text class="text-muted-foreground" style={{ fontSize: 13 }}>{text()}</Text>}
                </If>
              </View>
              <View>
                <Button variant="outline" disabled={Boolean(busy())} accessibilityLabel={`移除 ${device().name}`} onPress={() => void revoke(device())}>
                  {busy() === device().device_id ? "正在移除…" : "移除"}
                </Button>
              </View>
            </View>
          )}</Each>
        </View>
      </If>
    </Page>
  );
}
