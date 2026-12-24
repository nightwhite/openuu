import { signal, Text, View } from "nsh";
import { openuuBridge } from "../../state/bridge";
import type { Service } from "../../state/service";
import { Page } from "../Page";
import { Button, Card, CardHeader, CardTitle, Notice } from "../UiPrimitives";

/** What is set once and then left alone: the server, its key, and the older ways to connect. */
export function SettingsPage(props: { service: Service; onBack: () => void; onEditServer: () => void; onOlder: () => void }) {
  const error = signal("");
  const busy = () => Boolean(props.service.pending());
  const sharing = () => props.service.mac && props.service.settings().sharing;

  function showKey() {
    void props.service.run("key", async () => {
      error.set("");
      try {
        if (!await openuuBridge.showServiceKey()) error.set("没有显示密钥，请先通过本机身份验证");
      } catch {
        error.set("没能打开服务密钥窗口，请再试一次");
      }
    });
  }

  return (
    <Page title="设置" onBack={props.onBack}>
      <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>
      <Card>
        <CardHeader><CardTitle>服务器</CardTitle></CardHeader>
        <View style={{ gap: 12 }}>
          <Text class="text-foreground" style={{ fontSize: 15, userSelect: "text" }}>{props.service.settings().serverUrl}</Text>
          <Text class="text-muted-foreground" style={{ fontSize: 14 }}>
            {sharing() ? "共享打开时不能更改服务器。先在首页关掉「共享这台 Mac」。"
              : props.service.mac ? "其他设备要填同样的地址和密钥。" : "要和你的 Mac 填一样的地址和密钥。"}
          </Text>
          <View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}>
            <If when={props.service.mac}>
              <Button variant="outline" disabled={busy()} onPress={showKey}>查看服务密钥</Button>
            </If>
            <Button variant="outline" disabled={busy() || sharing()} onPress={props.onEditServer}>更改服务器</Button>
          </View>
        </View>
      </Card>
      <Card>
        <CardHeader><CardTitle>旧版连接方式</CardTitle></CardHeader>
        <View style={{ gap: 12 }}>
          <Text class="text-muted-foreground" style={{ fontSize: 14 }}>以前注册过 OpenUU 账户，或者在用 6 位配对码，才需要打开这里。</Text>
          <Button variant="outline" disabled={busy()} onPress={props.onOlder}>账户和 6 位配对码</Button>
        </View>
      </Card>
    </Page>
  );
}
