import { Clipboard, computed, effect, host, lifecycle, platform, safeArea, signal } from "nsh";
import {
  accountBridge,
  deriveFormFactor,
  type FormFactor,
  getHostParams,
  openuuBridge,
  type SessionBridge,
} from "./bridge";
import { type PointerMode, prefs, rememberMac, savePrefs, type VideoMode } from "./prefs";

export type AppScreen = "auth" | "devices" | "pairing" | "control" | "host" | "trusted" | "account_security";
export type { FormFactor };

/** The session toolbar has a place of its own on phones and tablets, so it never covers the picture. */
export const SESSION_BAR = 48;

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
  phase: "idle" | "probing_direct" | "switching_relay" | "waiting_video" | "connected" | "reconnecting" | "locked" | "ended" | "failed";
  path: "direct" | "relay";
  rttMs: number;
  fps: number;
  bitrateKbps: number;
  reason?: string;
  /** A failure on the way to the Mac, which trying again may get past. */
  network?: boolean;
  /** The Mac's lock screen is in the picture and takes input, so the session is still usable. */
  lockScreen?: boolean;
  /** The Mac knows the password message. One from before does not, and nothing is typed on its lock screen. */
  takesUnlock?: boolean;
  /** The person sent off a password of their own on the lock screen since the saved one went there. */
  unlockByHand?: boolean;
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
  /** When it was paired, in seconds. */
  created_at?: number;
  last_seen_at: number;
}

const params = getHostParams();
const handheld = params.platform === "ios" || params.platform === "ipad_os";

export const initialFormFactor: FormFactor = deriveFormFactor(params);
const computer = initialFormFactor === "desktop";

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
/** The Mac's lock screen takes input: the session stays operable and shows a banner instead of 「只能看」. */
export const lockScreen = computed<boolean>(() => sessionStats().lockScreen === true);
/** The Mac's lock screen is up, so it refuses window and display changes until unlocked. */
export function windowsLocked(): boolean {
  return sessionStats().phase === "locked" || lockScreen();
}

/** Phones and tablets start with one window of a Mac instead of a whole desktop too small to use. */
function startingDisplay(): "main" | "virtual" {
  return formFactor() !== "desktop" && activeHostPlatform() !== "windows" ? "virtual" : "main";
}

/** A tablet shows the picture near its real size, so a finger can point at things. On a phone it would cover them. */
export const pointerMode = computed<PointerMode>(() => prefs().pointer ?? (initialFormFactor === "tablet" ? "direct" : "trackpad"));
export const dragLocked = signal<boolean>(false);
export const drawerOpen = signal<boolean>(false);
/** The list of paired Macs is open over the session. */
export const macListOpen = signal(false);
export const imeOpen = signal<boolean>(false);
export const remoteClipboard = signal<string>("");
export const audioEnabled = signal<boolean>(true);
export const shortcutPassthrough = signal<boolean>(true);
/** A Mac shows either its own desktop or a virtual display with one window on it. */
export const selectedDisplay = signal<"main" | "virtual">(startingDisplay());

/** Where the pointer is, 0 to 1 across the picture. */
export const cursor = signal({ x: 0.5, y: 0.5 });
/** Where the last click went, which is where typed text goes. */
export const typingAt = signal({ x: 0.5, y: 0.5 });
/** An iPhone or iPad has a real keyboard attached. */
export const hardwareKeyboard = signal(false);
/** Two windows are open side by side in a native view of their own, or about to be. */
export const pairOpen = signal(false);
let pairReturnToDesktop = false;

function restorePairDesktopOnce(): void {
  const restore = pairReturnToDesktop;
  pairReturnToDesktop = false;
  if (restore) restorePhysicalDisplayMode();
}
/** The size of the remote picture in pixels, once this device has shown one. */
export const videoSize = signal<{ width: number; height: number } | null>(null);
/** iPhone and iPad say when the first picture is on screen. Until then there is nothing to operate. */
export const awaitingPicture = signal(false);

/** One short line about what just happened, gone by itself. */
export const sessionNote = signal("");
let noteTimer: ReturnType<typeof setTimeout> | undefined;
export function say(text: string): void {
  clearTimeout(noteTimer);
  sessionNote.set(text);
  if (text) noteTimer = setTimeout(() => sessionNote.set(""), Math.max(4_000, text.length * 200));
}

let restorePhysicalPending = false;
/** The lock screen was up, and what it held back has not been made up for yet. */
let lockedSinceReplay = false;

export function restorePhysicalDisplayMode(): void {
  if (windowsLocked()) {
    restorePhysicalPending = true;
    return;
  }
  restorePhysicalPending = false;
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  selectedDisplay.set("main");
  activeSession()?.restorePhysicalDisplay();
}

/** The person asked for the whole desktop: the next session with this Mac starts there too. */
export function showWholeDesktop(): void {
  rememberMac(activeHostId(), { desktop: true });
  restorePhysicalDisplayMode();
}

/** The virtual display is made for the room the picture really has. */
function currentViewportPayload() {
  const scale = viewportScale();
  const inset = safeArea();
  const mobile = formFactor() !== "desktop";
  const w = Math.max(320, viewportWidth() - (mobile ? Math.round((inset.left + inset.right) * scale) : 0));
  const h = Math.max(320, viewportHeight() - (mobile ? Math.round((inset.top + inset.bottom + SESSION_BAR) * scale) : 0));
  return {
    width: w,
    height: h,
    scale,
    orientation: w >= h ? "landscape" : "portrait",
    virtual_display: selectedDisplay() === "virtual",
  };
}

export function moveCursor(nx: number, ny: number): void {
  const x = Math.max(0, Math.min(1, nx));
  const y = Math.max(0, Math.min(1, ny));
  cursor.set({ x, y });
  activeSession()?.sendPointerMove(x, y);
}

/** The button that is down on the Mac, held by a finger, a mouse or 「按住左键」. */
let holding: "left" | "right" | null = null;

