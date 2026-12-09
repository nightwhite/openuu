import { Scroll, signal, Text, View } from "nsh";
import { connectAccountMac, DeviceDetailPanel } from "../components/DeviceDetailPanel";
import { EnrollDeviceModal } from "../components/EnrollDeviceModal";
import { Badge, Button, Card, CardPanel } from "../components/UiPrimitives";
import {
  accountState,
  authNotice,
  computerDevices,
  devices,
  enrollModalOpen,
  isComputerDevice,
  lastCreatedRecoverySecret,
  mobileDevices,
  retryDirectorySync,
  selectedDevice,
  selectedDeviceId,
  syncStatus,
} from "../state/accountStore";
import type { AccountDevice } from "../state/bridge";
import { formFactor, screen } from "../state/sessionStore";

function SidebarDeviceRow(props: {
  device: AccountDevice;
  selected: boolean;
  onSelect: () => void;
}) {
  return (
    <View
      role="button"
      onPress={props.onSelect}
      class={
        props.selected
          ? "rounded-(--radius-control) bg-secondary px-3 py-2.5"
          : "rounded-(--radius-control) px-3 py-2.5"
      }
      style={{
        flexDirection: "row",
        alignItems: "center",
        justifyContent: "space-between",
        gap: 8,
      }}
    >
      <View style={{ flexDirection: "row", alignItems: "center", gap: 8, flex: 1 }}>
        <View
          style={{
            width: 8,
            height: 8,
            borderRadius: 999,
            backgroundColor: !props.device.online
              ? "#9ca3af"
              : isComputerDevice(props.device) && !props.device.sharingEnabled
                ? "#eab308"
                : "#16a34a",
          }}
        />
        <Text style={{ fontSize: 13, fontWeight: props.selected ? "700" : "500" }}>
          {props.device.displayName}
        </Text>
      </View>
      <View style={{ flexDirection: "row", alignItems: "center", gap: 4 }}>
        {props.device.isCurrentDevice ? <Badge variant="secondary">本机</Badge> : null}
        {!props.device.online ? (
          <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
            离线
          </Text>
        ) : null}
      </View>
    </View>
  );
}

function RecoveryKeyBackupBanner() {
  return (
    <>
      {() => {
        const secret = lastCreatedRecoverySecret();
        if (!secret) return null;
        const notice = authNotice();
        return (
          <Card>
            <CardPanel>
              <View style={{ gap: 10 }}>
                <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
                  <Text style={{ fontSize: 14, fontWeight: "700" }}>请妥善保存账户恢复密钥</Text>
                  <Button
                    variant="outline"
                    onPress={() => {
                      lastCreatedRecoverySecret.set("");
                      authNotice.set("");
                    }}
                  >
                    我已保存
                  </Button>
                </View>
                {notice ? (
                  <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                    {notice}
                  </Text>
                ) : (
                  <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                    建议立即存入系统密码本或密码管理器，用于更换设备或找回账户。
                  </Text>
                )}
                <Text style={{ fontSize: 12, fontWeight: "600" }}>{secret}</Text>
              </View>
            </CardPanel>
          </Card>
        );
      }}
    </>
  );
}

