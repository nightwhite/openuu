import { cleanup, signal, Text, View } from "nsh";
import { openuuBridge, serviceOrigin, type ServiceSettings } from "../../state/bridge";
import { setupError } from "../../state/serviceErrors";
import { Button, Field, FieldLabel, Notice, ThemedInput } from "../UiPrimitives";

/** The one thing every device fills in once: where the service is and the key to it. */
export function SetupForm(props: { serverUrl: string; mac: boolean; notice?: string; onSaved: (settings: ServiceSettings) => void; onOlder?: () => void }) {
  const address = signal(props.serverUrl);
  const key = signal("");
  const error = signal("");
  const connecting = signal(false);
  let disposed = false;
  cleanup(() => {
    disposed = true;
    key.set("");
  });

  async function connect() {
    if (connecting()) return;
    const serverUrl = serviceOrigin(address());
    const serviceKey = key().trim();
    if (!serverUrl || (serviceKey.length >= 24 && serverUrl.toLowerCase().includes(serviceKey.toLowerCase()))) {
      error.set("请填写 HTTPS 服务器地址，例如 https://服务器IP:9443");
      return;
    }
    if (/^\d{4}\s?\d{4}$/.test(serviceKey)) {
      error.set("这里要填服务密钥，8 位授权码在下一步填写");
      return;
    }
    if (!/^[a-zA-Z0-9_-]{24,128}$/.test(serviceKey)) {
      error.set("服务密钥需为 24 至 128 位，只能包含英文字母、数字、下划线和短横线");
      return;
    }
    connecting.set(true);
    error.set("");
    try {
      const saved = openuuBridge.configureService(serverUrl, serviceKey);
      key.set("");
      const settings = await saved;
      props.onSaved(settings);
    } catch (cause) {
      if (!disposed) error.set(setupError(cause));
    } finally {
      if (!disposed) connecting.set(false);
    }
  }

  return (
    <View style={{ gap: 16 }}>
      <Text class="text-muted-foreground" style={{ fontSize: 15 }}>
        {props.mac
          ? "每台设备只填一次，地址和密钥都一样。下一步可以输入另一台 Mac 的授权码来控制它，也可以共享这台 Mac。"
          : "每台设备只填一次，地址和密钥都一样。下一步输入 Mac 上显示的授权码，就能看到它的画面。"}
      </Text>
      <Field>
        <FieldLabel>服务器地址</FieldLabel>
        <ThemedInput accessibilityLabel="服务器地址" placeholder="https://服务器IP:9443" keyboardType="url"
          autoCapitalize="none" autoCorrect={false} readonly={connecting()}
          value={address()} onChange={(e) => address.set(e.value)} />
      </Field>
      <Field>
        <FieldLabel>服务密钥</FieldLabel>
        <ThemedInput accessibilityLabel="服务密钥" placeholder="请输入服务密钥" masked autoComplete="off"
          autoCapitalize="none" autoCorrect={false} readonly={connecting()}
          value={key()} onChange={(e) => key.set(e.value)} returnKeyType="go" onSubmit={() => void connect()} />
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
          在已经设好的 Mac 上，打开「设置」就能查看。
        </Text>
      </Field>
      <If when={error() || props.notice}>{(text) => <Notice>{text()}</Notice>}</If>
      <Button large disabled={connecting()} onPress={() => void connect()}>
        {connecting() ? "正在连接…" : "连接服务器"}
      </Button>
      <If when={props.onOlder}>
        <View style={{ flexDirection: "row", justifyContent: "center" }}>
          <Button variant="ghost" disabled={connecting()} onPress={() => props.onOlder?.()}>用旧版账户或 6 位配对码</Button>
        </View>
      </If>
    </View>
  );
}