export function clickMouseButton(button: "left" | "right", down?: boolean): void {
  const { x, y } = cursor();
  if (down) holding = button;
  else if (holding === button) holding = null;
  // A click ends with the button up, also when 「按住左键」 had it down.
  if (button === "left" && !down) dragLocked.set(false);
  if (button === "left" && down !== false) typingAt.set({ x, y });
  activeSession()?.sendMouseButton(x, y, button, down);
}

export function toggleDragLock(): void {
  const next = !dragLocked();
  dragLocked.set(next);
  clickMouseButton("left", next);
}

/** Leaves no button down on a Mac that is about to be out of reach. */
function letGo(): void {
  // Also after a mouse click of the other button, which leaves 「按住左键」 as the only record of that one.
  if (dragLocked()) clickMouseButton("left", false);
  if (holding) clickMouseButton(holding, false);
}

/** `across` is how wide the whole picture is in the unit of the distances, when they were measured on it. */
export function sendWheelDelta(dx: number, dy: number, across?: number): void {
  activeSession()?.sendWheel(dx, dy, true, across);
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

/** Puts what this device copied on the clipboard of the Mac. */
export async function sendDeviceClipboard(): Promise<void> {
  const session = activeSession();
  let text = "";
  try {
    text = await Clipboard.readText();
  } catch {
    // Not allowed to read it. It ends the same as an empty clipboard: nothing to send.
  }
  if (!session) return;
  if (session !== activeSession()) return say("连接已经变了，剪贴板没有发出");
  if (!text) return say("没有读到文字。先拷贝一段文字，系统询问时允许粘贴。");
  const sent = await session.sendClipboard(text);
  say(sent && session === activeSession() ? "已发到对方的剪贴板，在那边粘贴就行" : "没能发到对方的剪贴板，请确认连接正常后再试");
}

/** How this Mac's pictures give way when the network is slow. */
export const videoMode = computed<VideoMode>(() => prefs().macs[activeHostId()]?.video ?? "auto");

export function chooseVideoMode(mode: VideoMode): void {
  rememberMac(activeHostId(), { video: mode });
  void sendControlMessage({ type: "video_mode", mode });
}

export function toggleRemoteAudio(): void {
  const next = !audioEnabled();
  audioEnabled.set(next);
  activeSession()?.setAudioEnabled(next);
}

/** A Mac still starting its capture, waking its display first, answers several seconds late. */
const PRIVACY_ANSWER_MS = 10_000;
/** Whether the Mac has confirmed that its own screens are blacked out. The switch shows on only then. */
export const privacyScreen = signal<boolean>(false);
/** What the person chose for this Mac: asked for again each time a session connects. */
export const privacyScreenChoice = computed<boolean>(() => prefs().macs[activeHostId()]?.privacyScreen === true);
let privacyTimer: ReturnType<typeof setTimeout> | undefined;
/** What was last asked for, until the Mac answers it. */
let privacyAsked: boolean | undefined;
/** The Mac left that unanswered for too long: an answer still counts, but it is not asked again. */
let privacyOverdue = false;
/** What this session is still to ask for, once the Mac has answered its handshake. */
let privacyToAsk: boolean | undefined;
/** What a failed session had not heard about, for the one that brings it back. */
let privacyCarried: boolean | undefined;
/** The Mac has sent this session its window list, which answers the handshake. */
let handshakeAnswered = false;

function stopWaitingForPrivacy(): void {
  if (privacyTimer !== undefined) {
    clearTimeout(privacyTimer);
    privacyTimer = undefined;
  }
}

function forgetPrivacyScreen(): void {
  stopWaitingForPrivacy();
  privacyAsked = undefined;
  privacyOverdue = false;
  privacyToAsk = undefined;
  privacyScreen.set(false);
}

function askPrivacyScreen(enabled: boolean): void {
  stopWaitingForPrivacy();
  privacyAsked = enabled;
  privacyOverdue = false;
  void sendControlMessage({ type: "privacy_screen", enabled });
  privacyTimer = setTimeout(() => {
    privacyTimer = undefined;
    // A Mac out of reach has refused nothing: it is asked again once it is back.
    if (sessionStats().phase !== "connected") return;
    privacyOverdue = true;
    // Not asked for again on the next connection, where it would only fail the same way.
    if (enabled) rememberMac(activeHostId(), { privacyScreen: false });
    say("那台 Mac 上的 OpenUU 版本太旧，不支持防窥屏。更新后再试。");
  }, PRIVACY_ANSWER_MS);
}

/** Not before the handshake is answered: the Mac may say first that someone there lit its screens. */
function askPrivacyWhenAnswered(): void {
  if (privacyToAsk === undefined || !handshakeAnswered || sessionStats().phase !== "connected") return;
  const enabled = privacyToAsk;
  privacyToAsk = undefined;
  askPrivacyScreen(enabled);
}

/** Turns the Mac's own screens black from here. Only the Mac's answer shows the switch as on. */
export function togglePrivacyScreen(): void {
  if (pairOpen() || !activeSession()) return;
  const next = !privacyScreen();
  // A black screen is remembered once the Mac says it has one. Wanting it lit needs no one's answer.
  if (!next) rememberMac(activeHostId(), { privacyScreen: false });
  privacyToAsk = undefined;
  askPrivacyScreen(next);
}

const PRIVACY_LIFTED = "那台 Mac 的防窥屏关掉了，那边又能看到屏幕了";

function receivePrivacyScreen(enabled: unknown, atTheMac: unknown): void {
  if (typeof enabled !== "boolean") return;
  const was = privacyScreen();
  privacyScreen.set(enabled);
  // Not an answer to anything: someone at the Mac lit its screens, so black ones are not asked for again.
  if (atTheMac === true) {
    if (was || privacyToAsk === true) say(PRIVACY_LIFTED);
    privacyToAsk = undefined;
    return;
  }
  stopWaitingForPrivacy();
  // Only the answer to asking for a black screen is the person's wish for one.
  if (privacyAsked === true) rememberMac(activeHostId(), { privacyScreen: enabled });
  // Nobody must go on thinking that the screens there are black when they are not.
  if (!enabled && privacyAsked === true) say("那台 Mac 开不了防窥屏，它的屏幕没有变黑");
  else if (!enabled && privacyAsked === undefined && was) say(PRIVACY_LIFTED);
  // Screens already as wanted need no asking. A Mac that only lost its black ones is still asked.
  if (privacyToAsk === enabled) privacyToAsk = undefined;
  privacyAsked = undefined;
  privacyOverdue = false;
}

/** Only between two Macs is what is copied on one there to paste on the other. */
const onMac = ["macos", "mac_os"].includes(String(params.platform ?? platform.os));
export const clipboardSync = computed<boolean>(() => prefs().clipboardSync !== false);
/** The Mac of this session has said that it syncs. */
export const clipboardOffered = signal<boolean>(false);
/** A copy the card shows: under way, waiting for the other Mac's paste to be allowed, or over. */
export interface CopyCard {
  state: "moving" | "waiting" | "done" | "failed";
  /** Moving or done: whether this computer is the one that sent it. */
  sending: boolean;
  done: number;
  total: number;
  /** Moving: bytes a second over the last few seconds, 0 until that can be told. */
  perSecond: number;
  /** Failed: why, in words. */
  reason: string;
  fading: boolean;
}
/** The card at the edge of the picture. A short copy that finishes quickly shows none. */
export const copyCard = signal<CopyCard | null>(null);
/** A copy still under way after this long, or any copy larger than the second number, gets a card. */
const COPY_CARD_AFTER_MS = 500;
const COPY_CARD_AT_ONCE = 1_000_000;
/** How far back the speed is measured. */
const COPY_SPEED_WINDOW_MS = 3_000;
const COPY_DONE_MS = 2_500;
const COPY_FAILED_MS = 6_000;
const COPY_FADE_MS = 300;

/** The transfer under way, from its first report to its end. */
let copyRun: { sending: boolean; total: number; shown: boolean; samples: { at: number; done: number }[]; timer?: ReturnType<typeof setTimeout> } | null = null;
let copyTimer: ReturnType<typeof setTimeout> | undefined;
/** The Mac being copied from is waiting for its pasteboard to be allowed, as on its paste prompt. */
let clipboardWaiting = false;

export function toggleClipboardSync(): void {
  const next = !clipboardSync();
  savePrefs({ clipboardSync: next });
  activeSession()?.setClipboardSync(next);
}

/** Starts from nothing: what was under way for another session is not shown here. */
function resetCopyCard(): void {
  clearTimeout(copyRun?.timer);
  copyRun = null;
  clearTimeout(copyTimer);
  copyCard.set(null);
  clipboardWaiting = false;
}

function movingCard(run: NonNullable<typeof copyRun>): CopyCard {
  const last = run.samples[run.samples.length - 1];
  const span = last.at - run.samples[0].at;
  const perSecond = span >= 500 ? ((last.done - run.samples[0].done) * 1000) / span : 0;
  return { state: "moving", sending: run.sending, done: last.done, total: run.total, perSecond, reason: "", fading: false };
}

function moveCopy(sending: boolean, done: number, total: number): void {
  const now = Date.now();
  if (!copyRun || copyRun.sending !== sending) {
    clearTimeout(copyRun?.timer);
    copyRun = { sending, total, shown: false, samples: [] };
  }
  const run = copyRun;
  run.total = total;
  run.samples = [...run.samples.filter((s) => now - s.at <= COPY_SPEED_WINDOW_MS), { at: now, done }];
  const show = () => {
    clearTimeout(run.timer);
    // The card of a copy that is over makes room, and must not take this one along as it goes.
    clearTimeout(copyTimer);
    run.shown = true;
    copyCard.set(movingCard(run));
  };
  // A wait the card already shows gives way to the copy itself, which has begun.
  if (run.shown || total > COPY_CARD_AT_ONCE || copyCard()?.state === "waiting") show();
  else run.timer ??= setTimeout(() => {
    if (copyRun === run) show();
  }, COPY_CARD_AFTER_MS);
}

/** Shows a card that is over, which then fades; `stayMs` is how long it stays in full. */
function showCopyEnd(card: CopyCard, stayMs: number): void {
  clearTimeout(copyTimer);
  copyCard.set(card);
  copyTimer = setTimeout(() => {
    copyCard.set({ ...card, fading: true });
    copyTimer = setTimeout(() => copyCard.set(null), COPY_FADE_MS);
  }, stayMs);
}

/** Nothing is under way any more. A card that says otherwise goes at once: it has nothing to promise. */
function endCopy(): void {
  clearTimeout(copyRun?.timer);
  copyRun = null;
  const state = copyCard()?.state;
  if (state === "moving" || state === "waiting") resetCopyCard();
}

/** What was copied is on the other pasteboard by now. */
function landCopy(sending: boolean): void {
  const run = copyRun;
  if (run?.sending !== sending) return;
  clearTimeout(run.timer);
  copyRun = null;
  if (!run.shown) return;
  showCopyEnd({ state: "done", sending, done: run.total, total: run.total, perSecond: 0, reason: "", fading: false }, COPY_DONE_MS);
}

function failCopy(reason: string): void {
  clearTimeout(copyRun?.timer);
  copyRun = null;
  showCopyEnd({ state: "failed", sending: false, done: 0, total: 0, perSecond: 0, reason, fading: false }, COPY_FAILED_MS);
}

function receiveClipboardSync(data: unknown): void {
  const sync = data as { state?: unknown; done?: unknown; total?: unknown; sending?: unknown } | null;
  if (!activeSession() || typeof sync?.state !== "string") return;
  const state = sync.state;
  if (state === "sending" || state === "receiving") {
    moveCopy(state === "sending", Number(sync.done), Number(sync.total));
  } else if (state === "done") {
    landCopy(sync.sending === true);
  } else if (state === "idle") {
    endCopy();
  } else if (state === "waiting") {
    clearTimeout(copyTimer);
    copyRun = null;
    copyCard.set({ state: "waiting", sending: false, done: 0, total: 0, perSecond: 0, reason: "", fading: false });
  } else if (state === "available") {
    clipboardOffered.set(onMac && activeHostPlatform() === "mac_os");
  } else if (state === "too_big") {
    failCopy("复制的内容太大，没有同步：文件最多 500 MB，文字和图片最多 64 MB");
  } else if (state === "failed") {
    failCopy(clipboardWaiting ? "对方没有允许粘贴，复制的内容没有同步过去" : "复制的内容没有同步过去");
  }
  clipboardWaiting = state === "waiting";
}

export function usesNativeKeyboard(): boolean {
  return handheld && activeHostPlatform() === "mac_os";
}

host.on("imeDismissed", () => {
  if (usesNativeKeyboard()) imeOpen.set(false);
});

host.on<{ attached: boolean }>("hardwareKeyboard", (keyboard) => hardwareKeyboard.set(keyboard?.attached === true));
host.on("windowPairClosed", () => {
  pairOpen.set(false);
  restorePairDesktopOnce();
});

export function setImeOpen(open: boolean): void {
  if (imeOpen() === open) return;
  imeOpen.set(open);
  activeSession()?.focusIme(open);
}

export function changeTextSize(windowId: number, steps: 1 | -1): void {
  if (windowsLocked()) return;
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  sendWindowSwitch(windowId, steps);
}

/** From one try to the next. An unlock before that comes of the last one: the slowest of a hundred on two Macs took 4 s. */
const UNLOCK_AGAIN_MS = 10_000;
/** The first try may only have woken the display there. A wrong password typed on and on locks the account. */
const UNLOCK_TRIES = 2;
const UNLOCK_FAILED = "自动解锁失败，请检查保存的密码";

/** Only between two Macs: the login password of the other one is kept in the Keychain of this one. */
export const unlockOffered = computed<boolean>(() => onMac && activeHostPlatform() === "mac_os");
/** The Keychain has the login password of this session's Mac. */
export const unlockPasswordSaved = signal<boolean>(false);
/** The saved password is being typed, so nobody should type it too. */
export const unlocking = signal<boolean>(false);
/** Kept across sessions and launches, so that neither buys a wrong password more tries. */
const unlockTries = () => prefs().macs[activeHostId()]?.unlockTries ?? 0;
/** Every try was made and that Mac stayed locked. Nothing is typed again until the password is saved once more. */
export const unlockRefused = computed<boolean>(() => unlockTries() >= UNLOCK_TRIES && !unlocking());
/** The Mac of this session is from before the password message: nothing can be typed on its lock screen. */
export const unlockUnknown = computed<boolean>(() =>
  ["connected", "locked"].includes(sessionStats().phase) && sessionStats().takesUnlock !== true);
export const autoUnlockEnabled = computed<boolean>(() =>
  unlockPasswordSaved() && !unlockRefused() && prefs().macs[activeHostId()]?.autoUnlock !== false);
export const unlockSheetOpen = signal<boolean>(false);
/** What was done on the lock screen that is up. `waiting` until the next try, `typed` when that Mac typed the password
 * of the last one. The next lock screen starts anew. */
let unlockRun: { waiting: boolean; typed?: boolean } = { waiting: false };
/** Counts what was learned about the Keychain: an answer that came late does not undo a newer one. */
let unlockLookup = 0;

function restartUnlocking(): void {
  unlockRun = { waiting: false };
  unlocking.set(false);
}

/** That Mac is unlocked. If the password typed just before did it, it is right, and its tries are counted anew.
 * It did not when the person sent off their own after it. */
function noteUnlocked(): void {
  if (unlockRun.waiting && unlockRun.typed) {
    if (!sessionStats().unlockByHand) rememberMac(activeHostId(), { unlockTries: undefined });
    else if (unlockTries() >= UNLOCK_TRIES) say(UNLOCK_FAILED);
  }
  restartUnlocking();
}

/** Looks whether the Keychain still has the password that it did not give out. */
async function recheckUnlockPassword(hostId: string): Promise<void> {
  const lookup = ++unlockLookup;
  const saved = await openuuBridge.unlockSaved(hostId).catch(() => true);
  if (lookup === unlockLookup) unlockPasswordSaved.set(saved);
}

/** Does the next thing on the lock screen: types the saved password, or gives up. */
async function unlockByItself(): Promise<void> {
  const run = unlockRun;
  const session = activeSession();
  const hostId = activeHostId();
  const tries = unlockTries();
  // Looked at again right before anything is sent: a password must not end up on an unlocked desktop,
  // and what is sent while the picture is away gets lost.
  const able = () => run === unlockRun && session === activeSession() && lockScreen()
    && sessionStats().phase === "connected" && sessionStats().takesUnlock === true && autoUnlockEnabled();
  if (!session || run.waiting || !able()) return;
  if (tries >= UNLOCK_TRIES) {
    // Every try was made and the Mac is still locked: that password is not the one of the Mac.
    unlocking.set(false);
    say(UNLOCK_FAILED);
    return;
  }
  run.waiting = true;
  run.typed = false;
  unlocking.set(true);
  // Counted before it goes, so that leaving meanwhile buys a wrong password no more tries.
  rememberMac(hostId, { unlockTries: tries + 1 });
  // The password goes from the Keychain to the Mac inside the session, and never through this screen. That Mac says
  // whether it typed it.
  const typed = await session.typeUnlockSecret().catch(() => null);
  if (!typed && prefs().macs[hostId]?.unlockTries === tries + 1) rememberMac(hostId, { unlockTries: tries || undefined });
  if (run !== unlockRun) return;
  if (typed === false) {
    // Still waiting, so that this lock screen asks no more: each time macOS might ask the person.
    unlocking.set(false);
    say("没能从钥匙串读出保存的密码，这次请手动解锁");
    void recheckUnlockPassword(hostId);
    return;
  }
  if (typed) run.typed = true;
  else unlocking.set(false);
  // Taken or not, the next try waits for this one, and not for the next state report.
  setTimeout(() => {
    run.waiting = false;
    void unlockByItself();
  }, UNLOCK_AGAIN_MS);
}

function unlockPasswordIs(saved: boolean): void {
  unlockLookup += 1;
  unlockPasswordSaved.set(saved);
  restartUnlocking();
  void unlockByItself();
}

/** Starts anew with the Mac of the session that begins, or with none. */
async function resetUnlocking(): Promise<void> {
  unlockSheetOpen.set(false);
  unlockPasswordIs(false);
  const lookup = unlockLookup;
  if (!activeSession() || !unlockOffered()) return;
  const saved = await openuuBridge.unlockSaved(activeHostId()).catch(() => false);
  if (lookup === unlockLookup) unlockPasswordIs(saved);
}

/** The login name goes into the SSH command, the password into the Keychain. Without one, the saved one stays. */
export async function saveUnlockCredentials(username: string, secret: string | null): Promise<void> {
  const hostId = activeHostId();
  rememberMac(hostId, { username: username || undefined });
  if (!secret) return;
  await openuuBridge.saveUnlockSecret(hostId, secret);
  // Saved once more, so it may be tried again: the person has changed it or confirmed it is right.
  rememberMac(hostId, { unlockTries: undefined });
  if (hostId === activeHostId()) unlockPasswordIs(true);
}

/** The login name stays: the SSH command needs it without a password too. */
export async function forgetUnlockCredentials(): Promise<void> {
  const hostId = activeHostId();
  await openuuBridge.clearUnlockSecret(hostId);
  rememberMac(hostId, { unlockTries: undefined });
  if (hostId === activeHostId()) unlockPasswordIs(false);
}

export function setAutoUnlock(enabled: boolean): void {
  rememberMac(activeHostId(), { autoUnlock: enabled });
  restartUnlocking();
  void unlockByItself();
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
const FIRST_WINDOW_DEADLINE_MS = 6_000;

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

/** The window the picture shows, or null for the whole desktop. */
export const currentWindow = computed(() =>
  activeHostPlatform() !== "windows" && selectedDisplay() === "main" ? null : windowsList().find((w) => w.is_on_virtual_display) ?? null);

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

export function refreshWindows(): void {
  if (windowsLocked()) return;
  void sendControlMessage({ type: "request_windows" });
}

export function requestInstalledApps(): void {
  if (windowsLocked()) return;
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
  rememberMac(activeHostId(), { desktop: false, ...(flow.selectedWindowId !== null ? { window: flow.selectedWindowId } : {}) });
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
  if (windowsLocked() || activeHostPlatform() === "windows" || selectedDisplay() === "virtual") return;
  selectedDisplay.set("virtual");
  const s = activeSession();
  if (s && formFactor() !== "desktop") {
    s.connect(JSON.stringify(currentViewportPayload()));
  }
}

export function canOpenWindowPair(): boolean {
  return params.platform === "ipad_os" && activeHostPlatform() === "mac_os";
}

export async function openWindowPair(first: WindowEntry, second: WindowEntry): Promise<void> {
  const session = activeSession();
  if (!session || pairOpen() || windowsLocked() || !canOpenWindowPair() || first.window_id === second.window_id) return;
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  letGo();
  setImeOpen(false);
  const wasDesktop = selectedDisplay() === "main";
  pairReturnToDesktop = wasDesktop;
  ensureVirtualDisplay();
  pairOpen.set(true);
  // iOS presents one thing at a time, so the list has to leave first.
  drawerOpen.set(false);
  try {
    await host.call("openuu.openWindowPair", { streamId: session.streamId, windows: [first, second] });
  } catch (e) {
    if (session !== activeSession()) return;
    pairOpen.set(false);
    restorePairDesktopOnce();
    say(e instanceof Error && e.message ? e.message : "没能并排打开，请再试一次");
  }
}

/** A phone enlarges the text of a window as it opens. One that is open already keeps its size: each step adds up. */
function openingTextSteps(windowId: number): number {
  if (formFactor() !== "phone" || activeHostPlatform() === "windows") return 0;
  return windowsList().find((w) => w.window_id === windowId)?.is_on_virtual_display ? 0 : 2;
}

function sendWindowSwitch(windowId: number, fontDelta: number): void {
  if (windowsLocked()) return;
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
    sendWindowSwitch(w.window_id, openingTextSteps(w.window_id));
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
  // Nor is a switch given up before what the lock held back was made up for.
  if (windowsLocked() || lockedSinceReplay) {
    scheduleLaunchPoll(flow);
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
  if (!windowsLocked()) void sendControlMessage({ type: "request_windows" });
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
  /** Opened by the app itself on connecting, so it must never leave an empty screen behind. */
  automatic: boolean;
  fontDelta: number;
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
  rememberMac(activeHostId(), flow.automatic ? { window: flow.windowId } : { window: flow.windowId, desktop: false });
  if (!flow.automatic) drawerOpen.set(false);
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
  if (windowsLocked() || lockedSinceReplay) {
    scheduleManualSwitchPoll(flow);
    return;
  }
  if (Date.now() > flow.deadline) {
    manualSwitchFlow = null;
    if (flow.automatic) {
      say("没能单独打开窗口，先显示整个桌面");
      restorePhysicalDisplayMode();
      return;
    }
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
  openWindow(windowId, false);
}

function openWindow(windowId: number, automatic: boolean): void {
  if (!activeSession() || windowsLocked()) return;
  if (manualSwitchFlow && manualSwitchFlow.windowId === windowId) {
    manualSwitchFlow.automatic &&= automatic;
    return;
  }
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  const fontDelta = openingTextSteps(windowId);
  const flow: ManualSwitchFlow = {
    windowId,
    automatic,
    fontDelta,
    gen: activeSessionGen,
    sendVersion: windowsListVersion,
    deadline: Date.now() + (automatic ? FIRST_WINDOW_DEADLINE_MS : CONTROL_DEADLINE_MS),
    timer: null,
  };
  manualSwitchFlow = flow;
  windowSwitchState.set({ windowId, phase: "switching", message: null });
  sendWindowSwitch(windowId, fontDelta);
  scheduleManualSwitchPoll(flow);
}

// --- session-level abort -------------------------------------------------------

function abortActiveControlWork(): void {
  if (reconnecting && !privacyOverdue) privacyCarried = privacyAsked ?? privacyToAsk;
  // Keep the retry prompt clear of the previous device's controls.
  forgetPrivacyScreen();
  restorePhysicalPending = false;
  resetCopyCard();
  imeOpen.set(false);
  dragLocked.set(false);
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
        reportConnection({ ...parsed, lockScreen: parsed.lockScreen === true });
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
      if (Array.isArray(parsed)) receiveWindows(parsed);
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
      if (message.type === "privacy_screen") receivePrivacyScreen(message.enabled, message.at_the_mac);
    } catch {
      // Ignore malformed control messages.
    }
  } else if (ev.event === "clipboard" && typeof ev.data === "string") {
    remoteClipboard.set(ev.data);
  } else if (ev.event === "clipboard_sync") {
    receiveClipboardSync(ev.data);
  }
}

let activeSessionGen = 0;
let retryTarget: HostItem | null = null;

/** The native views of phones and tablets report their first picture. The Mac client reports it as a phase. */
const reportsPicture = params.platform === "ios" || params.platform === "ipad_os" || params.platform === "android";

/** A session that lost its way to the Mac is tried again by itself for this long. */
const RECONNECT_FOR_MS = 120_000;
/** The link was silent for a while before it counted as lost, so the first try waits no longer. A failed one
 * costs little, and what waits after it is added to the time the network was gone. */
const RECONNECT_AFTER_MS = [0, 1_000, 2_000];
/** Set while such a session is being brought back. `timer` is set while the next try waits. */
let reconnecting: { until: number; tries: number; timer: ReturnType<typeof setTimeout> | null } | null = null;
/** Whether the session on screen got to its Mac: only then is losing it worth a try of its own. */
let reached = false;
/** A computer's session reports every second, so a silence as long as the window means the computer slept. */
let heardAt = 0;
let slept = false;
/** Set while a phone has been in the background and is not yet back in front. */
let wasAway = false;

function stopReconnecting(): void {
  if (reconnecting?.timer != null) clearTimeout(reconnecting.timer);
  reconnecting = null;
}

/** Whether a lost session is taken in hand, to be tried again. */
function reconnectLater(next: SessionStats): boolean {
  if (!next.network || !retryTarget || slept || !(reached || reconnecting)) return false;
  if (reconnecting?.timer != null) return true;
  // An attempt may also fail while a phone is away, and that time does not count either.
  const until = reconnecting && !wasAway ? reconnecting.until : Date.now() + RECONNECT_FOR_MS;
  const tries = reconnecting?.tries ?? 0;
  if (Date.now() >= until) return false;
  const wait = RECONNECT_AFTER_MS[Math.min(tries, RECONNECT_AFTER_MS.length - 1)];
  reconnecting = { until, tries: tries + 1, timer: setTimeout(() => reconnectNow(next), wait) };
  return true;
}

// Only time in the background does not count. A Face ID prompt makes a phone inactive as well, and
// every try asks for one: counted from there, the tries would never end.
effect(() => {
  const state = lifecycle();
  if (!handheld) return;
  if (state === "background") wasAway = true;
  else if (state === "active" && wasAway) {
    wasAway = false;
    if (reconnecting) reconnecting.until = Date.now() + RECONNECT_FOR_MS;
  }
});

function reconnectNow(lost: SessionStats): void {
  const waiting = reconnecting;
  const target = retryTarget;
  if (!waiting || !target) return;
  // An iPhone or iPad connects nothing from the background, and time spent there does not count. A Mac's
  // window is as often watched while another app is in front, so a Mac does not wait.
  if (handheld && lifecycle() !== "active") {
    reconnecting = { ...waiting, timer: setTimeout(() => reconnectNow(lost), 1_000) };
    return;
  }
  // Not once the window has passed: a computer may have slept through it, and the Mac be in other hands.
  if (computer && Date.now() >= waiting.until) {
    stopReconnecting();
    sessionStats.set(lost);
    return;
  }
  again(target, true);
  reconnecting = { ...waiting, timer: null };
  sessionStats.set({ ...sessionStats(), phase: "reconnecting" });
}

/** Trying again is the same visit: a muted Mac stays muted, the shortcuts go where they went, a window comes back. */
function again(target: HostItem, resume = false): void {
  const sound = audioEnabled();
  const shortcuts = shortcutPassthrough();
  // Also one that an earlier, failed try still had to bring back.
  const windowed = selectedDisplay() === "virtual" || firstWindowGen === activeSessionGen;
  const carried = privacyCarried;
  // A new stream ID resets the decoder even when the viewer stays mounted.
  startControlSession(target, true, resume);
  if (carried !== undefined) privacyToAsk = carried;
  audioEnabled.set(sound);
  shortcutPassthrough.set(shortcuts);
  if (windowed) firstWindowGen = activeSessionGen;
}

// A phone or tablet starts on an empty virtual display, so the first window
// list of a session also picks what to show on it.
let firstWindowGen = 0;

function openFirstWindow(): void {
  if (!firstWindowGen || firstWindowGen !== activeSessionGen) return;
  // The Mac refuses window and display changes while its lock screen is up: do it once unlocked.
  if (windowsLocked()) return;
  // The Mac client drops a window switch sent before its picture is there.
  if (computer && sessionStats().phase !== "connected") return;
  firstWindowGen = 0;
  const hostId = activeHostId();
  // The list is front to back. OpenUU's own window on that Mac is never what someone came for.
  const windows = windowsList().filter((w) => w.app_name.toLowerCase() !== "openuu");
  const wanted = windows.find((w) => w.window_id === prefs().macs[hostId]?.window) ?? windows[0];
  if (prefs().macs[hostId]?.desktop || !wanted) restorePhysicalDisplayMode();
  else openWindow(wanted.window_id, true);
}

let notedGen = 0;
/** Keeps what the home screen shows about this Mac: when it was used and which route it took. */
function noteConnection(): void {
  const { phase, path } = sessionStats();
  if (phase !== "connected") return;
  const hostId = activeHostId();
  if (notedGen === activeSessionGen && prefs().macs[hostId]?.path === path) return;
  notedGen = activeSessionGen;
  rememberMac(hostId, { at: Date.now(), path });
}

function reportConnection(report: SessionStats): void {
  slept ||= computer && heardAt > 0 && Date.now() - heardAt >= RECONNECT_FOR_MS;
  heardAt = Date.now();
  let next = report;
  if (report.phase === "failed" && reconnectLater(report)) next = { ...report, phase: "reconnecting", reason: undefined };
  else if (report.phase === "failed" || report.phase === "ended") stopReconnecting();
  else if (report.phase === "connected" || report.phase === "locked") {
    reached = true;
    stopReconnecting();
  } else if (reconnecting) next = { ...report, phase: "reconnecting" };
  // Only a session that takes input carries its lock screen; view-only locking keeps phase "locked".
  next = {
    ...next,
    lockScreen: report.lockScreen === true && !["idle", "probing_direct", "switching_relay", "locked", "failed", "ended"].includes(report.phase),
  };
  const arrived = next.phase === "connected" && sessionStats().phase !== "connected";
  sessionStats.set(next);
  lockedSinceReplay ||= windowsLocked();
  // The other Mac keeps the choice an earlier session made.
  if (arrived) activeSession()?.setAudioEnabled(audioEnabled());
  // Its picture mode it does not: each connection starts on auto.
  if (arrived && videoMode() !== "auto") void sendControlMessage({ type: "video_mode", mode: videoMode() });
  // A request whose answer may have been lost with the link.
  if (arrived && privacyAsked !== undefined && !privacyOverdue) askPrivacyScreen(privacyAsked);
  askPrivacyWhenAnswered();
  // A computer may have had the window list before the picture, or the Mac may just have been unlocked.
  if (next.phase === "connected" && !windowsLocked()) {
    if (restorePhysicalPending) restorePhysicalDisplayMode();
    if (lockedSinceReplay) {
      lockedSinceReplay = false;
      // A locked Mac names no windows, and they may have changed by now.
      refreshWindows();
      // Time while the lock screen refused changes does not count against a switch still on its way.
      if (manualSwitchFlow) manualSwitchFlow.deadline = Date.now() + CONTROL_DEADLINE_MS;
      if (appLaunchFlow) appLaunchFlow.deadline = Date.now() + CONTROL_DEADLINE_MS;
      // A switch asked for just before the lock was refused with the rest: do it now if it still waits.
      const waiting = manualSwitchFlow;
      if (waiting) {
        const shown = windowsList().find((w) => w.window_id === waiting.windowId);
        if (!shown || !shown.is_on_virtual_display) sendWindowSwitch(waiting.windowId, waiting.fontDelta);
      }
      const launching = appLaunchFlow;
      if (launching && launching.selectedWindowId !== null) {
        const shown = windowsList().find((w) => w.window_id === launching.selectedWindowId);
        if (!shown || !shown.is_on_virtual_display) {
          sendWindowSwitch(launching.selectedWindowId, openingTextSteps(launching.selectedWindowId));
        }
      }
    }
    if (windowsList().length) openFirstWindow();
    noteUnlocked();
  }
  void unlockByItself();
  noteConnection();
}

export function canRetryControl(): boolean {
  return retryTarget !== null;
}

export function retryControlSession(): void {
  const target = retryTarget;
  if (!target || !["failed", "ended"].includes(sessionStats().phase)) return;
  again(target);
}

export function startControlSession(hostItem: HostItem, retryable = false, resume = false): void {
  const gen = ++activeSessionGen;
  stopReconnecting();
  reached = false;
  heardAt = 0;
  slept = false;
  letGo();
  forgetPrivacyScreen();
  privacyCarried = undefined;
  handshakeAnswered = false;
  restorePhysicalPending = false;
  lockedSinceReplay = false;
  if (imeOpen()) activeSession()?.focusIme(false);
  activeSession()?.disconnect();
  // Android's screens never ask for this, and what an ended session says there is to press it.
  retryTarget = retryable || params.platform === "android" ? hostItem : null;
  drawerOpen.set(false);
  remoteClipboard.set("");
  clipboardOffered.set(false);
  resetCopyCard();
  imeOpen.set(false);
  shortcutPassthrough.set(true);
  audioEnabled.set(true);
  cursor.set({ x: 0.5, y: 0.5 });
  typingAt.set({ x: 0.5, y: 0.5 });
  pairOpen.set(false);
  pairReturnToDesktop = false;
  videoSize.set(null);
  awaitingPicture.set(reportsPicture);
  say("");
  activeHostId.set(hostItem.hostId);
  activeHostName.set(hostItem.hostName);
  activeHostPlatform.set(hostItem.targetPlatform ?? "mac_os");
  privacyToAsk = activeHostPlatform() !== "windows" && privacyScreenChoice() ? true : undefined;
  const s = openuuBridge.createSession(hostItem.hostId);
  activeSession.set(s);
  // Reconnecting by itself is the same visit: a password that did not help is not tried again on each connection.
  if (!resume) void resetUnlocking();
  // Before it connects, so that a sync that was switched off never starts.
  if (onMac && activeHostPlatform() === "mac_os") s.setClipboardSync(clipboardSync());
  s.startEventLoop?.((event) => {
    if (activeSessionGen === gen && activeSession() === s) handleSessionEvent(event);
  });

  // A Mac last used as a whole desktop starts there: no virtual display is made only to be taken away again.
  selectedDisplay.set(prefs().macs[hostItem.hostId]?.desktop ? "main" : startingDisplay());
  // A fresh (or replaced) session must not inherit any in-flight control work
  // or stale window cache from the previous one.
  cancelAppsRequest();
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  appLaunchStatuses.set([]);
  remoteAppList.set([]);
  appListState.set({ phase: "idle", message: null });
  setWindowsList([]);
  firstWindowGen = selectedDisplay() === "virtual" ? gen : 0;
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
    s.connect(JSON.stringify(currentViewportPayload()), {
      signalUrl: hostItem.signalUrl ?? "",
      hostId: hostItem.hostId,
      targetPlatform: activeHostPlatform(),
      hostPubkeyB64: verifiedPubkey,
      deviceId: hostItem.deviceId ?? `dev-${hostItem.fingerprint.slice(0, 8)}`,
      streamId: s.streamId,
      deviceCertJson: hostItem.deviceCertJson,
      knownRevocationSeq: hostItem.knownRevocationSeq,
      resume,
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
  stopReconnecting();
  reached = false;
  forgetPrivacyScreen();
  privacyCarried = undefined;
  restorePhysicalPending = false;
  lockedSinceReplay = false;
  remoteClipboard.set("");
  selectedDisplay.set("main");
  letGo();
  activeSession()?.focusIme(false);
  activeSession()?.disconnect();
  activeSession.set(null);
  void resetUnlocking();
  cancelAppLaunchFlow(appLaunchFlow);
  cancelManualSwitchFlow();
  appLaunchStatuses.set([]);
  cancelAppsRequest();
  remoteAppList.set([]);
  appListState.set({ phase: "idle", message: null });
  setWindowsList([]);
  drawerOpen.set(false);
  macListOpen.set(false);
  imeOpen.set(false);
  videoSize.set(null);
  awaitingPicture.set(false);
  say("");
  sessionStats.set({
    phase: "ended",
    path: "direct",
    rttMs: 0,
    fps: 0,
    bitrateKbps: 0,
  });
  screen.set("devices");
}

function receiveWindows(list: unknown[]): void {
  setWindowsList(list);
  handshakeAnswered = true;
  askPrivacyWhenAnswered();
  openFirstWindow();
}

host.on<WindowEntry[]>("windows", (list) => {
  if (Array.isArray(list)) receiveWindows(list);
});

host.on<{ streamId: string; width: number; height: number }>("videoSize", (size) => {
  if (!size || size.streamId !== activeSession()?.streamId || !(size.width > 0 && size.height > 0)) return;
  videoSize.set({ width: size.width, height: size.height });
  awaitingPicture.set(false);
});

/** iPhone and iPad name the session a report is about. One that was left says nothing about the next Mac. */
const stale = (report: unknown): boolean => {
  const { streamId } = report as { streamId?: string };
  return !!streamId && streamId !== activeSession()?.streamId;
};

function receiveHostStatus(next: SessionStats): void {
  if (activeSession() && next && typeof next.phase === "string" && !stale(next)) {
    const prev = sessionStats();
    const current = prev.phase;
    if ((current === "failed" || current === "ended") && next.phase !== "failed" && next.phase !== "ended") return;
    const lockScreen = typeof next.lockScreen === "boolean"
      ? next.lockScreen
      : (next.phase === "connected" || next.phase === "reconnecting" || next.phase === "waiting_video") && prev.lockScreen === true;
    reportConnection({
      phase: current === "locked" && (next.phase === "connected" || next.phase === "waiting_video") && !lockScreen ? "locked" : next.phase,
      path: next.path === "relay" ? "relay" : "direct",
      rttMs: Number(next.rttMs ?? 0),
      fps: Number(next.fps ?? 0),
      bitrateKbps: Number(next.bitrateKbps ?? 0),
      reason: next.reason,
      network: next.network === true,
      lockScreen,
      takesUnlock: next.takesUnlock === true,
      unlockByHand: next.unlockByHand === true,
    });
    if (next.phase === "failed" || next.phase === "ended") {
      abortActiveControlWork();
    }
  }
}

host.on<SessionStats>("stats", receiveHostStatus);
host.on("clipboardSync", receiveClipboardSync);
host.on<SessionStats>("sessionStatus", receiveHostStatus);

host.on<Record<string, unknown>>("remoteControl", (msg) => {
  if (!activeSession() || !msg || typeof msg.type !== "string" || stale(msg)) return;
  if (msg.type === "window_list" && Array.isArray(msg.windows)) {
    receiveWindows(msg.windows);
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
    const controllable = msg.controllable === true;
    // A lock screen that takes input is not a picture: while the picture of the session is still on its way,
    // the phase stays "waiting_video", and what is typed before it is there would be lost.
    const waitingPicture = msg.locked && controllable && prev.phase === "waiting_video";
    reportConnection({
      ...prev,
      phase: msg.locked && !controllable ? "locked" : waitingPicture ? "waiting_video" : "connected",
      lockScreen: msg.locked && controllable,
    });
  } else if (msg.type === "privacy_screen") {
    receivePrivacyScreen(msg.enabled, msg.at_the_mac);
  } else if (msg.type === "path_report") {
    const prev = sessionStats();
    if (prev.phase === "failed" || prev.phase === "ended") return;
    reportConnection({
      ...prev,
      // A report that still gets through does not say that the way back to the Mac works.
      phase: ["locked", "waiting_video", "reconnecting"].includes(prev.phase) ? prev.phase : "connected",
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
    s.connect(JSON.stringify(currentViewportPayload()));
  }
});

host.on<HostItem[]>("hosts", (list) => {
  if (Array.isArray(list)) {
    savedHosts.set(list);
  }
});