function WideWorkspace() {
  return (
    <View style={{ flex: 1, flexDirection: "row" }}>
      <View
        class="border-r border-border bg-card"
        style={{
          width: 264,
          paddingTop: "calc(env(safe-area-inset-top) + 14px)",
          paddingBottom: "calc(env(safe-area-inset-bottom) + 14px)",
          paddingLeft: 14,
          paddingRight: 14,
          gap: 12,
        }}
      >
        <View style={{ gap: 8 }}>
          <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
            <Text style={{ fontSize: 17, fontWeight: "700" }}>openuu</Text>
            <Button variant="outline" onPress={() => screen.set("account_security")}>
              账户与安全
            </Button>
          </View>
          <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
            <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
              {() => {
                const st = accountState();
                return st ? `账户 ${st.ownerShortId}` : "";
              }}
            </Text>
            {() => (
              <Badge variant={syncStatus() === "synced" ? "success" : "warning"}>
                {syncStatus() === "synced"
                  ? "已同步"
                  : syncStatus() === "auth_required"
                    ? "需要验证"
                    : "重连中"}
              </Badge>
            )}
          </View>
        </View>

        <Scroll style={{ flex: 1 }}>
          <View style={{ gap: 16 }}>
            <View style={{ gap: 6 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 12, fontWeight: "600" }}>
                {() => `我的电脑 (${computerDevices().length})`}
              </Text>
              {() => {
                const computers = computerDevices();
                const selId = selectedDevice()?.deviceId ?? null;
                if (computers.length === 0) {
                  return (
                    <Text class="text-muted-foreground" style={{ fontSize: 12, paddingLeft: 6 }}>
                      暂无 Mac 电脑
                    </Text>
                  );
                }
                return (
                  <View style={{ gap: 4 }}>
                    {computers.map((d) => (
                      <SidebarDeviceRow
                        device={d}
                        selected={selId === d.deviceId}
                        onSelect={() => {
                          enrollModalOpen.set(false);
                          selectedDeviceId.set(d.deviceId);
                        }}
                      />
                    ))}
                  </View>
                );
              }}
            </View>

            <View style={{ gap: 6 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 12, fontWeight: "600" }}>
                {() => `手机与平板 (${mobileDevices().length})`}
              </Text>
              {() => {
                const mobiles = mobileDevices();
                const selId = selectedDevice()?.deviceId ?? null;
                if (mobiles.length === 0) {
                  return (
                    <Text class="text-muted-foreground" style={{ fontSize: 12, paddingLeft: 6 }}>
                      暂无移动设备
                    </Text>
                  );
                }
                return (
                  <View style={{ gap: 4 }}>
                    {mobiles.map((d) => (
                      <SidebarDeviceRow
                        device={d}
                        selected={selId === d.deviceId}
                        onSelect={() => {
                          enrollModalOpen.set(false);
                          selectedDeviceId.set(d.deviceId);
                        }}
                      />
                    ))}
                  </View>
                );
              }}
            </View>
          </View>
        </Scroll>

        <View style={{ paddingTop: 4 }}>
          <Button onPress={() => enrollModalOpen.set(true)}>+ 添加新设备</Button>
        </View>
      </View>

      <Scroll style={{ flex: 1 }}>
        <View
          style={{
            padding: 24,
            paddingTop: "calc(env(safe-area-inset-top) + 20px)",
            paddingBottom: "calc(env(safe-area-inset-bottom) + 24px)",
            gap: 16,
            maxWidth: 720,
            width: "100%",
          }}
        >
          {() =>
            syncStatus() !== "synced" ? (
              <Card>
                <CardPanel>
                  <View
                    style={{
                      flexDirection: "row",
                      alignItems: "center",
                      justifyContent: "space-between",
                      gap: 8,
                    }}
                  >
                    <View style={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                      <Badge variant="warning">
                        {syncStatus() === "auth_required"
                          ? "需要验证身份"
                          : "未连接服务器 · 重连中"}
                      </Badge>
                      <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                        {syncStatus() === "auth_required"
                          ? "身份验证已取消，请重新验证以恢复同步"
                          : "当前展示本地缓存的设备列表"}
                      </Text>
                    </View>
                    {syncStatus() === "auth_required" ? (
                      <Button variant="outline" onPress={() => retryDirectorySync()}>
                        重新验证
                      </Button>
                    ) : null}
                  </View>
                </CardPanel>
              </Card>
            ) : null
          }

          <RecoveryKeyBackupBanner />

          {() => (enrollModalOpen() ? <EnrollDeviceModal /> : null)}

          {() => {
            const selId = selectedDeviceId();
            if (!selId) {
              return (
                <Card>
                  <CardPanel>
                    <View style={{ gap: 10 }}>
                      <Text style={{ fontSize: 15, fontWeight: "600" }}>当前账户还没有设备</Text>
                      <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                        点击左下角“添加新设备”，将您的 Mac、手机或平板加入到同一账户。
                      </Text>
                    </View>
                  </CardPanel>
                </Card>
              );
            }
            return <DeviceDetailPanel deviceId={selId} />;
          }}
        </View>
      </Scroll>
    </View>
  );
}

function MobileWorkspace() {
  const detailDeviceId = signal<string | null>(null);

  return (
    <Scroll style={{ flex: 1 }}>
      <View
        style={{
          padding: 16,
          paddingTop: "calc(env(safe-area-inset-top) + 16px)",
          paddingBottom: "calc(env(safe-area-inset-bottom) + 24px)",
          gap: 16,
        }}
      >
        {() => {
          const activeDetailId = detailDeviceId();
          if (activeDetailId) {
            return (
              <DeviceDetailPanel
                deviceId={activeDetailId}
                showBackButton
                onBack={() => detailDeviceId.set(null)}
              />
            );
          }

          const st = accountState();
          const computers = computerDevices();
          const mobiles = mobileDevices();
          return (
            <View style={{ gap: 16 }}>
              <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
                <View style={{ gap: 2 }}>
                  <Text style={{ fontSize: 20, fontWeight: "700" }}>openuu</Text>
                  <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                    {st ? `账户 ${st.ownerShortId}` : ""}
                  </Text>
                </View>
                <View style={{ flexDirection: "row", gap: 8 }}>
                  <Button variant="outline" onPress={() => screen.set("account_security")}>
                    账户
                  </Button>
                  <Button onPress={() => enrollModalOpen.set(true)}>+ 添加</Button>
                </View>
              </View>

              <RecoveryKeyBackupBanner />

              {syncStatus() !== "synced" ? (
                <Card>
                  <CardPanel>
                    <View
                      style={{
                        flexDirection: "row",
                        alignItems: "center",
                        justifyContent: "space-between",
                        gap: 8,
                      }}
                    >
                      <Badge variant="warning">
                        {syncStatus() === "auth_required"
                          ? "需要验证身份"
                          : "未连接服务器 · 重连中"}
                      </Badge>
                      {syncStatus() === "auth_required" ? (
                        <Button variant="outline" onPress={() => retryDirectorySync()}>
                          重新验证
                        </Button>
                      ) : null}
                    </View>
                  </CardPanel>
                </Card>
              ) : null}

              {enrollModalOpen() ? <EnrollDeviceModal /> : null}

              <View style={{ gap: 10 }}>
                <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600" }}>
                  {`我的电脑 (${computers.length})`}
                </Text>
                {computers.length === 0 ? (
                  <Card>
                    <CardPanel>
                      <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                        暂无电脑设备，在电脑端登录同一账户后将自动显示。
                      </Text>
                    </CardPanel>
                  </Card>
                ) : (
                  computers.map((d) => (
                    <Card>
                      <CardPanel>
                        <View
                          style={{
                            flexDirection: "row",
                            alignItems: "center",
                            justifyContent: "space-between",
                            gap: 10,
                          }}
                        >
                          <View
                            role="button"
                            onPress={() => detailDeviceId.set(d.deviceId)}
                            style={{ gap: 4, flex: 1 }}
                          >
                            <View style={{ flexDirection: "row", alignItems: "center", gap: 6 }}>
                              <Text style={{ fontSize: 15, fontWeight: "600" }}>{d.displayName}</Text>
                              <Badge variant={d.online ? "success" : "secondary"}>
                                {d.online ? "在线" : "离线"}
                              </Badge>
                              {d.isCurrentDevice ? <Badge variant="secondary">本机</Badge> : null}
                            </View>
                            <Text class="text-muted-foreground" style={{ fontSize: 12 }}>
                              {!d.canBeControlled ? "该电脑未启用被控功能" : d.online ? "点击连接即可远程控制" : "电脑当前离线"}
                            </Text>
                          </View>
                          {d.isCurrentDevice ? (
                            <Button variant="outline" onPress={() => detailDeviceId.set(d.deviceId)}>
                              设置
                            </Button>
                          ) : (
                            <Button
                              disabled={!d.canBeControlled || !d.online || !d.sharingEnabled}
                              onPress={() => connectAccountMac(d)}
                            >
                              连接
                            </Button>
                          )}
                        </View>
                      </CardPanel>
                    </Card>
                  ))
                )}
              </View>

              <View style={{ gap: 10 }}>
                <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600" }}>
                  {`手机与平板 (${mobiles.length})`}
                </Text>
                {mobiles.map((d) => (
                  <Card>
                    <CardPanel>
                      <View
                        style={{
                          flexDirection: "row",
                          alignItems: "center",
                          justifyContent: "space-between",
                          gap: 10,
                        }}
                      >
                        <View style={{ gap: 4, flex: 1 }}>
                          <View style={{ flexDirection: "row", alignItems: "center", gap: 6 }}>
                            <Text style={{ fontSize: 15, fontWeight: "600" }}>{d.displayName}</Text>
                            {d.isCurrentDevice ? <Badge variant="secondary">本机</Badge> : null}
                            <Badge variant={d.online ? "success" : "secondary"}>
                              {d.online ? "在线" : "离线"}
                            </Badge>
                          </View>
                        </View>
                        <Button variant="outline" onPress={() => detailDeviceId.set(d.deviceId)}>
                          管理
                        </Button>
                      </View>
                    </CardPanel>
                  </Card>
                ))}
              </View>
            </View>
          );
        }}
      </View>
    </Scroll>
  );
}

export function WorkspaceShell() {
  return (
    <View style={{ flex: 1 }}>
      {() => (formFactor() === "phone" ? <MobileWorkspace /> : <WideWorkspace />)}
    </View>
  );
}
