import { effect, lifecycle, type Signal } from "nsh";
import { openuuBridge, type PairedHost, type PairedHostStatus, type ServiceSettings } from "./bridge";
import type { HomeService } from "./homeService";

const pollMs = 4_000;

/** Local permission/code polls return a fresh profile even when no target changed. */
export function sameMacTargets(a: PairedHost[], b: PairedHost[]): boolean {
  return a.length === b.length && a.every((h, i) =>
    h.hostId === b[i].hostId && h.hostName === b[i].hostName && h.deviceId === b[i].deviceId
    && h.hostPubkeyB64 === b[i].hostPubkeyB64 && h.fingerprint === b[i].fingerprint && h.signalUrl === b[i].signalUrl);
}

export function loadHomeSettings(hs: HomeService, fail: () => void, done: () => void): void {
  void openuuBridge.serviceSettings()
    .then((next) => { if (!hs.isDisposed()) hs.service.apply(next); })
    .catch(() => { if (!hs.isDisposed()) fail(); })
    .finally(() => { if (!hs.isDisposed()) done(); });
}

interface StatusRun {
  targets: PairedHost[];
  next: number;
  timer: ReturnType<typeof setTimeout> | undefined;
  stopped: boolean;
  alive: () => boolean;
  status: Signal<Record<string, PairedHostStatus>>;
}

async function statusWorker(run: StatusRun): Promise<void> {
  while (!run.stopped && run.alive() && run.next < run.targets.length) {
    const id = run.targets[run.next++].hostId;
    const value = await openuuBridge.pairedHostStatus(id);
    if (!run.stopped && run.alive()) run.status.update((previous) => previous[id] === value ? previous : { ...previous, [id]: value });
  }
}

async function statusRound(run: StatusRun): Promise<void> {
  run.next = 0;
  await Promise.all([statusWorker(run), statusWorker(run)]);
  if (!run.stopped && run.alive()) run.timer = setTimeout(() => { void statusRound(run); }, 15_000);
}

/** Polls paired Mac online states every 15 s while the home list is on screen and active. */
export function watchMacStatus(hs: Pick<HomeService, "isDisposed">, targets: () => PairedHost[], setup: () => boolean, status: Signal<Record<string, PairedHostStatus>>): void {
  effect(() => {
    if (setup() || lifecycle() !== "active") return;
    const list = targets();
    if (!list.length) return;
    const run: StatusRun = { targets: list, next: 0, timer: undefined, stopped: false, alive: () => true, status };
    const alive = () => !run.stopped && !hs.isDisposed() && lifecycle() === "active" && !setup() && list === targets();
    run.alive = alive;
    status.set({});
    void statusRound(run);
    return () => {
      run.stopped = true;
      clearTimeout(run.timer);
    };
  });
}

function localPollDelay(current: ServiceSettings, hs: HomeService): number {
  return Math.max(0, hs.lastUpdate() + (current.publishing ? 700 : !current.online ? 1500 : pollMs) - Date.now());
}

async function readLocalSettings(hs: HomeService, current: ServiceSettings, canRead: () => boolean): Promise<void> {
  if (!canRead()) return;
  try {
    const next = await openuuBridge.serviceSettings();
    if (canRead()) hs.service.apply(next);
  } catch {
    if (canRead()) hs.service.apply({ ...current, online: false, code: undefined, expiresAt: undefined });
  }
}

/** Polls local sharing settings on a Mac that shares; scheduled from the last completed read. */
export function watchSharingSettings(hs: HomeService, setup: () => boolean): void {
  effect(() => {
    const current = hs.service.settings();
    if (!hs.service.mac || !current.sharing || setup() || hs.service.pending() || lifecycle() !== "active") return;
    const box = { cancelled: false };
    const canRead = () => !box.cancelled && !hs.isDisposed() && !hs.service.pending() && current === hs.service.settings() && lifecycle() === "active";
    const timer = setTimeout(() => { void readLocalSettings(hs, current, canRead); }, localPollDelay(current, hs));
    return () => {
      box.cancelled = true;
      clearTimeout(timer);
    };
  });
}
