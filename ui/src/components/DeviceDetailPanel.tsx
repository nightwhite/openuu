import { signal, Text, View } from "nsh";
import {
  Badge,
  Button,
  Card,
  CardHeader,
  CardPanel,
  CardTitle,
  Field,
  FieldLabel,
  ThemedInput as Input,
} from "./UiPrimitives";
import {
  accountState,
  devices,
  enrollModalOpen,
  isComputerDevice,
  renameDevice,
  revokeDevice,
  signOutCurrentDevice,
  toggleLocalMacSharing,
} from "../state/accountStore";
import type { AccountDevice } from "../state/bridge";
import { formFactor, screen, startControlSession } from "../state/sessionStore";

function platformLabel(platform: string): string {
  switch (platform) {
    case "mac_os":
      return "macOS";
    case "windows":
      return "Windows";
    case "ios":
      return "iPhone";
    case "ipad_os":
      return "iPad";
    case "android":
      return "Android";
    default:
      return "设备";
  }
}

function deviceRoleLabel(device: AccountDevice): string {
  if (isComputerDevice(device)) {
    if (device.platform === "windows") return "Windows 电脑";
    return device.platform === "mac_os" ? "Mac 电脑" : "电脑";
  }
  if (device.platform === "ipad_os") return "iPad 平板";
  if (device.platform === "ios") return "iPhone 手机";
  if (device.platform === "android") return "Android 设备";
  return "移动设备";
}

function shortDeviceCode(deviceId: string): string {
  const clean = deviceId.replace(/[^a-zA-Z0-9]/g, "").toUpperCase();
  const body = clean.slice(0, 12);
  if (body.length <= 4) return body || deviceId;
  return body.match(/.{1,4}/g)?.join("-") ?? body;
}

export function connectAccountMac(device: AccountDevice): void {
  const acct = accountState();
  if (!acct || !device.canBeControlled || !device.online || !device.sharingEnabled) return;
  startControlSession({
    hostId: device.deviceId,
    hostName: device.displayName,
    targetPlatform: device.platform,
    fingerprint: shortDeviceCode(device.deviceId),
    hostPubkeyB64: device.hostPubkeyB64,
    signalUrl: acct.signalUrl,
    online: device.online,
    lastLatencyMs: null,
    deviceId: acct.deviceId,
    deviceCertJson: acct.deviceCertJson,
    targetHostCertJson: device.deviceCertJson,
    knownRevocationSeq: acct.maxRevocationSeq,
    requiresAccountCert: true,
  });
}

