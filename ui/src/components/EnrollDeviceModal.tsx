import { signal, Text, View } from "nsh";
import { Badge, Button, Card, CardHeader, CardPanel, CardTitle } from "./UiPrimitives";
import { accountBridge } from "../state/bridge";
import { enrollModalOpen } from "../state/accountStore";

export function EnrollDeviceModal() {
  const qrUri = signal("");
  const errorMsg = signal("");
  const loading = signal(false);

  const generateCode = async () => {
    loading.set(true);
    errorMsg.set("");
    try {
      const res = await accountBridge.createQrEnrollment();
      qrUri.set(res.qrUri);
    } catch (e) {
      errorMsg.set(e instanceof Error ? e.message : "生成加入码失败");
    } finally {
      loading.set(false);
    }
  };

  if (!qrUri() && !loading() && !errorMsg()) {
    void generateCode();
  }

  return (
    <Card>
      <CardHeader>
        <View style={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
          <CardTitle>添加新设备到当前账户</CardTitle>
          <Button variant="outline" onPress={() => enrollModalOpen.set(false)}>
            关闭
          </Button>
        </View>
      </CardHeader>
      <CardPanel>
        <View style={{ gap: 12 }}>
          <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
            在新设备上选择“扫码加入已有账户”，使用下方一次性加入链接即可安全登录，2 分钟内有效。
          </Text>
          {() =>
            loading() ? (
              <Badge variant="secondary">正在生成一次性加入码…</Badge>
            ) : errorMsg() ? (
              <Text style={{ fontSize: 13, color: "#dc2626" }}>{errorMsg()}</Text>
            ) : qrUri() ? (
              <View class="rounded-(--radius-control) bg-secondary p-3" style={{ gap: 6 }}>
                <Badge variant="success">2 分钟内有效 · 仅限使用一次</Badge>
                <Text style={{ fontSize: 12 }}>{qrUri()}</Text>
              </View>
            ) : null
          }
          <View style={{ flexDirection: "row", gap: 10 }}>
            <Button variant="outline" disabled={loading()} onPress={generateCode}>
              刷新加入码
            </Button>
          </View>
        </View>
      </CardPanel>
    </Card>
  );
}
