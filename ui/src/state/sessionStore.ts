import { host, signal } from "nsh";
import {
  accountBridge,
  deriveFormFactor,
  type FormFactor,
  getHostParams,
  openuuBridge,
  type SessionBridge,
} from "./bridge";

export type AppScreen = "auth" | "devices" | "pairing" | "control" | "host" | "account_security";
export type { FormFactor };
export type PointerMode = "trackpad" | "direct";
export type RailSide = "right" | "left";

export interface HostItem {
  hostId: string;
  hostName: string;
  fingerprint: string;
  hostPubkeyB64?: string;
  signalUrl?: string;
  online: boolean;
  lastLatencyMs: number | null;
  deviceId?: string;
  deviceCertJson?: string;
  targetHostCertJson?: string;
  knownRevocationSeq?: number;
  requiresAccountCert?: boolean;
}

export interface WindowEntry {
  window_id: number;
  pid: number;
  app_name: string;
  title: string;
  is_on_virtual_display: boolean;
}

export interface SessionStats {
  phase: "idle" | "probing_direct" | "switching_relay" | "connected" | "locked" | "ended" | "failed";
  path: "direct" | "relay";
  rttMs: number;
  fps: number;
  bitrateKbps: number;
  reason?: string;
}

export interface HostStatus {
  host_id: string;
  host_name: string;
  host_pubkey_b64: string;
  fingerprint: string;
  active_virtual_display: number | null;
  screen_recording: boolean;
  accessibility: boolean;
  screen_locked: boolean;
}

export interface TrustedDevice {
  device_id: string;
  name: string;
  platform: string;
  revoked: boolean;
  last_seen_at: number;
}

const params = getHostParams();

export const initialFormFactor: FormFactor = deriveFormFactor(params);

export const screen = signal<AppScreen>(
  params.initialScreen === "auth" ||
    params.initialScreen === "control" ||
    params.initialScreen === "pairing" ||
    params.initialScreen === "host" ||
    params.initialScreen === "account_security"
    ? params.initialScreen
    : "devices",
);

export const formFactor = signal<FormFactor>(initialFormFactor);
export const viewportWidth = signal<number>(
  Number(params.widthPt ?? 0) > 0 && Number(params.scale ?? 0) > 0
    ? Math.round(Number(params.widthPt) * Number(params.scale))
    : initialFormFactor === "desktop"
      ? 2560
      : initialFormFactor === "tablet"
        ? 2048
        : 1320,
);
export const viewportHeight = signal<number>(
  Number(params.heightPt ?? 0) > 0 && Number(params.scale ?? 0) > 0
    ? Math.round(Number(params.heightPt) * Number(params.scale))
    : initialFormFactor === "desktop"
      ? 1440
      : initialFormFactor === "tablet"
        ? 2732
        : 2868,
);
export const viewportScale = signal<number>(
  Number(params.scale ?? 0) > 0
    ? Number(params.scale)
    : initialFormFactor === "phone"
      ? 3.0
      : 2.0,
);

export const activeHostName = signal<string>(
  typeof params.hostName === "string" ? params.hostName : "Mac Studio",
);
export const activeHostId = signal<string>(
  typeof params.hostId === "string" ? params.hostId : "mac-studio",
);
export const activeSession = signal<SessionBridge | null>(
  params.initialScreen === "control" ? openuuBridge.createSession(activeHostId()) : null,
);

export const savedHosts = signal<HostItem[]>([]);
export const windowsList = signal<WindowEntry[]>([]);
export const sessionStats = signal<SessionStats>({
  phase: params.initialScreen === "control" ? "connected" : "idle",
  path: "direct",
  rttMs: 0,
  fps: 0,
  bitrateKbps: 0,
});

export const pointerMode = signal<PointerMode>("trackpad");
export const dragLocked = signal<boolean>(false);
export const railSide = signal<RailSide>("right");
export const drawerOpen = signal<boolean>(false);
export const imeOpen = signal<boolean>(false);
export const clipboardOpen = signal<boolean>(false);
export const remoteClipboard = signal<string>("");
export const audioEnabled = signal<boolean>(true);
export const hudCollapsed = signal<boolean>(false);
export const shortcutPassthrough = signal<boolean>(true);
export const selectedDisplay = signal<"main" | "secondary" | "virtual">("main");

let cursorX = 0.5;
let cursorY = 0.5;