export function DeviceDetailPanel(props: {
  deviceId: string;
  showBackButton?: boolean;
  onBack?: () => void;
}) {
  const currentDevice = (): AccountDevice | undefined =>
    devices().find((d) => d.deviceId === props.deviceId);

  const initial = currentDevice();
  const nameDraft = signal(initial?.displayName ?? "");
  const saveNotice = signal("");
  const actionError = signal("");
  const busy = signal(false);

  const onSaveName = async () => {
    const dev = currentDevice();
    if (!dev) return;
    const trimmed = nameDraft().trim();
    if (!trimmed) {
      actionError.set("请输入有效的设备备注名");
      return;
    }
    busy.set(true);
    actionError.set("");
    saveNotice.set("");
    const ok = await renameDevice(dev.deviceId, trimmed);
    if (ok) {
      saveNotice.set("已保存设备名称");
    } else {
      actionError.set("保存设备名称失败，请稍后重试");
    }
    busy.set(false);
  };

  const onToggleSharing = async () => {
    const dev = currentDevice();
    if (!dev) return;
    busy.set(true);
    actionError.set("");
    saveNotice.set("");
    const next = !dev.sharingEnabled;
    const ok = await toggleLocalMacSharing(next);
    if (ok) {
      saveNotice.set(next ? "已开启允许远程连接" : "已暂停远程连接");
    } else {
      actionError.set("切换远程连接状态失败");
    }
    busy.set(false);
  };

  const onRevoke = async () => {
    const dev = currentDevice();
    if (!dev) return;
    busy.set(true);
    actionError.set("");
    const ok = await revokeDevice(dev.deviceId);
    if (ok && props.onBack) {
      props.onBack();
    } else if (!ok) {
      actionError.set("移除设备失败，请确认网络后重试");
    }
    busy.set(false);
  };

  const onSignOut = async () => {
    busy.set(true);
    await signOutCurrentDevice();
    busy.set(false);
  };

  return (
    <View style={{ gap: 16 }}>
      {props.showBackButton && props.onBack ? (
        <View style={{ flexDirection: "row", alignItems: "center" }}>
          <Button variant="outline" onPress={props.onBack}>
            返回设备列表
          </Button>
        </View>
      ) : null}

      {() => {
        const dev = currentDevice();
        if (!dev) {
          return (
            <Card>
              <CardPanel>
                <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                  该设备已不在账户设备列表中。
                </Text>
              </CardPanel>
            </Card>
          );
        }
        const isComputer = isComputerDevice(dev);
        const isLocalMac = dev.platform === "mac_os" && dev.isCurrentDevice;
        const isRemoteComputer = isComputer && !dev.isCurrentDevice;
        const isLastDevice = devices().length <= 1;

        return (
          <View style={{ gap: 16 }}>
            <View style={{ gap: 6 }}>
              <View style={{ flexDirection: "row", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                <Text style={{ fontSize: 22, fontWeight: "700" }}>{dev.displayName}</Text>
                <Badge variant={dev.online ? "success" : "secondary"}>
                  {dev.online ? "在线" : "离线"}
                </Badge>
                {dev.isCurrentDevice ? <Badge variant="secondary">本机</Badge> : null}
              </View>
              <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                {`${platformLabel(dev.platform)} · ${dev.online ? "当前在线" : "当前离线"}`}
              </Text>
            </View>

            {isRemoteComputer ? (
              <Card>
                <CardPanel>
                  <View style={{ gap: 12 }}>
                    <View style={{ flexDirection: "row", alignItems: "center", gap: 12, flexWrap: "wrap" }}>
                      <Button
                        disabled={!dev.canBeControlled || !dev.online || !dev.sharingEnabled || busy()}
                        onPress={() => connectAccountMac(dev)}
                      >
                        {dev.platform === "windows" ? "连接应用" : "连接桌面"}
                      </Button>
                      <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                        {!dev.canBeControlled
                          ? "该电脑未启用被控功能。"
                          : !dev.online
                            ? "该电脑当前离线，联网后可直接发起连接。"
                            : !dev.sharingEnabled
                              ? "该电脑已暂停远程连接。"
                              : dev.platform === "windows"
                                ? "已与当前账户自动互信，连接后可选择应用窗口。"
                                : "已与当前账户自动互信，点击即可直连桌面。"}
                      </Text>
                    </View>
                  </View>
                </CardPanel>
              </Card>
            ) : null}

            {isLocalMac ? (
              <Card>
                <CardHeader>
                  <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
                    <CardTitle>允许远程连接</CardTitle>
                    <Badge variant={dev.sharingEnabled ? "success" : "secondary"}>
                      {dev.sharingEnabled ? "已开启" : "已暂停"}
                    </Badge>
                  </View>
                </CardHeader>
                <CardPanel>
                  <View style={{ gap: 12 }}>
                    <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                      {dev.sharingEnabled
                        ? "同一账户下的其他电脑、手机和平板可直接连接此电脑。"
                        : "已暂停接收远程连接，需要时可随时重新开启。"}
                    </Text>
                    <View style={{ flexDirection: "row", gap: 10, flexWrap: "wrap" }}>
                      <Button
                        variant={dev.sharingEnabled ? "outline" : "default"}
                        disabled={busy()}
                        onPress={() => void onToggleSharing()}
                      >
                        {dev.sharingEnabled ? "暂停远程连接" : "开启允许远程连接"}
                      </Button>
                      {formFactor() === "desktop" ? (
                        <Button variant="outline" onPress={() => screen.set("host")}>
                          系统权限状态
                        </Button>
                      ) : null}
                      <Button variant="outline" onPress={() => enrollModalOpen.set(true)}>
                        + 添加新设备
                      </Button>
                    </View>
                  </View>
                </CardPanel>
              </Card>
            ) : null}

            {!isComputer ? (
              <Card>
                <CardPanel>
                  <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                    此设备用于远程控制您账户下的电脑，已自动同步全部电脑列表。
                  </Text>
                </CardPanel>
              </Card>
            ) : null}

            <Card>
              <CardHeader>
                <CardTitle>设备信息与管理</CardTitle>
              </CardHeader>
              <CardPanel>
                <View style={{ gap: 12 }}>
                  <Field>
                    <FieldLabel>设备备注名</FieldLabel>
                    <View style={{ flexDirection: "row", gap: 8, alignItems: "center" }}>
                      <View style={{ flex: 1 }}>
                        <Input
                          accessibilityLabel="输入设备备注名"
                          placeholder="输入设备备注名"
                          value={nameDraft()}
                          onChange={(e) => nameDraft.set(e.value)}
                        />
                      </View>
                      <Button disabled={busy()} onPress={() => void onSaveName()}>
                        保存
                      </Button>
                    </View>
                  </Field>
                  {() =>
                    saveNotice() ? (
                      <Text style={{ fontSize: 12, color: "#15803d" }}>{saveNotice()}</Text>
                    ) : null
                  }
                  {() =>
                    actionError() ? (
                      <Text style={{ fontSize: 12, color: "#dc2626" }}>{actionError()}</Text>
                    ) : null
                  }
                  <View style={{ gap: 6, paddingTop: 4 }}>
                    <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                      {`设备类型：${deviceRoleLabel(dev)}`}
                    </Text>
                    <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                      {`设备编号：${shortDeviceCode(dev.deviceId)}`}
                    </Text>
                  </View>
                </View>
              </CardPanel>
            </Card>

            <Card>
              <CardHeader>
                <CardTitle>{dev.isCurrentDevice ? "本机账户操作" : "移除设备授权"}</CardTitle>
              </CardHeader>
              <CardPanel>
                <View style={{ gap: 10 }}>
                  <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                    {dev.isCurrentDevice
                      ? isLastDevice
                        ? "这是您账户下的最后一台设备，退出后需使用恢复密钥或通行密钥重新登录。"
                        : "退出后将清除本机登录凭据，并停止本机的远程连接共享。"
                      : "移除后将立即撤销此设备的访问权限并断开已有连接。"}
                  </Text>
                  {dev.isCurrentDevice ? (
                    <Button variant="outline" disabled={busy()} onPress={() => void onSignOut()}>
                      退出此设备
                    </Button>
                  ) : (
                    <Button variant="outline" disabled={busy()} onPress={() => void onRevoke()}>
                      移除此设备
                    </Button>
                  )}
                </View>
              </CardPanel>
            </Card>
          </View>
        );
      }}
    </View>
  );
}
