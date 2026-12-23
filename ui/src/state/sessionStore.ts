import { host, signal } from "nsh";
import {
  accountBridge,
  deriveFormFactor,
  type FormFactor,
  getHostParams,
  openuuBridge,
  type SessionBridge,
} from "./bridge";

export type AppScreen = "auth" | "devices" | "pairing" | "control" | "host" | "trusted" | "account_security";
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
  targetPlatform?: string;
}

export interface WindowEntry {
  window_id: number;
  pid: number;
  app_name: string;
  title: string;
  is_on_virtual_display: boolean;
}

export interface RemoteAppEntry {
  app_id: string;
  name: string;
  running: boolean;
}

export type AppListPhase = "idle" | "loading" | "ready" | "error";

export interface AppListState {
  phase: AppListPhase;
  message: string | null;
}

export type AppLaunchPhase = "launching" | "confirming" | "error";

export interface AppLaunchStatus {
  appId: string;
  appName: string;
  phase: AppLaunchPhase;
  message: string | null;
}

export interface SessionStats {
  phase: "idle" | "probing_direct" | "switching_relay" | "waiting_video" | "connected" | "locked" | "ended" | "failed";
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
export const activeHostPlatform = signal<string>(
  typeof params.hostPlatform === "string" ? params.hostPlatform : "mac_os",
);
export const activeSession = signal<SessionBridge | null>(
  params.initialScreen === "control" ? openuuBridge.createSession(activeHostId()) : null,
);

export const savedHosts = signal<HostItem[]>([]);
export const windowsList = signal<WindowEntry[]>([]);
// Set when the host reports that it could not produce a window list; shown in
// place of "no windows" so a broken listing never masquerades as an empty one.
export const windowsListError = signal<string | null>(null);
export const remoteAppList = signal<RemoteAppEntry[]>([]);
export const appListState = signal<AppListState>({ phase: "idle", message: null });
export const appLaunchStatuses = signal<AppLaunchStatus[]>([]);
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
export const selectedDisplay = signal<"main" | "virtual">("main");

let cursorX = 0.5;
let cursorY = 0.5;

// Whether the remote session currently presents windows on the virtual display.
// Rotations / viewport updates must preserve this mode instead of always
// recreating the virtual display after the user switched back to the physical one.
let virtualDisplayActive = initialFormFactor !== "desktop" && activeHostPlatform() !== "windows";

export function restorePhysicalDisplayMode(): void {
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  virtualDisplayActive = false;
  selectedDisplay.set("main");
  activeSession()?.restorePhysicalDisplay();
}

export function toggleDesktopDisplay(): void {
  const session = activeSession();
  if (!session || activeHostPlatform() !== "mac_os" || sessionStats().phase !== "connected") return;
  if (virtualDisplayActive) {
    restorePhysicalDisplayMode();
    return;
  }
  session.connect(JSON.stringify(currentViewportPayload(true)));
  virtualDisplayActive = true;
  selectedDisplay.set("virtual");
}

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

export function usesNativeKeyboard(): boolean {
  return (params.platform === "ios" || params.platform === "ipad_os") && activeHostPlatform() === "mac_os";
}

host.on("imeDismissed", () => {
  if (usesNativeKeyboard()) imeOpen.set(false);
});

export function toggleImeDrawer(): void {
  const next = !imeOpen();
  imeOpen.set(next);
  activeSession()?.focusIme(next);
}

export function switchActiveWindow(windowId: number, fontDelta?: number): void {
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  sendWindowSwitch(windowId, fontDelta ?? defaultFontDelta());
}

// ---------------------------------------------------------------------------
// Installed-app catalog + launch/switch interaction.
//
// Outbound through the active session's control channel:
//   {type:"request_apps", request_id:N}
//   {type:"launch_app", request_id:N, app_id:string}
//   {type:"request_windows"}
// Inbound through the session event stream:
//   {type:"app_list", request_id:N, apps:[{app_id,name,running}], done:boolean, error?:string}
//   {type:"app_launch_result", request_id:N, app_id, pid?:number, error?:string}
//   {type:"window_list", windows:WindowEntry[], error?:string}
//
// The embedded mobile sendControl can silently drop payloads (older clients,
// timeouts, server never replying), and a resolved Promise does NOT mean the
// host processed the message. Every request therefore runs against a deadline,
// and window selection/confirmation only trusts window_list updates that arrive
// after the corresponding request (switch_window has no explicit receipt).
// ---------------------------------------------------------------------------

const APP_WINDOW_POLL_MS = 500;
const CONTROL_DEADLINE_MS = 20_000;

// Monotonic counter bumped on every accepted window_list update, used to tell
// "state cached before a request was sent" from "state observed after it".
let windowsListVersion = 0;

function setWindowsList(list: unknown[]): void {
  // An accepted list clears a previous listing failure; a failing frame
  // re-arms the error right after (see "windows_error" / window_list below).
  windowsListError.set(null);
  windowsList.set(list.filter((entry): entry is WindowEntry => {
    if (!entry || typeof entry !== "object") return false;
    const w = entry as Record<string, unknown>;
    return typeof w.window_id === "number" && Number.isInteger(w.window_id)
      && w.window_id >= 0 && w.window_id <= 0xffff_ffff
      && typeof w.pid === "number" && Number.isInteger(w.pid) && w.pid > 0 && w.pid <= 0x7fff_ffff
      && typeof w.app_name === "string" && typeof w.title === "string"
      && typeof w.is_on_virtual_display === "boolean";
  }));
  windowsListVersion += 1;
  evaluateLaunchFlow(appLaunchFlow);
  evaluateManualSwitchFlow();
}

function sendControlMessage(payload: Record<string, unknown>): Promise<boolean> {
  return activeSession()?.sendAppControl(payload) ?? Promise.resolve(false);
}

// --- app catalog aggregation -------------------------------------------------

interface AppsRequestState {
  id: number;
  gen: number;
  timer: number | null;
  appsById: Map<string, RemoteAppEntry>;
}

let controlRequestSeq = 0;
let appsRequest: AppsRequestState | null = null;

function cancelAppsRequest(): void {
  if (!appsRequest) return;
  if (appsRequest.timer !== null) clearTimeout(appsRequest.timer);
  appsRequest = null;
}

function publishAppsRequest(req: AppsRequestState): void {
  remoteAppList.set(Array.from(req.appsById.values()));
}

export function requestInstalledApps(): void {
  cancelAppsRequest();
  if (!activeSession()) {
    remoteAppList.set([]);
    appListState.set({ phase: "error", message: "尚未连接，无法获取应用列表" });
    return;
  }
  controlRequestSeq += 1;
  const req: AppsRequestState = {
    id: controlRequestSeq,
    gen: activeSessionGen,
    timer: null,
    appsById: new Map(),
  };
  appsRequest = req;
  appListState.set({ phase: "loading", message: null });
  req.timer = setTimeout(() => {
    if (appsRequest !== req) return;
    appsRequest = null;
    appListState.set({ phase: "error", message: "获取应用列表超时，请刷新重试" });
  }, CONTROL_DEADLINE_MS);
  // A resolved promise does not guarantee the host received the payload
  // (native sendControl may drop it silently); the deadline above is the
  // real bound. A rejection fails fast with an explicit error.
  void sendControlMessage({ type: "request_apps", request_id: req.id }).then((ok) => {
    if (ok || appsRequest !== req) return; // success, or the request was already superseded
    if (req.timer !== null) clearTimeout(req.timer);
    appsRequest = null;
    appListState.set({ phase: "error", message: "无法发送应用列表请求，请检查连接" });
  });
}

function sanitizeAppEntry(raw: unknown): RemoteAppEntry | null {
  if (!raw || typeof raw !== "object") return null;
  const rec = raw as Record<string, unknown>;
  if (typeof rec.app_id !== "string" || rec.app_id.length === 0) return null;
  return {
    app_id: rec.app_id,
    name: typeof rec.name === "string" && rec.name.length > 0 ? rec.name : rec.app_id,
    running: rec.running === true,
  };
}

function handleAppListMessage(msg: Record<string, unknown>): void {
  const req = appsRequest;
  if (!req) return;
  if (req.gen !== activeSessionGen) {
    cancelAppsRequest();
    return;
  }
  if (msg.request_id !== req.id) return; // stale batch from an older request or another device
  if (Array.isArray(msg.apps)) {
    for (const raw of msg.apps) {
      const entry = sanitizeAppEntry(raw);
      if (entry) req.appsById.set(entry.app_id, entry);
    }
    publishAppsRequest(req);
  }
  if (typeof msg.error === "string" && msg.error.length > 0) {
    cancelAppsRequest();
    appListState.set({ phase: "error", message: msg.error });
    return;
  }
  if (msg.done === true) {
    cancelAppsRequest();
    appListState.set({ phase: "ready", message: null });
  }
}

// --- launch flow (single flight: newest launch supersedes older ones) --------

interface AppLaunchFlow {
  appId: string;
  appName: string;
  requestId: number;
  gen: number;
  pid: number | null;
  resultReceived: boolean;
  resultVersion: number;
  selectedWindowId: number | null;
  switchVersion: number;
  deadline: number;
  timer: number | null;
}

let appLaunchFlow: AppLaunchFlow | null = null;

function setAppLaunchStatus(status: AppLaunchStatus): void {
  const cur = appLaunchStatuses().filter((s) => s.appId !== status.appId);
  cur.push(status);
  appLaunchStatuses.set(cur);
}

function clearAppLaunchStatus(appId: string): void {
  appLaunchStatuses.set(appLaunchStatuses().filter((s) => s.appId !== appId));
}

function finishAppLaunchSuccess(flow: AppLaunchFlow): void {
  if (appLaunchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  appLaunchFlow = null;
  clearAppLaunchStatus(flow.appId);
  drawerOpen.set(false);
}

function finishAppLaunchError(flow: AppLaunchFlow, message: string): void {
  if (appLaunchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  appLaunchFlow = null;
  setAppLaunchStatus({
    appId: flow.appId,
    appName: flow.appName,
    phase: "error",
    message,
  });
}

function cancelAppLaunchFlow(flow: AppLaunchFlow | null): void {
  if (!flow || appLaunchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  appLaunchFlow = null;
  clearAppLaunchStatus(flow.appId);
}

function ensureVirtualDisplay(): void {
  if (activeHostPlatform() === "windows" || virtualDisplayActive) return;
  virtualDisplayActive = true;
  selectedDisplay.set("virtual");
  const s = activeSession();
  if (s && formFactor() !== "desktop") {
    s.connect(JSON.stringify(currentViewportPayload(true)));
  }
}

export function canOpenWindowPair(): boolean {
  return params.platform === "ipad_os" && activeHostPlatform() === "mac_os";
}

export async function openWindowPair(first: WindowEntry, second: WindowEntry): Promise<void> {
  const session = activeSession();
  if (!session || !canOpenWindowPair() || first.window_id === second.window_id) return;
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  if (dragLocked()) toggleDragLock();
  if (imeOpen()) toggleImeDrawer();
  ensureVirtualDisplay();
  await host.call("openuu.openWindowPair", { streamId: session.streamId, windows: [first, second] });
  if (session === activeSession()) drawerOpen.set(false);
}

function defaultFontDelta(): number {
  return formFactor() === "phone" && activeHostPlatform() !== "windows" ? 2 : 0;
}

function sendWindowSwitch(windowId: number, fontDelta: number): void {
  ensureVirtualDisplay();
  activeSession()?.switchWindow(windowId, fontDelta);
}

function findWindowByPid(pid: number): WindowEntry | "ambiguous" | null {
  let match: WindowEntry | null = null;
  for (const w of windowsList()) {
    if (w.pid !== pid) continue;
    if (match && match.window_id !== w.window_id) return "ambiguous";
    match = w;
  }
  return match;
}

function evaluateLaunchFlow(flow: AppLaunchFlow | null): void {
  if (!flow || appLaunchFlow !== flow) return;
  if (flow.gen !== activeSessionGen) {
    cancelAppLaunchFlow(flow);
    return;
  }
  if (!flow.resultReceived || flow.pid === null) return;
  // Only window_list updates that arrived AFTER the launch receipt may be used
  // to pick the window; earlier lists are stale cache.
  if (windowsListVersion <= flow.resultVersion) return;
  const w = flow.selectedWindowId === null
    ? findWindowByPid(flow.pid)
    : windowsList().find((item) => item.window_id === flow.selectedWindowId && item.pid === flow.pid);
  if (w === "ambiguous") {
    finishAppLaunchError(flow, "该应用有多个窗口，请在上方选择要打开的窗口");
    return;
  }
  if (!w) return;
  if (flow.selectedWindowId === null) {
    flow.selectedWindowId = w.window_id;
    flow.switchVersion = windowsListVersion;
    sendWindowSwitch(w.window_id, defaultFontDelta());
  }
  // switch_window has no explicit receipt: a list observed before or at the
  // moment of sending never counts as confirmation; only a later one showing
  // the window on the virtual display does.
  if (windowsListVersion > flow.switchVersion && w.is_on_virtual_display === true) {
    finishAppLaunchSuccess(flow);
  }
}

function scheduleLaunchPoll(flow: AppLaunchFlow): void {
  if (appLaunchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  flow.timer = setTimeout(() => pollLaunchFlow(flow), APP_WINDOW_POLL_MS);
}

function pollLaunchFlow(flow: AppLaunchFlow): void {
  if (appLaunchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  flow.timer = null;
  if (flow.gen !== activeSessionGen || !activeSession()) {
    cancelAppLaunchFlow(flow);
    return;
  }
  if (Date.now() > flow.deadline) {
    finishAppLaunchError(
      flow,
      flow.resultReceived
        ? "窗口迟迟没有出现，请在电脑上手动打开该应用"
        : "启动请求超时，请检查电脑是否在线后重试",
    );
    return;
  }
  if (flow.resultReceived) void sendControlMessage({ type: "request_windows" });
  evaluateLaunchFlow(flow);
  scheduleLaunchPoll(flow);
}

export function launchRemoteApp(appId: string, appName: string): void {
  if (!activeSession()) return;
  if (appLaunchFlow && appLaunchFlow.appId === appId) return;
  cancelManualSwitchFlow();
  // Only the newest launch flow is kept: the superseded flow's replies and
  // timers must never switch windows.
  if (appLaunchFlow) cancelAppLaunchFlow(appLaunchFlow);
  controlRequestSeq += 1;
  const flow: AppLaunchFlow = {
    appId,
    appName,
    requestId: controlRequestSeq,
    gen: activeSessionGen,
    pid: null,
    resultReceived: false,
    resultVersion: 0,
    selectedWindowId: null,
    switchVersion: 0,
    deadline: Date.now() + CONTROL_DEADLINE_MS,
    timer: null,
  };
  appLaunchFlow = flow;
  setAppLaunchStatus({ appId, appName, phase: "launching", message: null });
  void sendControlMessage({
    type: "launch_app",
    request_id: flow.requestId,
    app_id: appId,
  }).then((ok) => {
    if (!ok && appLaunchFlow === flow) {
      finishAppLaunchError(flow, "无法发送启动请求，请检查连接");
    }
  });
  scheduleLaunchPoll(flow);
}

function handleAppLaunchResult(msg: Record<string, unknown>): void {
  const appId = typeof msg.app_id === "string" ? msg.app_id : null;
  if (!appId) return;
  const flow = appLaunchFlow;
  if (!flow || flow.appId !== appId) return; // no launch in flight for this app
  if (msg.request_id !== flow.requestId) return;
  if (flow.gen !== activeSessionGen) {
    cancelAppLaunchFlow(flow);
    return;
  }
  if (flow.resultReceived) return; // duplicate reply
  if (typeof msg.error === "string" && msg.error.length > 0) {
    finishAppLaunchError(flow, `启动失败：${msg.error}`);
    return;
  }
  const pid = typeof msg.pid === "number" && Number.isInteger(msg.pid)
    && msg.pid > 0 && msg.pid <= 0x7fff_ffff ? msg.pid : null;
  if (pid === null) {
    finishAppLaunchError(flow, "应用已启动但未返回窗口信息，无法自动切换");
    return;
  }
  flow.pid = pid;
  flow.resultReceived = true;
  flow.resultVersion = windowsListVersion;
  setAppLaunchStatus({ appId: flow.appId, appName: flow.appName, phase: "confirming", message: null });
  // Contract: once the pid is known, pull the current window list immediately
  // instead of waiting for the next poll.
  void sendControlMessage({ type: "request_windows" });
  evaluateLaunchFlow(flow);
}

// --- manual window switch (confirmation flow) --------------------------------

export type WindowSwitchPhase = "switching" | "error";

export interface WindowSwitchState {
  windowId: number;
  phase: WindowSwitchPhase;
  message: string | null;
}

interface ManualSwitchFlow {
  windowId: number;
  gen: number;
  sendVersion: number;
  deadline: number;
  timer: number | null;
}

let manualSwitchFlow: ManualSwitchFlow | null = null;
export const windowSwitchState = signal<WindowSwitchState | null>(null);

function finishManualSwitchSuccess(flow: ManualSwitchFlow): void {
  if (manualSwitchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  manualSwitchFlow = null;
  windowSwitchState.set(null);
  drawerOpen.set(false);
}

function cancelManualSwitchFlow(): void {
  if (manualSwitchFlow && manualSwitchFlow.timer !== null) clearTimeout(manualSwitchFlow.timer);
  manualSwitchFlow = null;
  windowSwitchState.set(null);
}

function evaluateManualSwitchFlow(): void {
  const flow = manualSwitchFlow;
  if (!flow) return;
  if (flow.gen !== activeSessionGen) {
    cancelManualSwitchFlow();
    return;
  }
  if (windowsListVersion <= flow.sendVersion) return; // list predates the switch request
  for (const w of windowsList()) {
    if (w.window_id === flow.windowId) {
      if (w.is_on_virtual_display === true) finishManualSwitchSuccess(flow);
      return;
    }
  }
}

function scheduleManualSwitchPoll(flow: ManualSwitchFlow): void {
  if (manualSwitchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  flow.timer = setTimeout(() => pollManualSwitchFlow(flow), APP_WINDOW_POLL_MS);
}

function pollManualSwitchFlow(flow: ManualSwitchFlow): void {
  if (manualSwitchFlow !== flow) return;
  if (flow.timer !== null) clearTimeout(flow.timer);
  flow.timer = null;
  if (flow.gen !== activeSessionGen || !activeSession()) {
    cancelManualSwitchFlow();
    return;
  }
  if (Date.now() > flow.deadline) {
    manualSwitchFlow = null;
    windowSwitchState.set({
      windowId: flow.windowId,
      phase: "error",
      message: "切换窗口超时，请在电脑上确认后重试",
    });
    return;
  }
  void sendControlMessage({ type: "request_windows" });
  evaluateManualSwitchFlow();
  scheduleManualSwitchPoll(flow);
}

export function switchWindowWithConfirmation(windowId: number): void {
  if (!activeSession()) return;
  if (manualSwitchFlow && manualSwitchFlow.windowId === windowId) return;
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  const flow: ManualSwitchFlow = {
    windowId,
    gen: activeSessionGen,
    sendVersion: windowsListVersion,
    deadline: Date.now() + CONTROL_DEADLINE_MS,
    timer: null,
  };
  manualSwitchFlow = flow;
  windowSwitchState.set({ windowId, phase: "switching", message: null });
  sendWindowSwitch(windowId, defaultFontDelta());
  scheduleManualSwitchPoll(flow);
}

// --- session-level abort -------------------------------------------------------

function abortActiveControlWork(): void {
  // Keep the retry prompt clear of the previous device's controls.
  shortcutPassthrough.set(false);
  imeOpen.set(false);
  dragLocked.set(false);
  clipboardOpen.set(false);
  hudCollapsed.set(false);
  if (retryTarget) drawerOpen.set(false);
  cancelAppsRequest();
  if (appListState().phase === "loading") {
    appListState.set({ phase: "error", message: "连接已断开，请重新连接后刷新应用列表" });
  }
  if (appLaunchFlow) {
    finishAppLaunchError(appLaunchFlow, "连接已断开，无法确认应用是否启动");
  }
  if (manualSwitchFlow) {
    const windowId = manualSwitchFlow.windowId;
    if (manualSwitchFlow.timer !== null) clearTimeout(manualSwitchFlow.timer);
    manualSwitchFlow = null;
    windowSwitchState.set({
      windowId,
      phase: "error",
      message: "连接已断开，窗口切换未确认",
    });
  }
}

function handleSessionEvent(ev: { event: string; data: unknown }): void {
  if (ev.event === "state" && typeof ev.data === "string") {
    try {
      const parsed = JSON.parse(ev.data) as SessionStats;
      if (parsed && typeof parsed.phase === "string") {
        sessionStats.set(parsed);
        if (parsed.phase === "failed" || parsed.phase === "ended") {
          abortActiveControlWork();
        }
      }
    } catch {
      // ignore malformed state event
    }
  } else if (ev.event === "windows" && typeof ev.data === "string") {
    try {
      const parsed = JSON.parse(ev.data) as WindowEntry[];
      if (Array.isArray(parsed)) setWindowsList(parsed);
    } catch {
      // ignore
    }
  } else if (ev.event === "windows_error" && typeof ev.data === "string") {
    // Arrives after the matching "windows" event, so a stale failure never
    // survives a fresh successful list.
    windowsListError.set(ev.data.length > 0 ? ev.data : null);
  } else if (ev.event === "app_control" && typeof ev.data === "string") {
    try {
      const message = JSON.parse(ev.data) as Record<string, unknown>;
      if (message.type === "app_list") handleAppListMessage(message);
      if (message.type === "app_launch_result") handleAppLaunchResult(message);
    } catch {
      // Ignore malformed control messages.
    }
  } else if (ev.event === "clipboard" && typeof ev.data === "string") {
    remoteClipboard.set(ev.data);
  }
}

let activeSessionGen = 0;
let retryTarget: HostItem | null = null;

export function canRetryControl(): boolean {
  return retryTarget !== null;
}

export function retryControlSession(): void {
  const target = retryTarget;
  if (!target || !["failed", "ended"].includes(sessionStats().phase)) return;
  // A new stream ID resets the decoder even when the viewer stays mounted.
  startControlSession(target, true);
}

export function startControlSession(hostItem: HostItem, retryable = false): void {
  const gen = ++activeSessionGen;
  if (dragLocked()) toggleDragLock();
  if (imeOpen()) activeSession()?.focusIme(false);
  activeSession()?.disconnect();
  retryTarget = retryable ? hostItem : null;
  drawerOpen.set(false);
  clipboardOpen.set(false);
  remoteClipboard.set("");
  imeOpen.set(false);
  hudCollapsed.set(false);
  shortcutPassthrough.set(true);
  audioEnabled.set(true);
  cursorX = 0.5;
  cursorY = 0.5;
  activeHostId.set(hostItem.hostId);
  activeHostName.set(hostItem.hostName);
  activeHostPlatform.set(hostItem.targetPlatform ?? "mac_os");
  const s = openuuBridge.createSession(hostItem.hostId);
  activeSession.set(s);
  s.startEventLoop?.((event) => {
    if (activeSessionGen === gen && activeSession() === s) handleSessionEvent(event);
  });

  const isMobile = formFactor() !== "desktop";
  virtualDisplayActive = isMobile && activeHostPlatform() !== "windows";
  selectedDisplay.set(virtualDisplayActive ? "virtual" : "main");
  // A fresh (or replaced) session must not inherit any in-flight control work
  // or stale window cache from the previous one.
  cancelAppsRequest();
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  appLaunchStatuses.set([]);
  remoteAppList.set([]);
  appListState.set({ phase: "idle", message: null });
  setWindowsList([]);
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
    s.connect(JSON.stringify(currentViewportPayload(virtualDisplayActive)), {
      signalUrl: hostItem.signalUrl ?? "",
      hostId: hostItem.hostId,
      targetPlatform: activeHostPlatform(),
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
  retryTarget = null;
  remoteClipboard.set("");
  selectedDisplay.set("main");
  if (dragLocked()) {
    toggleDragLock();
  }
  activeSession()?.focusIme(false);
  activeSession()?.disconnect();
  activeSession.set(null);
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  appLaunchStatuses.set([]);
  cancelAppsRequest();
  remoteAppList.set([]);
  appListState.set({ phase: "idle", message: null });
  setWindowsList([]);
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
    setWindowsList(list);
  }
});

function receiveHostStatus(next: SessionStats): void {
  if (activeSession() && next && typeof next.phase === "string") {
    const current = sessionStats().phase;
    if ((current === "failed" || current === "ended") && next.phase !== "failed" && next.phase !== "ended") return;
    sessionStats.set({
      phase: current === "locked" && (next.phase === "connected" || next.phase === "waiting_video") ? "locked" : next.phase,
      path: next.path === "relay" ? "relay" : "direct",
      rttMs: Number(next.rttMs ?? 0),
      fps: Number(next.fps ?? 0),
      bitrateKbps: Number(next.bitrateKbps ?? 0),
      reason: next.reason,
    });
    if (next.phase === "failed" || next.phase === "ended") {
      abortActiveControlWork();
    }
  }
}

host.on<SessionStats>("stats", receiveHostStatus);
host.on<SessionStats>("sessionStatus", receiveHostStatus);

host.on<Record<string, unknown>>("remoteControl", (msg) => {
  if (!activeSession() || !msg || typeof msg.type !== "string") return;
  if (msg.type === "window_list" && Array.isArray(msg.windows)) {
    setWindowsList(msg.windows as WindowEntry[]);
    if (typeof msg.error === "string" && msg.error.length > 0) {
      windowsListError.set(msg.error);
    }
  } else if (msg.type === "app_list") {
    handleAppListMessage(msg);
  } else if (msg.type === "app_launch_result") {
    handleAppLaunchResult(msg);
  } else if (msg.type === "session_locked") {
    const prev = sessionStats();
    if (typeof msg.locked !== "boolean" || prev.phase === "ended" || prev.phase === "failed") return;
    sessionStats.set({ ...prev, phase: msg.locked ? "locked" : "connected" });
  } else if (msg.type === "path_report") {
    const prev = sessionStats();
    if (prev.phase === "failed" || prev.phase === "ended") return;
    sessionStats.set({
      ...prev,
      phase: prev.phase === "locked" || prev.phase === "waiting_video" ? prev.phase : "connected",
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
    s.connect(JSON.stringify(currentViewportPayload(virtualDisplayActive)));
  }
});

host.on<HostItem[]>("hosts", (list) => {
  if (Array.isArray(list)) {
    savedHosts.set(list);
  }
});
