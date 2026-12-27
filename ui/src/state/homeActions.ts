import { signal, type Signal } from "nsh";
import { openuuBridge, type PairedHost, type PairedHostStatus, type ServiceSettings } from "./bridge";
import type { PairOutcome, Service } from "./service";
import { serviceError } from "./serviceErrors";
import type { HomeView } from "./homeService";
import { activeHostId, startControlSession } from "./sessionStore";

export interface HomeActionContext {
  service: Service;
  status: () => Record<string, PairedHostStatus>;
  view: () => HomeView;
  error: Signal<string>;
  isDisposed: () => boolean;
}

/** The saved profile the session on screen was opened from, so that it can offer the other Macs. */
const sessionProfile = signal<ServiceSettings | null>(null);

type Opening = { service: Pick<Service, "settings">; status: HomeActionContext["status"] };

/** Opens a session with a Mac whose identity matches what was saved when it was paired. */
export function openPairedMac(ctx: Opening, target: PairedHost, saved: boolean): boolean {
  const profile = ctx.service.settings();
  const pin = profile.hosts.find((h) => h.hostId === target?.hostId);
  if (!identityMatches(profile, target, pin, saved)) return false;
  const { hostId, hostName, hostPubkeyB64, fingerprint, signalUrl, deviceId } = target;
  const online = !saved || ctx.status()[hostId] === "online";
  // A Mac paired a moment ago is not in the list this screen read before.
  sessionProfile.set(pin ? profile : { ...profile, hosts: [...profile.hosts, target] });
  startControlSession({ hostId, hostName, hostPubkeyB64, fingerprint, signalUrl, deviceId, online, lastLatencyMs: null }, true);
  return true;
}

/** The Macs a session can go between without going home: none unless there is another one to go to. */
export function switchableMacs(): PairedHost[] {
  const macs = sessionProfile()?.hosts ?? [];
  return macs.length > 1 && macs.some((mac) => mac.hostId === activeHostId()) ? macs : [];
}

export function switchPairedMac(target: PairedHost, status: Record<string, PairedHostStatus>): void {
  const profile = sessionProfile();
  if (profile) openPairedMac({ service: { settings: () => profile }, status: () => status }, target, true);
}

function identityMatches(profile: ServiceSettings, target: PairedHost, pin: PairedHost | undefined, saved: boolean): boolean {
  if (!profile.configured || !target?.hostId?.trim() || !target.deviceId?.trim() || !target.hostPubkeyB64?.trim()) return false;
  if (target.signalUrl !== `${profile.serverUrl.replace(/^http/, "ws")}/ws`) return false;
  if ((saved && !pin) || (pin && (pin.hostPubkeyB64 !== target.hostPubkeyB64 || pin.deviceId !== target.deviceId))) return false;
  return true;
}

export function reconnectPairedMac(ctx: HomeActionContext, target: PairedHost): void {
  void ctx.service.run(`open:${target.hostId}`, async () => {
    ctx.error.set("");
    if (!openPairedMac(ctx, target, true)) ctx.error.set("这台 Mac 的身份和配对时不一样，请用新的授权码重新添加");
  });
}

/** Pair by an 8-digit code; a skipped run or leaving the page while it runs never counts as connected. */
export async function pairMacWithCode(ctx: HomeActionContext, code: string): Promise<PairOutcome | null> {
  const own = { error: "这是这台 Mac 自己的授权码，请在另一台设备上输入", spent: true };
  if (ctx.service.settings().code === code) return own;
  const from = ctx.view();
  let outcome: PairOutcome | null = null;
  await ctx.service.run("pair", async () => {
    try {
      const target = await openuuBridge.pairByCode(code);
      if (ctx.isDisposed() || ctx.view() !== from) {
        outcome = { error: "已经离开输入页面，这次授权码没有连接" };
      } else if (!openPairedMac(ctx, target, false)) {
        outcome = { error: "没能确认这台 Mac 的身份，请重新显示一个授权码再试", spent: true };
      }
    } catch (cause) {
      outcome = pairFailure(cause, own);
    }
  });
  return outcome ?? { error: "正在处理其他操作，请稍后再试" };
}

function pairFailure(cause: unknown, own: PairOutcome): PairOutcome {
  // The native identity check can catch a code issued between status refreshes.
  if (cause instanceof Error && cause.message.includes("本机的授权码")) return own;
  const said = serviceError(cause, "没连上，请确认那台 Mac 已打开共享，而且授权码没有过期");
  return { error: said, spent: said.startsWith("授权码不对") };
}
