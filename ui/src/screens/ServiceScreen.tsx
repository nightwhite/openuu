import { computed, signal, Text, View } from "nsh";
import { openuuBridge, type PairedHost, type PairedHostStatus, type ServiceSettings } from "../state/bridge";
import { initialFormFactor } from "../state/sessionStore";
import type { PairOutcome } from "../state/service";
import { applyHomeServerSaved, createHomeService, type HomeView } from "../state/homeService";
import { loadHomeSettings, sameMacTargets, watchMacStatus, watchSharingSettings } from "../state/homePolling";
import { pairMacWithCode, reconnectPairedMac, type HomeActionContext } from "../state/homeActions";
import { HomeContent, codeEntryElement } from "../components/home/HomeContent";
import { SettingsPage } from "../components/home/SettingsPage";
import { SetupForm } from "../components/home/SetupForm";
import { Page } from "../components/Page";

/** The home screen, the same on every device: the Macs it can control, and on a Mac a switch to be controlled. */
export function ServiceScreen(props: { onMore: () => void }) {
  const mac = initialFormFactor === "desktop" && !openuuBridge.isEmbeddedMobile();
  const hs = createHomeService(mac);
  const loading = signal(true);
  const view = signal<HomeView>("home");
  const status = signal<Record<string, PairedHostStatus>>({});
  const error = signal("");
  const setup = computed(() => view() === "server" || !hs.service.settings().configured);
  const macs = computed(() => hs.service.settings().hosts, { equals: sameMacTargets });
  const actx: HomeActionContext = {
    service: hs.service, status, view, error,
    isDisposed: hs.isDisposed,
  };
  const go = (next: HomeView) => { if (!hs.isDisposed()) { error.set(""); view.set(next); } };
  const reconnect = (target: PairedHost) => reconnectPairedMac(actx, target);
  const pair = (code: string): Promise<PairOutcome | null> => pairMacWithCode(actx, code);
  const onSaved = (next: ServiceSettings) => applyHomeServerSaved(hs, next, () => view() === "server", () => go("home"));

  watchMacStatus(hs, macs, setup, status);
  watchSharingSettings(hs, setup);
  loadHomeSettings(hs, () => error.set("没能读取保存的服务器，请重新填写"), () => loading.set(false));

  return (
    <View style={{ flex: 1 }}>
      {() => {
        if (loading()) return <Page title="OpenUU"><Text class="text-muted-foreground">正在读取设置…</Text></Page>;
        if (setup()) {
          const first = !hs.service.settings().configured;
          return (
            <Page narrow title={first ? "填写服务器" : "更改服务器"} above={first ? "第 1 步，共 2 步" : undefined} onBack={first ? undefined : () => go("settings")}>
              <SetupForm serverUrl={hs.service.settings().serverUrl} mac={mac} notice={error()}
                onOlder={first ? props.onMore : undefined} onSaved={onSaved} />
            </Page>
          );
        }
        if (view() === "settings") {
          return <SettingsPage service={hs.service} onBack={() => go("home")} onEditServer={() => go("server")} onOlder={props.onMore} />;
        }
        if (view() === "add") {
          return <Page narrow title="添加 Mac" onBack={() => go("home")}>{codeEntryElement(hs.service, pair)}</Page>;
        }
        return <HomeContent mac={mac} service={hs.service} macs={macs} status={status} error={error}
          onOpen={reconnect} onGo={go} onPair={pair} />;
      }}
    </View>
  );
}
