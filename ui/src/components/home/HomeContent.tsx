import { computed, signal, Text, View } from "nsh";
import { Plus, Settings } from "lucide";
import type { PairedHost, PairedHostStatus } from "../../state/bridge";
import type { PairOutcome, Service } from "../../state/service";
import type { HomeView } from "../../state/homeService";
import { screen } from "../../state/sessionStore";
import { Page } from "../Page";
import { Button, Notice } from "../UiPrimitives";
import { CodeEntry } from "./CodeEntry";
import { MacList } from "./MacList";
import { SharingCard } from "./SharingCard";
import { SshCommand } from "./SshCommand";

export function codeEntryElement(service: Service, onPair: (code: string) => Promise<PairOutcome | null>) {
  return <CodeEntry busy={Boolean(service.pending())} pairing={service.pending() === "pair"} onPair={onPair} />;
}

export function HomeContent(props: {
  mac: boolean;
  service: Service;
  macs: () => PairedHost[];
  status: () => Record<string, PairedHostStatus>;
  error: () => string;
  onOpen: (target: PairedHost) => void;
  onGo: (next: HomeView) => void;
  onPair: (code: string) => Promise<PairOutcome | null>;
}) {
  const now = props.service.settings;
  const busy = () => Boolean(props.service.pending());
  const first = computed(() => !props.macs().length && !now().sharing);
  /** The Mac whose SSH command was last asked for. A new object each time, so asking again asks again. */
  const ssh = signal<{ mac: PairedHost } | null>(null);
  return (
    <Page narrow={first() && !props.mac} title={!first() ? "可以控制的 Mac" : props.mac ? "控制另一台 Mac" : "输入 Mac 的授权码"}
      above={!first() ? undefined : props.mac ? "第 2 步，共 2 步：输入授权码，或打开下面的共享" : "第 2 步，共 2 步"}
      action={<Button variant="outline" icon={Settings} disabled={busy()} onPress={() => props.onGo("settings")}>设置</Button>}>
      <If when={props.error()}>{(text) => <Notice>{text()}</Notice>}</If>
      <If when={props.mac && now().hostReloadFailed}>
        <Notice kind="info">服务器连上了，但这台 Mac 的共享服务没有响应。控制别的 Mac 不受影响。</Notice>
      </If>
      <If when={first()} else={
        <View style={{ gap: 14 }}>
          <If when={props.macs().length} else={
            <Text class="text-muted-foreground" style={{ fontSize: 15 }}>还没有。要从这台 Mac 控制别的 Mac，点「添加 Mac」。</Text>
          }>
            <MacList macs={props.macs()} status={props.status()} busy={busy()}
              opening={props.service.pending().startsWith("open:") ? props.service.pending().slice(5) : ""} onOpen={props.onOpen}
              onSsh={props.mac ? (mac) => ssh.set({ mac }) : undefined} />
          </If>
          <If when={ssh()}><SshCommand asked={() => ssh()!.mac} onClose={() => ssh.set(null)} /></If>
          <Button variant="outline" icon={Plus} disabled={busy()} onPress={() => props.onGo("add")}>添加 Mac</Button>
        </View>
      }>{codeEntryElement(props.service, props.onPair)}</If>
      <If when={props.mac}>
        <SharingCard service={props.service} onManage={() => screen.set("trusted")} />
      </If>
    </Page>
  );
}
