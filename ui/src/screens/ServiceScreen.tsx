import { cleanup, computed, effect, lifecycle, signal, Text, View } from "nsh";
import { Plus, Settings } from "lucide";
import { CodeEntry, type PairOutcome } from "../components/home/CodeEntry";
import { MacList } from "../components/home/MacList";
import { SettingsPage } from "../components/home/SettingsPage";
import { SetupForm } from "../components/home/SetupForm";
import { SharingCard } from "../components/home/SharingCard";
import { Page } from "../components/Page";
import { Button, Notice } from "../components/UiPrimitives";
import { openuuBridge, type PairedHost, type PairedHostStatus, type ServiceSettings } from "../state/bridge";
import type { Service } from "../state/service";
import { serviceError } from "../state/serviceErrors";
import { initialFormFactor, screen, startControlSession } from "../state/sessionStore";

const pollMs = 4_000;
const nothing: ServiceSettings = { serverUrl: "", configured: false, hosts: [], sharing: false, online: false };

/**
 * The home screen, the same on every device: the Macs it can control, and on a
 * Mac a switch to be controlled. Until a server is set it is step one of two.
 */
export function ServiceScreen(props: { onMore: () => void }) {
  const mac = initialFormFactor === "desktop" && !openuuBridge.isEmbeddedMobile();
  const settings = signal(nothing);
  const loading = signal(true);
  const view = signal<"home" | "add" | "settings" | "server">("home");
  const setup = computed(() => view() === "server" || !settings().configured);
  const status = signal<Record<string, PairedHostStatus>>({});
  const pending = signal("");
  const error = signal("");
  let disposed = false;
  let lastUpdate = 0;
  cleanup(() => { disposed = true; });

  const service: Service = {
    mac, settings, pending,
    apply(next) {
      if (disposed) return;
      lastUpdate = Date.now();
      settings.set(next);
    },
    async run(action, task) {
      if (pending() || disposed) return;
      pending.set(action);
      try {
        await task();
      } finally {
        pending.set("");
      }
    },
  };

  function go(next: ReturnType<typeof view>) {
    error.set("");
    view.set(next);
  }

  // Local permission/code polls return a fresh profile even when no target changed.
  const macs = computed(() => settings().hosts, {
    equals: (a, b) => a.length === b.length && a.every((h, i) =>
      h.hostId === b[i].hostId && h.hostName === b[i].hostName && h.deviceId === b[i].deviceId
      && h.hostPubkeyB64 === b[i].hostPubkeyB64 && h.fingerprint === b[i].fingerprint && h.signalUrl === b[i].signalUrl),
  });
  effect(() => {
    if (setup() || lifecycle() !== "active") return;
    const targets = macs();
    if (!targets.length) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const active = () => !cancelled && !disposed && lifecycle() === "active" && !setup() && targets === macs();
    async function refresh() {
      let next = 0;
      async function worker() {
        while (active() && next < targets.length) {
          const id = targets[next++].hostId;
          const value = await openuuBridge.pairedHostStatus(id);
          if (active()) status.update(previous => previous[id] === value ? previous : { ...previous, [id]: value });
        }
      }
      await Promise.all([worker(), worker()]);
      if (active()) timer = setTimeout(refresh, 15_000);
    }
    status.set({});
    void refresh();
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  });

  void openuuBridge.serviceSettings().then(service.apply).catch(() => {
    error.set("没能读取保存的服务器，请重新填写");
  }).finally(() => loading.set(false));

  // Schedule from the last completed read. A mutation or navigation invalidates
  // even a read that has already left the UI thread.
  effect(() => {
    const current = settings();
    if (!mac || !current.sharing || setup() || pending() || lifecycle() !== "active") return;
    let cancelled = false;
    const canRead = () => !cancelled && !disposed && !pending() && current === settings() && lifecycle() === "active";
    const timer = setTimeout(async () => {
      if (!canRead()) return;
      try {
        const next = await openuuBridge.serviceSettings();
        if (canRead()) service.apply(next);
      } catch {
        if (canRead()) service.apply({ ...current, online: false, code: undefined, expiresAt: undefined });
      }
    }, Math.max(0, lastUpdate + (current.publishing ? 700 : !current.online ? 1500 : pollMs) - Date.now()));
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  });

  /** Opens a session with a Mac whose identity matches what was saved when it was paired. */
  function open(target: PairedHost, saved: boolean): boolean {
    const profile = settings();
    const pin = profile.hosts.find(h => h.hostId === target?.hostId);
    if (!profile.configured || !target?.hostId?.trim() || !target.deviceId?.trim() || !target.hostPubkeyB64?.trim()
      || target.signalUrl !== `${profile.serverUrl.replace(/^http/, "ws")}/ws`
      || (saved && !pin) || (pin && (pin.hostPubkeyB64 !== target.hostPubkeyB64 || pin.deviceId !== target.deviceId))) return false;
    const { hostId, hostName, hostPubkeyB64, fingerprint, signalUrl, deviceId } = target;
    const online = !saved || status()[hostId] === "online";
    startControlSession({ hostId, hostName, hostPubkeyB64, fingerprint, signalUrl, deviceId, online, lastLatencyMs: null }, true);
    return true;
  }

  function reconnect(target: PairedHost) {
    void service.run(`open:${target.hostId}`, async () => {
      error.set("");
      if (!open(target, true)) error.set("这台 Mac 的身份和配对时不一样，请用新的授权码重新添加");
    });
  }

  async function pair(code: string): Promise<PairOutcome | null> {
    const own = { error: "这是这台 Mac 自己的授权码，请在另一台设备上输入", spent: true };
    if (settings().code === code) return own;
    let outcome: PairOutcome | null = null;
    await service.run("pair", async () => {
      try {
        const target = await openuuBridge.pairByCode(code);
        if (!disposed && !open(target, false)) {
          outcome = { error: "没能确认这台 Mac 的身份，请重新显示一个授权码再试", spent: true };
        }
      } catch (cause) {
        // The native identity check can catch a code issued between status refreshes.
        if (cause instanceof Error && cause.message.includes("本机的授权码")) {
          outcome = own;
          return;
        }
        const said = serviceError(cause, "没连上，请确认那台 Mac 已打开共享，而且授权码没有过期");
        outcome = { error: said, spent: said.startsWith("授权码不对") };
      }
    });
    // `service.run` skips its task when another action is in flight: that is not a pairing that succeeded.
    return outcome ?? { error: "正在处理其他操作，请稍后再试" };
  }

  const codeEntry = () => <CodeEntry busy={Boolean(pending())} pairing={pending() === "pair"} onPair={pair} />;

  const home = () => {
    // Nothing here to use yet, so the page is the next step itself.
    const first = computed(() => !macs().length && !settings().sharing);
    return (
      <Page narrow={first() && !mac} title={!first() ? "可以控制的 Mac" : mac ? "控制另一台 Mac" : "输入 Mac 的授权码"}
        above={!first() ? undefined : mac ? "第 2 步，共 2 步：输入授权码，或打开下面的共享" : "第 2 步，共 2 步"}
        action={<Button variant="outline" icon={Settings} disabled={Boolean(pending())} onPress={() => go("settings")}>设置</Button>}>
        <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>
        <If when={mac && settings().hostReloadFailed}>
          <Notice kind="info">服务器连上了，但这台 Mac 的共享服务没有响应。控制别的 Mac 不受影响。</Notice>
        </If>
        <If when={first()} else={
          <View style={{ gap: 14 }}>
            <If when={macs().length} else={
              <Text class="text-muted-foreground" style={{ fontSize: 15 }}>还没有。要从这台 Mac 控制别的 Mac，点「添加 Mac」。</Text>
            }>
              <MacList macs={macs()} status={status()} busy={Boolean(pending())}
                opening={pending().startsWith("open:") ? pending().slice(5) : ""} onOpen={reconnect} />
            </If>
            <Button variant="outline" icon={Plus} disabled={Boolean(pending())} onPress={() => go("add")}>添加 Mac</Button>
          </View>
        }>{codeEntry()}</If>
        <If when={mac}>
          <SharingCard service={service} onManage={() => screen.set("trusted")} />
        </If>
      </Page>
    );
  };

  return (
    <View style={{ flex: 1 }}>
      {() => {
        if (loading()) return <Page title="OpenUU"><Text class="text-muted-foreground">正在读取设置…</Text></Page>;
        if (setup()) {
          const first = !settings().configured;
          return (
            <Page narrow title={first ? "填写服务器" : "更改服务器"} above={first ? "第 1 步，共 2 步" : undefined} onBack={first ? undefined : () => go("settings")}>
              <SetupForm serverUrl={settings().serverUrl} mac={mac} notice={error()}
                onOlder={first ? props.onMore : undefined} onSaved={(next) => { service.apply(next); go("home"); }} />
            </Page>
          );
        }
        if (view() === "settings") {
          return <SettingsPage service={service} onBack={() => go("home")} onEditServer={() => go("server")} onOlder={props.onMore} />;
        }
        if (view() === "add") {
          return <Page narrow title="添加 Mac" onBack={() => go("home")}>{codeEntry()}</Page>;
        }
        return home();
      }}
    </View>
  );
}
