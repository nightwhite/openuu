import { Scroll, signal, Text, View } from "nsh";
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
} from "../components/UiPrimitives";
import {
  authError,
  authNotice,
  confirmPasskeyRegistrationAssertion,
  createAccountWithPasskey,
  createAccountWithRecoveryKey,
  joinWithQr,
  needsAssertionConfirm,
  needsRecoveryUnlock,
  passkeyCapability,
  probeServer,
  serverInfo,
  signInWithPasskey,
  signInWithRecoveryKey,
} from "../state/accountStore";
import { openuuBridge } from "../state/bridge";
import { screen } from "../state/sessionStore";

export function AuthScreen() {
  const serverUrl = signal("https://signal.example.com");
  const deviceName = signal("我的设备");
  const recoverySecretInput = signal("");
  const qrUriInput = signal("");
  const mode = signal<"main" | "recovery" | "qr">("main");
  const busy = signal(false);

  const onProbe = async () => {
    busy.set(true);
    await probeServer(serverUrl());
    busy.set(false);
  };

  const onPasskeyLogin = async () => {
    busy.set(true);
    await signInWithPasskey(serverUrl(), deviceName());
    busy.set(false);
  };

  const onPasskeyCreate = async () => {
    busy.set(true);
    await createAccountWithPasskey(serverUrl(), deviceName());
    busy.set(false);
  };

  const onConfirmAssertion = async () => {
    busy.set(true);
    await confirmPasskeyRegistrationAssertion(serverUrl(), deviceName());
    busy.set(false);
  };

  const onRecoveryLogin = async () => {
    if (!recoverySecretInput().trim()) {
      authError.set("请输入或从密码管理器填充恢复密钥");
      return;
    }
    busy.set(true);
    await signInWithRecoveryKey(serverUrl(), deviceName(), recoverySecretInput());
    busy.set(false);
  };

  const onRecoveryCreate = async () => {
    busy.set(true);
    await createAccountWithRecoveryKey(serverUrl(), deviceName(), recoverySecretInput());
    busy.set(false);
  };

  const onJoinQr = async () => {
    if (!qrUriInput().trim()) {
      authError.set("请扫码或粘贴已有设备生成的加入链接");
      return;
    }
    busy.set(true);
    await joinWithQr(qrUriInput(), deviceName());
    busy.set(false);
  };

  const onScanQr = async () => {
    try {
      const uri = await openuuBridge.scanQr();
      qrUriInput.set(uri);
      await onJoinQr();
    } catch (e) {
      authError.set(e instanceof Error ? e.message : "扫码未完成");
    }
  };

  return (
    <Scroll style={{ flex: 1 }}>
      <View
        style={{
          padding: 24,
          paddingTop: "calc(env(safe-area-inset-top) + 24px)",
          paddingBottom: "calc(env(safe-area-inset-bottom) + 28px)",
          gap: 16,
          maxWidth: 560,
          alignSelf: "center",
          width: "100%",
        }}
      >
        <View style={{ gap: 6 }}>
          <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
            <Text style={{ fontSize: 24, fontWeight: "700" }}>登录或创建账户</Text>
            <Button variant="outline" disabled={busy()} onPress={() => screen.set("devices")}>返回</Button>
          </View>
          <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
            同一账户下的 Mac、手机与平板自动互信，无需每次扫码配对。
          </Text>
        </View>

        {() =>
          authNotice() ? (
            <Card>
              <CardPanel>
                <View style={{ gap: 8 }}>
                  <Badge variant="warning">提示</Badge>
                  <Text style={{ fontSize: 13 }}>{authNotice()}</Text>
                </View>
              </CardPanel>
            </Card>
          ) : null
        }

        {() =>
          authError() ? (
            <Card>
              <CardPanel>
                <Text style={{ fontSize: 13, color: "#dc2626" }}>{authError()}</Text>
              </CardPanel>
            </Card>
          ) : null
        }

        <Card>
          <CardHeader>
            <CardTitle>连接同步服务器</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 12 }}>
              <Field>
                <FieldLabel>服务器地址</FieldLabel>
                <Input
                  placeholder="例如 https://openuu.example.com"
                  value={serverUrl()}
                  onChange={(e) => serverUrl.set(e.value)}
                />
              </Field>
              <Field>
                <FieldLabel>本机设备备注名</FieldLabel>
                <Input
                  placeholder="例如 办公室 MacBook"
                  value={deviceName()}
                  onChange={(e) => deviceName.set(e.value)}
                />
              </Field>
              <View style={{ flexDirection: "row", gap: 10, alignItems: "center" }}>
                <Button disabled={busy()} onPress={onProbe}>
                  连接服务器
                </Button>
                {() =>
                  serverInfo() ? <Badge variant="success">服务器已就绪</Badge> : null
                }
              </View>
            </View>
          </CardPanel>
        </Card>

        {() => {
          const info = serverInfo();
          const cap = passkeyCapability();
          const passkeyReady = Boolean(info?.passkeyEnabled && cap.supported && cap.domainMatched);
          return (
            <Card>
              <CardHeader>
                <CardTitle>通行密钥（推荐）</CardTitle>
              </CardHeader>
              <CardPanel>
                <View style={{ gap: 12 }}>
                  <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                    通过系统钥匙串或密码管理器一键验证面容或指纹，自动同步登录全部设备。
                  </Text>
                  <View style={{ flexDirection: "row", gap: 10, flexWrap: "wrap" }}>
                    <Button disabled={!passkeyReady || busy()} onPress={onPasskeyLogin}>
                      使用通行密钥登录
                    </Button>
                    <Button
                      variant="outline"
                      disabled={!passkeyReady || busy()}
                      onPress={onPasskeyCreate}
                    >
                      使用通行密钥创建账户
                    </Button>
                  </View>
                  {() =>
                    needsAssertionConfirm() ? (
                      <View style={{ gap: 8, paddingTop: 4 }}>
                        <Button disabled={busy()} onPress={onConfirmAssertion}>
                          再次验证以完成绑定
                        </Button>
                      </View>
                    ) : null
                  }
                </View>
              </CardPanel>
            </Card>
          );
        }}

        <Card>
          <CardHeader>
            <CardTitle>其他登录方式</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 12 }}>
              <View style={{ flexDirection: "row", gap: 10, flexWrap: "wrap" }}>
                <Button
                  variant={mode() === "recovery" || needsRecoveryUnlock() ? "default" : "outline"}
                  onPress={() => mode.set("recovery")}
                >
                  使用恢复密钥登录
                </Button>
                <Button
                  variant={mode() === "qr" ? "default" : "outline"}
                  onPress={() => mode.set("qr")}
                >
                  扫码加入已有账户
                </Button>
                <Button variant="outline" onPress={() => screen.set("pairing")}>
                  临时单机配对
                </Button>
              </View>

              {() =>
                mode() === "recovery" || needsRecoveryUnlock() ? (
                  <View style={{ gap: 10, paddingTop: 4 }}>
                    <Field>
                      <FieldLabel>恢复密钥（可从 Apple 密码、Chrome 或密码管理器填充）</FieldLabel>
                      <Input
                        placeholder="rsdesk-rk1:..."
                        value={recoverySecretInput()}
                        onChange={(e) => recoverySecretInput.set(e.value)}
                      />
                    </Field>
                    <View style={{ flexDirection: "row", gap: 10, flexWrap: "wrap" }}>
                      <Button disabled={busy()} onPress={onRecoveryLogin}>
                        登录已有账户
                      </Button>
                      <Button variant="outline" disabled={busy()} onPress={onRecoveryCreate}>
                        生成新恢复密钥并创建账户
                      </Button>
                    </View>
                  </View>
                ) : null
              }

              {() =>
                mode() === "qr" ? (
                  <View style={{ gap: 10, paddingTop: 4 }}>
                    <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                      在已登录设备上点击“添加新设备”，扫描或粘贴生成的短期加入码。
                    </Text>
                    <Field>
                      <FieldLabel>加入链接</FieldLabel>
                      <Input
                        placeholder="rsdesk://enroll?..."
                        value={qrUriInput()}
                        onChange={(e) => qrUriInput.set(e.value)}
                      />
                    </Field>
                    <View style={{ flexDirection: "row", gap: 10, flexWrap: "wrap" }}>
                      {() =>
                        openuuBridge.isEmbeddedMobile() ? (
                          <Button disabled={busy()} onPress={onScanQr}>
                            打开相机扫码
                          </Button>
                        ) : null
                      }
                      <Button variant="outline" disabled={busy()} onPress={onJoinQr}>
                        确认加入账户
                      </Button>
                    </View>
                  </View>
                ) : null
              }
            </View>
          </CardPanel>
        </Card>
      </View>
    </Scroll>
  );
}