export function getCursor(): { x: number; y: number } {
  return { x: cursorX, y: cursorY };
}

function currentViewportPayload(virtualDisplay: boolean) {
  const w = Math.max(320, viewportWidth());
  const h = Math.max(320, viewportHeight());
  return {
    width: w,
    height: h,
    scale: viewportScale(),
    orientation: w >= h ? "landscape" : "portrait",
    virtual_display: virtualDisplay,
  };
}

export function moveCursorRelative(dxNorm: number, dyNorm: number): void {
  cursorX = Math.max(0, Math.min(1, cursorX + dxNorm));
  cursorY = Math.max(0, Math.min(1, cursorY + dyNorm));
  activeSession()?.sendPointerMove(cursorX, cursorY);
}

export function moveCursorDirect(nx: number, ny: number): void {
  cursorX = Math.max(0, Math.min(1, nx));
  cursorY = Math.max(0, Math.min(1, ny));
  activeSession()?.sendPointerMove(cursorX, cursorY);
}

export function clickMouseButton(button: "left" | "right", down?: boolean): void {
  activeSession()?.sendMouseButton(cursorX, cursorY, button, down);
}

export function toggleDragLock(): void {
  const next = !dragLocked();
  dragLocked.set(next);
  clickMouseButton("left", next);
}

export function sendWheelDelta(dx: number, dy: number): void {
  activeSession()?.sendWheel(dx, dy, true);
}

export function sendShortcutKey(keyCode: number, modifiers = 0): void {
  activeSession()?.sendKey(keyCode, modifiers);
}

export function commitImeText(text: string): string | null {
  if (!text) return null;
  try {
    activeSession()?.sendTextCommit(text);
    return null;
  } catch (e) {
    return e instanceof Error ? e.message : "发送失败";
  }
}

export function sendClipboardSync(text: string): void {
  if (!text) return;
  activeSession()?.sendClipboard(text);
}

export function toggleRemoteAudio(): void {
  const next = !audioEnabled();
  audioEnabled.set(next);
  activeSession()?.setAudioEnabled(next);
}

export function toggleImeDrawer(): void {
  const next = !imeOpen();
  imeOpen.set(next);
  activeSession()?.focusIme(next);
}

export function switchActiveWindow(windowId: number, fontDelta?: number): void {
  const delta = fontDelta ?? (formFactor() === "phone" ? 2 : 0);
  activeSession()?.switchWindow(windowId, delta);
}

function handleSessionEvent(ev: { event: string; data: unknown }): void {
  if (ev.event === "state" && typeof ev.data === "string") {
    try {
      const parsed = JSON.parse(ev.data) as SessionStats;
      if (parsed && typeof parsed.phase === "string") {
        sessionStats.set(parsed);
      }
    } catch {
      // ignore malformed state event
    }
  } else if (ev.event === "windows" && typeof ev.data === "string") {
    try {
      const parsed = JSON.parse(ev.data) as WindowEntry[];
      if (Array.isArray(parsed)) windowsList.set(parsed);
    } catch {
      // ignore
    }
  } else if (ev.event === "clipboard" && typeof ev.data === "string") {
    remoteClipboard.set(ev.data);
  }
}

let activeSessionGen = 0;

