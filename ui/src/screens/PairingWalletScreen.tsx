import {
  Button,
  Card,
  CardHeader,
  CardPanel,
  CardTitle,
  Field,
  FieldLabel,
  ThemedInput as Input,
} from "../components/UiPrimitives";
import { Scroll, signal, Text, View } from "nsh";
import { openuuBridge } from "../state/bridge";
import { savedHosts, screen } from "../state/sessionStore";

export function PairingWalletScreen() {
  const walletSecret = signal("");
  const walletMessage = signal("");
  const pairCode = signal("");
  const hostIdInput = signal("");
  const signalServer = signal("https://signal.example.com");
  const qrStatus = signal("");

  const generateWallet = async () => {
    try {
      const secret = await openuuBridge.createWalletSecret();
      walletSecret.set(secret);
      walletMessage.set("已生成恢复密钥，请及时保存至密码钱包（1Password / Bitwarden / Apple 密码）。");
    } catch (e) {
      walletMessage.set(e instanceof Error ? e.message : "生成恢复密钥失败");
    }
  };

  const verifyWallet = async () => {
    try {
      const pk = await openuuBridge.importWalletSecret(walletSecret());
      walletMessage.set(`恢复密钥已校验（公钥摘要 ${pk.slice(0, 12)}…）`);
    } catch {
      walletMessage.set("密钥格式无效，请检查是否完整复制");
    }
  };

  const scanQrAndFill = async () => {
    try {
      const uri = await openuuBridge.scanQr();
      const parsed = await openuuBridge.parsePairingQr(uri);
      signalServer.set(parsed.signal_url);
      pairCode.set(parsed.code_6digit);
      hostIdInput.set(parsed.host_id);
      qrStatus.set(`已识别主机 ${parsed.host_name}（指纹 ${parsed.fingerprint}），正在确认配对…`);
      const res = await openuuBridge.pairHost({
        signalUrl: parsed.signal_url,
        hostId: parsed.host_id,
        hostName: parsed.host_name,
        hostPubkeyB64: parsed.host_pubkey_b64,
        code: parsed.code_6digit,
        deviceName: "我的设备",
      });
      savedHosts.set([
        ...savedHosts().filter((h) => h.hostId !== res.hostId),
        {
          hostId: res.hostId,
          hostName: res.hostName,
          fingerprint: res.fingerprint,
          hostPubkeyB64: res.hostPubkeyB64,
          signalUrl: res.signalUrl,
          online: true,
          lastLatencyMs: null,
        },
      ]);
      screen.set("devices");
    } catch (e) {
      qrStatus.set(e instanceof Error ? e.message : "扫码配对失败");
    }
  };

  const submitPairing = async () => {
    const code = pairCode().trim();
    if (code.length !== 6) {
      qrStatus.set("请输入 6 位数字配对码");
      return;
    }
    qrStatus.set("正在验证配对码…");
    try {
      const res = await openuuBridge.pairHost({
        signalUrl: signalServer().trim(),
        hostId: hostIdInput().trim(),
        code,
        deviceName: "我的设备",
      });
      savedHosts.set([
        ...savedHosts().filter((h) => h.hostId !== res.hostId),
        {
          hostId: res.hostId,
          hostName: res.hostName,
          fingerprint: res.fingerprint,
          hostPubkeyB64: res.hostPubkeyB64,
          signalUrl: res.signalUrl,
          online: true,
          lastLatencyMs: null,
        },
      ]);
      screen.set("devices");
    } catch (e) {
      qrStatus.set(e instanceof Error ? e.message : "配对失败，请确认被控端 Mac 在线且配对码未过期");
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
          <Text style={{ fontSize: 22, fontWeight: "700" }}>配对新 Mac 与钱包密钥</Text>
          <Button variant="outline" onPress={() => screen.set("devices")}>
            返回
          </Button>
        </View>

        <Card>
          <CardHeader>
            <CardTitle>扫码或输入配对码</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 12 }}>
              <Field>
                <FieldLabel>牵线服务地址</FieldLabel>
                <Input
                  defaultValue="https://signal.example.com"
                  onChange={(e) => signalServer.set(e.value)}
                  placeholder="https://你的域名或IP"
                />
              </Field>
              <Field>
                <FieldLabel>6 位配对码</FieldLabel>
                <Input
                  onChange={(e) => pairCode.set(e.value)}
                  placeholder="例如 482910"
                />
              </Field>
              <View style={{ flexDirection: "row", gap: 10 }}>
                <Button onPress={() => void submitPairing()}>确认配对</Button>
                <Button variant="outline" onPress={() => void scanQrAndFill()}>
                  扫码识别
                </Button>
              </View>
              {() => (qrStatus() ? <Text class="text-muted-foreground">{qrStatus()}</Text> : null)}
            </View>
          </CardPanel>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>密码钱包主人密钥</CardTitle>
          </CardHeader>
          <CardPanel>
            <View style={{ gap: 12 }}>
              <Input
                onChange={(e) => walletSecret.set(e.value)}
                placeholder="粘贴或生成 rsdesk-rk1:... 恢复密钥"
              />
              <View style={{ flexDirection: "row", gap: 10 }}>
                <Button onPress={() => void generateWallet()}>生成恢复密钥</Button>
                <Button variant="outline" onPress={() => void verifyWallet()}>
                  校验恢复密钥
                </Button>
              </View>
              {() => (walletSecret() ? <Text style={{ fontSize: 12 }}>{walletSecret()}</Text> : null)}
              {() => (walletMessage() ? <Text style={{ fontSize: 13 }}>{walletMessage()}</Text> : null)}
            </View>
          </CardPanel>
        </Card>
      </View>
    </Scroll>
  );
}
