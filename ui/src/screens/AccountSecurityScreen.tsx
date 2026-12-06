import { Scroll, signal, Text, View } from "nsh";
import {
  Badge,
  Button,
  Card,
  CardHeader,
  CardPanel,
  CardTitle,
} from "../components/UiPrimitives";
import {
  accountState,
  addPasskeyToCurrentAccount,
  confirmAddPasskeyAssertion,
  deletePasskey,
  initAccountState,
  needsAssertionConfirm,
  passkeys,
  refreshPasskeys,
  signOutCurrentDevice,
} from "../state/accountStore";
import { accountBridge } from "../state/bridge";
import { screen } from "../state/sessionStore";

export function AccountSecurityScreen() {
  const statusMsg = signal("");
  const revealedSecret = signal("");
  const busy = signal(false);

  void (async () => {
    if (!accountState()) {
      await initAccountState();
    }
    await refreshPasskeys();
  })();

  const onDeletePasskey = async (credId: string) => {
    busy.set(true);
    statusMsg.set("");
    try {
      const ok = await deletePasskey(credId);
      statusMsg.set(ok ? "已删除通行密钥" : "删除通行密钥失败");
    } catch (e) {
      statusMsg.set(e instanceof Error ? e.message : "删除通行密钥失败");
    } finally {
      busy.set(false);
    }
  };

  const onAddPasskey = async () => {
    busy.set(true);
    statusMsg.set("");
    const res = await addPasskeyToCurrentAccount();
    statusMsg.set(res.message);
    busy.set(false);
  };

  const onConfirmAddPasskey = async () => {
    busy.set(true);
    statusMsg.set("");
    const res = await confirmAddPasskeyAssertion();
    statusMsg.set(res.message);
    busy.set(false);
  };

  const onRevealSecret = async () => {
    busy.set(true);
    statusMsg.set("");
    try {
      const secret = await accountBridge.exportRecoverySecret();
      revealedSecret.set(secret);
      statusMsg.set("已通过本机验证，请将恢复密钥妥善保存到密码管理器。");
    } catch (e) {
      statusMsg.set(e instanceof Error ? e.message : "无法查看恢复密钥");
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
          maxWidth: 680,
          width: "100%",
          alignSelf: "center",
        }}
      >
        <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 12 }}>
          <View style={{ gap: 4 }}>
            <Text style={{ fontSize: 22, fontWeight: "700" }}>账户与安全</Text>
            <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
              {() => {
                const st = accountState();
                return st ? `账户编号 ${st.ownerShortId} · 当前设备 ${st.displayName}` : "当前未登录";
              }}
            </Text>
          </View>
          <Button variant="outline" onPress={() => screen.set("devices")}>
            返回设备列表
          </Button>
        </View>

        {() =>
          statusMsg() ? (
            <Card>
              <CardPanel>
                <Text style={{ fontSize: 13 }}>{statusMsg()}</Text>
              </CardPanel>
            </Card>
          ) : null
        }

        <Card>
          <CardHeader>
            <CardTitle>通行密钥管理</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 12 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                通行密钥保存在系统钥匙串或密码管理器中，可随时为新生态设备添加或移除。
              </Text>
              {() => {
                const list = passkeys();
                if (list.length === 0) {
                  return (
                    <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                      暂未绑定通行密钥。
                    </Text>
                  );
                }
                return (
                  <View style={{ gap: 10 }}>
                    {list.map((pk) => (
                      <View
                        class="rounded-(--radius-control) border border-border p-3"
                        style={{
                          flexDirection: "row",
                          alignItems: "center",
                          justifyContent: "space-between",
                          gap: 12,
                        }}
                      >
                        <View style={{ gap: 4, flex: 1 }}>
                          <View style={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                            <Text style={{ fontSize: 14, fontWeight: "600" }}>{pk.label}</Text>
                            <Badge variant={pk.has_vault_wrap ? "success" : "secondary"}>
                              {pk.has_vault_wrap ? "支持免密解锁" : "仅身份验证"}
                            </Badge>
                          </View>
                        </View>
                        <Button
                          variant="outline"
                          disabled={busy()}
                          onPress={() => onDeletePasskey(pk.cred_id_b64)}
                        >
                          删除
                        </Button>
                      </View>
                    ))}
                  </View>
                );
              }}
              <View style={{ flexDirection: "row", gap: 10 }}>
                <Button disabled={busy()} onPress={onAddPasskey}>
                  添加新通行密钥
                </Button>
                {() =>
                  needsAssertionConfirm() ? (
                    <Button variant="outline" disabled={busy()} onPress={onConfirmAddPasskey}>
                      再次验证完成绑定
                    </Button>
                  ) : null
                }
              </View>
            </View>
          </CardPanel>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>账户恢复密钥</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 12 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                当更换手机、重装系统或跨平台登录时，可使用恢复密钥找回全部设备信任关系。
              </Text>
              <View style={{ flexDirection: "row", gap: 10 }}>
                <Button variant="outline" disabled={busy()} onPress={onRevealSecret}>
                  验证并查看恢复密钥
                </Button>
              </View>
              {() =>
                revealedSecret() ? (
                  <View class="rounded-(--radius-control) bg-secondary p-3">
                    <Text style={{ fontSize: 12 }}>{revealedSecret()}</Text>
                  </View>
                ) : null
              }
            </View>
          </CardPanel>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>退出登录</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 10 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                退出后将清除本机保存的账户凭据，并停止本机的远程连接共享。
              </Text>
              <Button variant="outline" onPress={() => void signOutCurrentDevice()}>
                退出当前设备
              </Button>
            </View>
          </CardPanel>
        </Card>
      </View>
    </Scroll>
  );
}