export function startControlSession(hostItem: HostItem): void {
  const gen = ++activeSessionGen;
  activeHostId.set(hostItem.hostId);
  activeHostName.set(hostItem.hostName);
  const s = openuuBridge.createSession(hostItem.hostId);
  activeSession.set(s);
  s.startEventLoop?.(handleSessionEvent);

  const isMobile = formFactor() !== "desktop";
  sessionStats.set({
    phase: "probing_direct",
    path: "direct",
    rttMs: 0,
    fps: 0,
    bitrateKbps: 0,
  });

  const launch = (verifiedPubkey: string) => {
    if (activeSessionGen !== gen || activeSession() !== s) {
      return;
    }
    s.connect(JSON.stringify(currentViewportPayload(isMobile)), {
      signalUrl: hostItem.signalUrl ?? "",
      hostId: hostItem.hostId,
      hostPubkeyB64: verifiedPubkey,
      deviceId: hostItem.deviceId ?? `dev-${hostItem.fingerprint.slice(0, 8)}`,
      streamId: s.streamId,
      deviceCertJson: hostItem.deviceCertJson,
      knownRevocationSeq: hostItem.knownRevocationSeq,
    });
  };

  const isAccountMode = Boolean(
    hostItem.requiresAccountCert ||
      hostItem.targetHostCertJson !== undefined ||
      hostItem.deviceCertJson !== undefined,
  );
  if (isAccountMode) {
    const certJson = (hostItem.targetHostCertJson ?? "").trim();
    if (!certJson) {
      sessionStats.set({
        phase: "failed",
        path: "direct",
        rttMs: 0,
        fps: 0,
        bitrateKbps: 0,
        reason: "目标电脑缺少账户身份证书，已拦截连接",
      });
    } else {
      void accountBridge
        .verifyHostCert(certJson, hostItem.hostId)
        .then((pk) => {
          if (activeSessionGen !== gen || activeSession() !== s) return;
          launch(pk);
        })
        .catch((err) => {
          if (activeSessionGen !== gen || activeSession() !== s) return;
          sessionStats.set({
            phase: "failed",
            path: "direct",
            rttMs: 0,
            fps: 0,
            bitrateKbps: 0,
            reason: err instanceof Error ? err.message : "目标电脑身份证书校验失败",
          });
        });
    }
  } else {
    launch(hostItem.hostPubkeyB64 ?? "");
  }
  screen.set("control");
}

export function endControlSession(): void {
  activeSessionGen += 1;
  if (dragLocked()) {
    toggleDragLock();
  }
  activeSession()?.focusIme(false);
  activeSession()?.disconnect();
  activeSession.set(null);
  drawerOpen.set(false);
  imeOpen.set(false);
  clipboardOpen.set(false);
  sessionStats.set({
    phase: "ended",
    path: "direct",
    rttMs: 0,
    fps: 0,
    bitrateKbps: 0,
  });
  screen.set("devices");
}

host.on<WindowEntry[]>("windows", (list) => {
  if (Array.isArray(list)) {
    windowsList.set(list);
  }
});

host.on<SessionStats>("stats", (next) => {
  if (next && typeof next.phase === "string") {
    sessionStats.set(next);
  }
});

host.on<SessionStats>("sessionStatus", (next) => {
  if (next && typeof next.phase === "string") {
    sessionStats.set({
      phase: next.phase,
      path: next.path === "relay" ? "relay" : "direct",
      rttMs: Number(next.rttMs ?? 0),
      fps: Number(next.fps ?? 0),
      bitrateKbps: Number(next.bitrateKbps ?? 0),
      reason: next.reason,
    });
  }
});

host.on<Record<string, unknown>>("remoteControl", (msg) => {
  if (!msg || typeof msg.type !== "string") return;
  if (msg.type === "window_list" && Array.isArray(msg.windows)) {
    windowsList.set(msg.windows as WindowEntry[]);
  } else if (msg.type === "session_locked") {
    const locked = Boolean(msg.locked);
    const prev = sessionStats();
    sessionStats.set({
      ...prev,
      phase: locked ? "locked" : "connected",
    });
  } else if (msg.type === "path_report") {
    const prev = sessionStats();
    sessionStats.set({
      ...prev,
      phase: "connected",
      path: msg.relayed ? "relay" : "direct",
      rttMs: Number(msg.rtt_ms ?? prev.rttMs),
      fps: Math.round(Number(msg.fps ?? prev.fps)),
      bitrateKbps: Number(msg.bitrate_kbps ?? prev.bitrateKbps),
    });
  } else if (msg.type === "clipboard_text" && typeof msg.text === "string") {
    remoteClipboard.set(msg.text);
  }
});

host.on<Record<string, unknown>>("viewportChanged", (vp) => {
  if (!vp) return;
  formFactor.set(deriveFormFactor(vp));
  const scale = Number(vp.scale ?? viewportScale());
  const wPt = Number(vp.widthPt ?? 0);
  const hPt = Number(vp.heightPt ?? 0);
  if (scale > 0) viewportScale.set(scale);
  if (wPt > 0 && hPt > 0 && scale > 0) {
    viewportWidth.set(Math.round(wPt * scale));
    viewportHeight.set(Math.round(hPt * scale));
  }
  const s = activeSession();
  if (s && formFactor() !== "desktop") {
    s.connect(JSON.stringify(currentViewportPayload(true)));
  }
});

host.on<HostItem[]>("hosts", (list) => {
  if (Array.isArray(list)) {
    savedHosts.set(list);
  }
});
