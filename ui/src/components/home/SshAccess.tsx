import { effect, Text, untracked, View } from "nsh";
import { openuuBridge } from "../../state/bridge";
import { sshError } from "../../state/serviceErrors";
import { Button, Switch } from "../UiPrimitives";
import { whileVerifying, type SharingContext } from "./sharingActions";

const LABEL = "允许已配对的 Mac 用 SSH 连接";

/** Whether paired Macs may log in to this one over SSH, and what else that takes. */
export function SshAccess(props: { ctx: SharingContext }) {
  const service = props.ctx.service;
  const ssh = () => service.settings().ssh;
  const refresh = async () => service.apply(await openuuBridge.serviceSettings());
  const allow = (on: boolean) => void service.run("ssh", async () => {
    props.ctx.error.set("");
    try {
      // Only allowing it asks who is at the Mac.
      const set = openuuBridge.setSshAllowed(on);
      await (on ? whileVerifying(props.ctx, set) : set);
      await refresh();
    } catch (cause) {
      props.ctx.error.set(sshError(cause));
    }
  });

  // "远程登录" is switched on in System Settings, which tells nobody.
  effect(() => {
    if (!ssh()?.allowed || ssh()?.remoteLogin) return;
    const timer = setInterval(() => untracked(() => void refresh().catch(() => {})), 4000);
    return () => clearInterval(timer);
  });

  return (
    <View style={{ gap: 8 }}>
      <View style={{ flexDirection: "row", alignItems: "center", gap: 12 }}>
        <Text class="text-foreground" style={{ flex: 1, minWidth: 0, fontSize: 15, fontWeight: "600" }}>{LABEL}</Text>
        <Switch checked={ssh()?.allowed === true} label={LABEL} disabled={Boolean(service.pending())} onChange={allow} />
      </View>
      <If when={ssh()?.allowed && !ssh()?.remoteLogin}>
        <Text class="text-muted-foreground" style={{ fontSize: 14 }}>还要在“系统设置 → 通用 → 共享”里打开“远程登录”。</Text>
        <Button variant="outline" onPress={() => void openuuBridge.openSharingSettings()}>打开共享设置</Button>
      </If>
      <If when={ssh()?.allowed && ssh()?.remoteLogin}>
        <Text class="text-muted-foreground" style={{ fontSize: 14 }}>在另一台 Mac 的列表里点这台旁边的“SSH”。这台的登录名是 {ssh()?.user}。</Text>
      </If>
    </View>
  );
}
