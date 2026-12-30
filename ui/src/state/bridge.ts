import { appInfo, host, nativeModule } from "nsh";
// The native module shape is generated from the Rust sources; never hand-copy it.
import type { OpenuuAuthModule, RemoteApplicationModule } from "openuu/native";

const mobileStreamPrefix = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
let mobileStreamSequence = 0;

export type FormFactor = "phone" | "tablet" | "desktop";

export type NativeOpenuuAuth = OpenuuAuthModule;

export interface NativeHostControl {
  status(): Promise<string>;
  startPairing(): Promise<string>;
  listTrustedDevices(): Promise<string>;
  revokeDevice(deviceId: string): Promise<boolean>;
  installAndStartHostd(): Promise<boolean>;
  stopHostd(): Promise<boolean>;
  authorizeOwner(reason: string): Promise<boolean>;
  setSshAllowed(enabled: boolean): Promise<boolean>;
  sshTo(hostId: string): Promise<string>;
  sshToAs(hostId: string, user: string): Promise<string>;
  allowSshTo(hostId: string): Promise<string>;
  saveUnlockSecret(hostId: string, secret: string): Promise<boolean>;
  unlockSecretSaved(hostId: string): Promise<boolean>;
  clearUnlockSecret(hostId: string): Promise<boolean>;
  openSharingSettings(): Promise<boolean>;
}

export interface NativeOpenuuSession {
  readonly streamId: string;
  readonly stateJson: string;
  readonly hostId: string;
  configure(configJson: string): void;
  connect(viewportJson: string): void;
  disconnect(): void;
  nextEvent(): Promise<string>;
  sendPointerMove(x: number, y: number): void;
  sendWheel(dx: number, dy: number, precise: boolean): void;
  sendMouseButton(x: number, y: number, button: string, down: boolean): void;
  sendKey(keyCode: number, modifiers: number, down: boolean): void;
  sendTextCommit(text: string): void;
  sendClipboard(text: string): void;
  typeUnlockSecret(): Promise<boolean>;
  setClipboardSync(enabled: boolean): void;
  setAudioEnabled(enabled: boolean): void;
  setShortcutPassthrough(enabled: boolean): void;
  sendAppControl(payloadJson: string): void;
  switchWindow(windowId: number, fontDelta: number): void;
  restorePhysicalDisplay(): void;
  onState(listener: (stateJson: string) => void): void;
}

export interface NativeOpenuuAccount {
  loadLocalState(): string;
  probeServerInfo(signalUrl: string): Promise<string>;
  registerWithRecoveryKey(signalUrl: string, deviceName: string, recoverySecretOpt: string): Promise<string>;
  loginWithRecoveryKey(signalUrl: string, deviceName: string, recoverySecret: string): Promise<string>;
  completePasskeyRegister(paramsJson: string): Promise<string>;
  completePasskeyLogin(paramsJson: string): Promise<string>;
  unlockVaultWithPrf(credIdB64: string, prfOutputB64: string, vaultJson: string): string;
  createQrEnrollmentSession(): Promise<string>;
  joinViaQrEnrollment(qrUri: string, deviceName: string): Promise<string>;
  enableLocalMacSharing(enabled: boolean): Promise<string>;
  renameDevice(deviceId: string, newName: string): Promise<string>;
  revokeDevice(deviceId: string): Promise<string>;
  listPasskeys(): Promise<string>;
  deletePasskey(credIdB64: string): Promise<boolean>;
  signOutLocalDevice(): boolean;
  exportRecoverySecret(): string;
  verifyHostCertAndExtractPubkey(deviceCertJson: string, expectedDeviceId: string): string;
  passkeyCapability?(serverRpId: string): string;
  passkeyRegister?(reqJson: string): Promise<string>;
  passkeyLogin?(reqJson: string): Promise<string>;
}

export interface NativeAccountDirectorySession {
  connect(): void;
  disconnect(): void;
  nextEvent(): Promise<string>;
}

export interface RemoteApplicationTarget {
  hostId: string;
  appId: string;
  appName: string;
}

export interface NativeOpenuuModule {
  OpenuuAuth: NativeOpenuuAuth;
  RemoteApplication?: RemoteApplicationModule;
  OpenuuAccount?: NativeOpenuuAccount;
  HostControl: NativeHostControl;
  OpenuuSession: new (hostId: string) => NativeOpenuuSession;
  AccountDirectorySession?: new () => NativeAccountDirectorySession;
}

export interface AccountDevice {
  deviceId: string;
  displayName: string;
  platform: "mac_os" | "ios" | "ipad_os" | "android" | string;
  canBeControlled: boolean;
  canControl: boolean;
  sharingEnabled: boolean;
  hostPubkeyB64?: string;
  certVersion: number;
  deviceCertJson: string;
  online: boolean;
  lastSeenAt: number;
  isCurrentDevice: boolean;
}

export interface AccountState {
  ownerId: string;
  ownerShortId: string;
  ownerPubkeyB64: string;
  displayName: string;
  deviceId: string;
  signalUrl: string;
  certVersion: number;
  deviceCertJson: string;
  sharingEnabled: boolean;
  canBeControlled: boolean;
  hostPubkeyB64?: string;
  maxRevocationSeq: number;
  cachedDevices: AccountDevice[];
  revokedDeviceIds: string[];
}

export interface ServerInfo {
  protocolVersion: number;
  passkeyEnabled: boolean;
  rpId?: string | null;
  prfEvalFirstB64: string;
  allowLegacyMode?: boolean;
  signalUrl: string;
}

export interface PasskeyCapability {
  supported: boolean;
  prfSupported: boolean;
  domainMatched: boolean;
  reason?: string;
}

export interface PasskeyItem {
  cred_id_b64: string;
  label: string;
  supports_prf: boolean;
  has_vault_wrap: boolean;
  created_at: number;
  last_used_at: number;
}

export interface PasskeyRegisterResult {
  prfState: "wrapped_immediate" | "needs_assertion" | "unsupported";
  challengeId: string;
  credentialIdB64: string;
  clientDataJsonB64: string;
  attestationObjectB64: string;
  prfOutputB64?: string;
}

export interface PasskeyLoginResult {
  prfState: "ready" | "wrapped_immediate" | "unsupported";
  challengeId: string;
  credentialIdB64: string;
  clientDataJsonB64: string;
  authenticatorDataB64: string;
  signatureB64: string;
  prfOutputB64?: string;
}

export type AccountDirectoryEvent =
  | { type: "snapshot"; devices: AccountDevice[]; maxRevocationSeq: number }
  | { type: "presence"; deviceId: string; online: boolean; lastSeenAt: number; sharingEnabled: boolean }
  | { type: "renamed"; deviceId: string; displayName: string }
  | { type: "revocation"; revokedDeviceIds: string[]; maxRevocationSeq: number }
  | { type: "revoked_self"; reason?: string }
  | { type: "connection_state"; state: "connected" | "reconnecting" | "auth_required" };

export interface ParsedQrPayload {
  host_id: string;
  host_name: string;
  signal_url: string;
  code_6digit: string;
  host_pubkey_b64: string;
  fingerprint: string;
  expires_at_unix: number;
}

export interface PairedHostResult {
  hostId: string;
  hostName: string;
  hostPubkeyB64: string;
  fingerprint: string;
  signalUrl: string;
  deviceId?: string;
}

export interface PairedHost extends PairedHostResult {
  deviceId: string;
}

export type PairedHostStatus = "online" | "offline" | "unknown";

export interface ServiceSettings {
  serverUrl: string;
  configured: boolean;
  hosts: PairedHost[];
  sharing: boolean;
  online: boolean;
  code?: string;
  expiresAt?: number;
  screenRecording?: boolean;
  accessibility?: boolean;
  screenLocked?: boolean;
  publishing?: boolean;
  controlling?: boolean;
  hostReloadFailed?: boolean;
  /** This Mac's side of SSH, while it is shared. */
  ssh?: {
    /** Paired Macs may connect. */
    allowed: boolean;
    /** macOS answers SSH: "Remote Login" is on. */
    remoteLogin: boolean;
    user: string;
  };
}

// Check the original path before URL parsing can remove dot segments.
export function serviceOrigin(address: string): string | null {
  const text = address.trim();
  const url = text.includes("://") ? text : `https://${text}`;
  if (!/^(?:https?|wss?):\/\/[^\s@\\/?#%]+(?:\/ws|\/)?$/i.test(url)) return null;
  try {
    const parsed = new URL(url);
    if (!parsed.hostname || parsed.port === "0") return null;
    if (parsed.protocol === "https:" || parsed.protocol === "wss:") return `https://${parsed.host}`;
    if (appInfo().development && /^(?:http|ws):\/\/(?:localhost|127\.0\.0\.1|\[::1\])(?=[:/]|$)/i.test(url)) {
      return `http://${parsed.host}`;
    }
  } catch {
    // An invalid address must not be echoed in the error message.
  }
  return null;
}

function readServiceSettings(value: ServiceSettings): ServiceSettings {
  if (typeof value.configured !== "boolean" || typeof value.sharing !== "boolean"
    || typeof value.online !== "boolean" || !Array.isArray(value.hosts)
    || value.hosts.some(item => typeof item?.hostName !== "string" || typeof item.fingerprint !== "string")) {
    throw new Error("服务配置无效");
  }
  const serverUrl = value.configured ? serviceOrigin(value.serverUrl) : "";
  if (serverUrl === null) throw new Error("服务地址无效");
  const sharing = value.configured && value.sharing;
  const online = sharing && value.online;
  return {
    serverUrl, configured: value.configured, hosts: value.configured ? value.hosts : [], sharing, online,
    screenRecording: value.screenRecording, accessibility: value.accessibility,
    screenLocked: value.screenLocked === true, publishing: value.publishing === true, controlling: value.controlling === true,
    hostReloadFailed: value.hostReloadFailed === true,
    code: online ? value.code : undefined, expiresAt: online ? value.expiresAt : undefined,
    ssh: sharing ? value.ssh : undefined,
  };
}

export interface SessionConnectionConfig {
  signalUrl: string;
  hostId: string;
  targetPlatform?: string;
  hostPubkeyB64: string;
  deviceId: string;
  streamId: string;
  deviceCertJson?: string;
  knownRevocationSeq?: number;
  /** The app is reconnecting on its own, without the user asking. */
  resume?: boolean;
}

export interface SessionBridge {
  readonly streamId: string;
  connect(viewportJson: string, config?: SessionConnectionConfig): void;
  disconnect(): void;
  sendPointerMove(x: number, y: number): void;
  sendWheel(dx: number, dy: number, precise: boolean, across?: number): void;
  sendMouseButton(x: number, y: number, button: "left" | "right", down?: boolean): void;
  sendKey(keyCode: number, modifiers: number): void;
  sendTextCommit(text: string): void;
  sendClipboard(text: string): Promise<boolean>;
  /** Types the login password kept for the Mac on its lock screen. The password never comes here. False: the
   * Keychain gave none. It rejects while the Mac cannot be reached. */
  typeUnlockSecret(): Promise<boolean>;
  /** Whether what is copied on this computer and on the Mac are kept the same. */
  setClipboardSync(enabled: boolean): void;
  setAudioEnabled(enabled: boolean): void;
  setShortcutPassthrough(enabled: boolean): void;
  sendAppControl(payload: Record<string, unknown>): Promise<boolean>;
  switchWindow(windowId: number, fontDelta: number): void;
  restorePhysicalDisplay(): void;
  focusIme(focused: boolean): void;
  /** Where the text being typed goes, in points of the app's view: an iPhone or iPad composes next to it. */
  placeIme?(x: number, y: number): void;
  startEventLoop?(onEvent: (event: { event: string; data: unknown }) => void): void;
}

export function getHostParams(): Record<string, unknown> {
  return (host.params ?? {}) as Record<string, unknown>;
}

export function deriveFormFactor(p: Record<string, unknown>): FormFactor {
  if (p.formFactor === "phone" || p.formFactor === "tablet" || p.formFactor === "desktop") {
    return p.formFactor;
  }
  const plat = typeof p.platform === "string" ? p.platform : "";
  if (plat === "ios") return "phone";
  if (plat === "ipad_os" || plat === "ipados") return "tablet";
  if (plat === "android") {
    const w = Number(p.widthPt ?? 0);
    const h = Number(p.heightPt ?? 0);
    return Math.min(w || 9999, h || 9999) >= 600 && (w > 0 || h > 0) ? "tablet" : "phone";
  }
  return "desktop";
}

export function isEmbeddedMobileHost(): boolean {
  if (!host.available()) return false;
  const plat = typeof getHostParams().platform === "string" ? getHostParams().platform : "";
  return plat === "ios" || plat === "ipad_os" || plat === "ipados" || plat === "android";
}

let cachedNative: NativeOpenuuModule | null = null;
function getNative(): NativeOpenuuModule {
  if (cachedNative) return cachedNative;
  cachedNative = nativeModule<NativeOpenuuModule>("openuu/native");
  return cachedNative;
}

export const openuuBridge = {
  isEmbeddedMobile: isEmbeddedMobileHost,

  canOpenRemoteApplication(): boolean {
    if (isEmbeddedMobileHost() || deriveFormFactor(getHostParams()) !== "desktop") return false;
    try {
      return getNative().RemoteApplication?.supported?.() === true;
    } catch {
      return false;
    }
  },

  async openRemoteApplication(target: RemoteApplicationTarget): Promise<void> {
    if (!this.canOpenRemoteApplication()) throw new Error("当前设备不支持独立远程应用");
    const opened = await getNative().RemoteApplication!.open(target.hostId, target.appId, target.appName);
    if (!opened) throw new Error("无法打开远程应用");
  },

  remoteApplicationTarget(): RemoteApplicationTarget | null {
    if (isEmbeddedMobileHost() || deriveFormFactor(getHostParams()) !== "desktop") return null;
    const raw = getNative().RemoteApplication?.currentTarget();
    if (raw == null) return null;
    const target: unknown = JSON.parse(raw);
    if (!target || typeof target !== "object") throw new Error("远程应用启动信息无效");
    const value = target as Record<string, unknown>;
    if (typeof value.hostId !== "string" || !value.hostId
      || typeof value.appId !== "string" || !value.appId
      || typeof value.appName !== "string" || !value.appName) {
      throw new Error("远程应用启动信息无效");
    }
    return { hostId: value.hostId, appId: value.appId, appName: value.appName };
  },

  async serviceSettings(): Promise<ServiceSettings> {
    const settings = isEmbeddedMobileHost()
      ? await host.call<ServiceSettings>("openuu.serviceSettings", {})
      : JSON.parse(await getNative().OpenuuAuth.serviceSettings());
    return readServiceSettings(settings);
  },

  async configureService(serverUrl: string, serviceKey: string): Promise<ServiceSettings> {
    const settings = isEmbeddedMobileHost()
      ? await host.call<ServiceSettings>("openuu.configureService", { serverUrl, serviceKey })
      : JSON.parse(await getNative().OpenuuAuth.configureService(serverUrl, serviceKey));
    const result = readServiceSettings(settings);
    if (!result.configured || result.serverUrl !== serverUrl) throw new Error("服务器验证失败");
    return result;
  },

  async pairedHostStatus(hostId: string): Promise<PairedHostStatus> {
    try {
      const status = isEmbeddedMobileHost()
        ? await host.call<string>("openuu.pairedHostStatus", { hostId })
        : await getNative().OpenuuAuth.pairedHostStatus(hostId);
      return status === "online" || status === "offline" ? status : "unknown";
    } catch {
      return "unknown";
    }
  },

  async pairByCode(code: string): Promise<PairedHost> {
    if (isEmbeddedMobileHost()) return host.call<PairedHost>("openuu.pairByCode", { code });
    return JSON.parse(await getNative().OpenuuAuth.pairByCode(code));
  },

  async setServiceSharing(enabled: boolean): Promise<ServiceSettings> {
    return readServiceSettings(JSON.parse(await getNative().OpenuuAuth.setServiceSharing(enabled)));
  },

  async showServiceKey(): Promise<boolean> {
    return getNative().OpenuuAuth.showServiceKey();
  },

  openPrivacyPane(screenCapture: boolean): boolean {
    return getNative().OpenuuAuth.openPrivacyPane(screenCapture);
  },

  revealHostApp(): boolean {
    return getNative().OpenuuAuth.revealHostApp();
  },

  async newPairingCode(): Promise<ServiceSettings> {
    return readServiceSettings(JSON.parse(await getNative().OpenuuAuth.newPairingCode()));
  },

  async createWalletSecret(): Promise<string> {
    if (isEmbeddedMobileHost()) {
      const res = await host.call<{ secret: string }>("openuu.createWalletSecret", {});
      return res.secret;
    }
    return getNative().OpenuuAuth.createWalletSecret();
  },

  async importWalletSecret(secret: string): Promise<string> {
    if (isEmbeddedMobileHost()) {
      const res = await host.call<{ pubkeyB64: string }>("openuu.importWalletSecret", { secret });
      return res.pubkeyB64;
    }
    return getNative().OpenuuAuth.importWalletSecret(secret);
  },

  async parsePairingQr(uri: string): Promise<ParsedQrPayload> {
    if (isEmbeddedMobileHost()) {
      return host.call<ParsedQrPayload>("openuu.parsePairingQr", { uri });
    }
    return JSON.parse(getNative().OpenuuAuth.parsePairingQr(uri)) as ParsedQrPayload;
  },

  async scanQr(): Promise<string> {
    const res = await host.call<{ uri: string }>("openuu.scanQr", {});
    return res.uri;
  },

  async listOnlineHosts(signalUrl: string): Promise<Array<{ host_id: string; host_name: string; host_pubkey_b64: string }>> {
    if (isEmbeddedMobileHost()) {
      const res = await host.call<Array<{ host_id: string; host_name: string; host_pubkey_b64: string }>>(
        "openuu.listOnlineHosts",
        { signalUrl },
      );
      return Array.isArray(res) ? res : [];
    }
    const raw = await getNative().OpenuuAuth.listOnlineHosts(signalUrl);
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  },

  async pairHost(opts: {
    signalUrl: string;
    hostId: string;
    hostName?: string;
    hostPubkeyB64?: string;
    code: string;
    deviceName: string;
  }): Promise<PairedHostResult> {
    const origin = serviceOrigin(opts.signalUrl);
    if (!origin) throw new Error("请检查服务器地址");
    const signalUrl = `${origin.replace(/^http/, "ws")}/ws`;
    let { hostId, hostName, hostPubkeyB64 } = opts;
    if (!hostId.trim()) {
      const online = await this.listOnlineHosts(signalUrl);
      if (online.length === 0) throw new Error("未在服务器上找到在线的 Mac");
      if (online.length !== 1) throw new Error("有多台 Mac 在线，请扫描目标 Mac 的配对码");
      const [target] = online;
      if (!target?.host_id?.trim() || !target.host_pubkey_b64?.trim()) throw new Error("无法确认目标 Mac 的身份");
      hostId = target.host_id;
      hostName = target.host_name;
      hostPubkeyB64 = target.host_pubkey_b64;
    }
    let result: PairedHostResult;
    if (isEmbeddedMobileHost()) {
      result = await host.call<PairedHostResult>("openuu.pair", { ...opts, signalUrl, hostId, hostName, hostPubkeyB64 });
    } else {
      const nat = getNative().OpenuuAuth;
      const pubkeyB64 = nat.ensureControllerPubkey("");
      const deviceId = `mac-${pubkeyB64.slice(0, 12).replace(/[^a-zA-Z0-9]/g, "")}`;
      const raw = await nat.pairHost(signalUrl, hostId, deviceId, opts.deviceName, pubkeyB64, opts.code);
      const parsed = JSON.parse(raw);
      result = {
        hostId: parsed.host_id, hostName: hostName || hostId, hostPubkeyB64: parsed.host_pubkey_b64,
        fingerprint: parsed.fingerprint, signalUrl, deviceId,
      };
    }
    if (result.hostId !== hostId || !result.hostPubkeyB64 || (hostPubkeyB64 && result.hostPubkeyB64 !== hostPubkeyB64)) {
      throw new Error("配对回复与目标 Mac 的身份不符");
    }
    return result;
  },

  async hostStatus(): Promise<string> {
    if (isEmbeddedMobileHost()) {
      throw new Error("仅 macOS 客户端支持本机共享设置");
    }
    return getNative().HostControl.status();
  },

  async startPairing(): Promise<string> {
    return getNative().HostControl.startPairing();
  },

  async listTrustedDevices(): Promise<string> {
    return getNative().HostControl.listTrustedDevices();
  },

  async revokeDevice(deviceId: string): Promise<boolean> {
    return getNative().HostControl.revokeDevice(deviceId);
  },

  async installAndStartHostd(): Promise<boolean> {
    return getNative().HostControl.installAndStartHostd();
  },

  async authorizeOwner(reason: string): Promise<boolean> {
    return getNative().HostControl.authorizeOwner(reason);
  },

  /** Asks for this Mac's owner first when letting paired Macs in. */
  async setSshAllowed(enabled: boolean): Promise<boolean> {
    return getNative().HostControl.setSshAllowed(enabled);
  },

  /** The command that reaches a paired Mac over SSH, through a port here. Without the login name there, it leaves a place for it. */
  async sshCommand(hostId: string, username = ""): Promise<string> {
    const { HostControl } = getNative();
    const way = await (username ? HostControl.sshToAs(hostId, username) : HostControl.sshTo(hostId));
    return (JSON.parse(way) as { command: string }).command;
  },

  /** Allows a paired Mac again that was removed here, once the owner has said who they are. */
  async allowSshCommand(hostId: string, username = ""): Promise<string> {
    const way = await getNative().HostControl.allowSshTo(hostId);
    // Asked for again, the way is the same one: only the name in the command is new.
    return username ? this.sshCommand(hostId, username) : (JSON.parse(way) as { command: string }).command;
  },

  /** Keeps the login password of a paired Mac in the Keychain of this one, in place of the one before. */
  async saveUnlockSecret(hostId: string, secret: string): Promise<void> {
    await getNative().HostControl.saveUnlockSecret(hostId, secret);
  },

  /** Whether a login password is kept for a paired Mac. The password itself is never read out here. */
  async unlockSaved(hostId: string): Promise<boolean> {
    return getNative().HostControl.unlockSecretSaved(hostId);
  },

  async clearUnlockSecret(hostId: string): Promise<void> {
    await getNative().HostControl.clearUnlockSecret(hostId);
  },

  async openSharingSettings(): Promise<boolean> {
    return getNative().HostControl.openSharingSettings();
  },

  createSession(hostId: string): SessionBridge {
    if (host.available()) {
      const streamId = `stream-${mobileStreamPrefix}-${++mobileStreamSequence}`;
      let currentViewport = "{}";
      let onEvent: ((event: { event: string; data: unknown }) => void) | undefined;
      return {
        streamId,
        startEventLoop(listener) {
          onEvent = listener;
        },
        connect(viewportJson: string, config?: SessionConnectionConfig) {
          currentViewport = viewportJson;
          void host
            .call("openuu.attachSession", {
              signalUrl: config?.signalUrl ?? "",
              hostId,
              deviceId: config?.deviceId ?? "mobile-device",
              hostPubkeyB64: config?.hostPubkeyB64 ?? "",
              streamId,
              viewportJson: currentViewport,
              deviceCertJson: config?.deviceCertJson,
              knownRevocationSeq: config?.knownRevocationSeq,
              resume: config?.resume,
            })
            .catch(() => {
              if (!config) return; // Viewport update, not an initial connection.
              onEvent?.({ event: "state", data: JSON.stringify({
                phase: "failed", path: "direct", rttMs: 0, fps: 0, bitrateKbps: 0,
                reason: "没能连上。确认那台 Mac 打开了「共享这台 Mac」，再重新连接。",
              }) });
            });
        },
        disconnect() {
          onEvent = undefined;
          void host.call("openuu.disconnectSession", {}).catch(() => {});
        },
        sendPointerMove(x: number, y: number) {
          void host.post("openuu.sendPointer", { type: "mouse_move", x, y });
        },
        sendWheel(dx: number, dy: number, precise: boolean, across?: number) {
          void host.post("openuu.sendPointer", { type: "wheel", dx, dy, precise, ...(across ? { across } : {}) });
        },
        sendMouseButton(x: number, y: number, button: "left" | "right", down?: boolean) {
          if (down === undefined) {
            void host
              .call("openuu.sendControl", { type: "mouse_button", x, y, button, action: "down" })
              .catch(() => {});
            void host
              .call("openuu.sendControl", { type: "mouse_button", x, y, button, action: "up" })
              .catch(() => {});
            return;
          }
          void host
            .call("openuu.sendControl", {
              type: "mouse_button",
              x,
              y,
              button,
              action: down ? "down" : "up",
            })
            .catch(() => {});
        },
        sendKey(keyCode: number, modifiers: number) {
          void host
            .call("openuu.sendControl", { type: "key_event", key_code: keyCode, modifiers, action: "down" })
            .catch(() => {});
          void host
            .call("openuu.sendControl", { type: "key_event", key_code: keyCode, modifiers, action: "up" })
            .catch(() => {});
        },
        sendTextCommit(text: string) {
          // The host takes at most 512 UTF-8 bytes per commit; 128 characters never exceed that.
          for (const piece of text.match(/[^]{1,128}/gu) ?? []) {
            void host.call("openuu.sendControl", { type: "text_commit", text: piece }).catch(() => {});
          }
        },
        async typeUnlockSecret() {
          const typed = await host.call<{ ok?: boolean } | null>("openuu.typeUnlockSecret", {});
          return typed?.ok === true;
        },
        async sendClipboard(text: string) {
          try {
            await host.call("openuu.sendControl", { type: "clipboard_text", text });
            return true;
          } catch {
            return false;
          }
        },
        setClipboardSync(enabled: boolean) {
          void host.call("openuu.setClipboardSync", { enabled }).catch(() => {});
        },
        setAudioEnabled(enabled: boolean) {
          void host.call("openuu.sendControl", { type: "audio_control", enabled }).catch(() => {});
        },
        setShortcutPassthrough(_enabled: boolean) {},
        async sendAppControl(payload: Record<string, unknown>) {
          try {
            await host.call("openuu.sendControl", payload);
            return true;
          } catch {
            return false;
          }
        },
        switchWindow(windowId: number, fontDelta: number) {
          void host
            .call("openuu.sendControl", {
              type: "switch_window",
              window_id: windowId,
              font_delta: fontDelta,
            })
            .catch(() => {});
        },
        restorePhysicalDisplay() {
          void host
            .call("openuu.sendControl", { type: "restore_physical_display", display_id: null })
            .catch(() => {});
        },
        focusIme(focused: boolean) {
          void host.call("openuu.focusIme", { focused }).catch(() => {});
        },
        placeIme(x: number, y: number) {
          void host.post("openuu.placeIme", { x, y });
        },
      };
    }

    const nativeSess = new (getNative().OpenuuSession)(hostId);
    let stopped = false;
    return {
      streamId: nativeSess.streamId,
      connect(viewportJson: string, config?: SessionConnectionConfig) {
        if (config?.signalUrl && config.hostPubkeyB64) {
          nativeSess.configure(
            JSON.stringify({
              signal_url: config.signalUrl,
              target_platform: config.targetPlatform ?? "mac_os",
              host_pubkey_b64: config.hostPubkeyB64,
              device_id: config.deviceId,
              device_cert_json: config.deviceCertJson ?? null,
              known_revocation_seq: config.knownRevocationSeq ?? null,
              resume: config.resume ?? false,
            }),
          );
        }
        nativeSess.connect(viewportJson);
      },
      disconnect() {
        stopped = true;
        nativeSess.disconnect();
      },
      sendPointerMove(x: number, y: number) {
        nativeSess.sendPointerMove(x, y);
      },
      sendWheel(dx: number, dy: number, precise: boolean) {
        nativeSess.sendWheel(dx, dy, precise);
      },
      sendMouseButton(x: number, y: number, button: "left" | "right", down?: boolean) {
        if (down === undefined) {
          nativeSess.sendMouseButton(x, y, button, true);
          nativeSess.sendMouseButton(x, y, button, false);
          return;
        }
        nativeSess.sendMouseButton(x, y, button, down);
      },
      sendKey(keyCode: number, modifiers: number) {
        nativeSess.sendKey(keyCode, modifiers, true);
        nativeSess.sendKey(keyCode, modifiers, false);
      },
      sendTextCommit(text: string) {
        nativeSess.sendTextCommit(text);
      },
      typeUnlockSecret() {
        return nativeSess.typeUnlockSecret();
      },
      async sendClipboard(text: string) {
        try {
          nativeSess.sendClipboard(text);
          return true;
        } catch {
          return false;
        }
      },
      setClipboardSync(enabled: boolean) {
        nativeSess.setClipboardSync(enabled);
      },
      setAudioEnabled(enabled: boolean) {
        nativeSess.setAudioEnabled(enabled);
      },
      setShortcutPassthrough(enabled: boolean) {
        nativeSess.setShortcutPassthrough(enabled);
      },
      async sendAppControl(payload: Record<string, unknown>) {
        try {
          nativeSess.sendAppControl(JSON.stringify(payload));
          return true;
        } catch {
          return false;
        }
      },
      switchWindow(windowId: number, fontDelta: number) {
        nativeSess.switchWindow(windowId, fontDelta);
      },
      restorePhysicalDisplay() {
        nativeSess.restorePhysicalDisplay();
      },
      focusIme(_focused: boolean) {},
      startEventLoop(onEvent: (event: { event: string; data: unknown }) => void) {
        void (async () => {
          while (!stopped) {
            try {
              const raw = await nativeSess.nextEvent();
              if (stopped) break;
              const parsed = JSON.parse(raw) as { event: string; data: unknown };
              onEvent(parsed);
            } catch {
              if (!stopped) onEvent({ event: "state", data: JSON.stringify({
                phase: "failed", path: "direct", rttMs: 0, fps: 0, bitrateKbps: 0,
                reason: "连接已中断，请重新连接",
              }) });
              break;
            }
          }
        })();
      },
    };
  },
};

function useHostAccountRpc(): boolean {
  return host.available();
}

export const accountBridge = {
  async loadLocalState(): Promise<{ signedIn: boolean; state: AccountState | null }> {
    if (useHostAccountRpc()) {
      try {
        return await host.call<{ signedIn: boolean; state: AccountState | null }>(
          "openuu.account.loadLocalState",
          {},
        );
      } catch {
        return { signedIn: false, state: null };
      }
    }
    const acct = getNative().OpenuuAccount;
    if (!acct) return { signedIn: false, state: null };
    return JSON.parse(acct.loadLocalState()) as { signedIn: boolean; state: AccountState | null };
  },

  async probeServer(signalUrl: string): Promise<ServerInfo> {
    if (useHostAccountRpc()) {
      return host.call<ServerInfo>("openuu.account.probeServer", { signalUrl });
    }
    const acct = getNative().OpenuuAccount;
    if (!acct) throw new Error("当前版本不支持账户连接");
    return JSON.parse(await acct.probeServerInfo(signalUrl)) as ServerInfo;
  },

  async registerWithRecoveryKey(
    signalUrl: string,
    deviceName: string,
    recoverySecretOpt = "",
  ): Promise<{ recoverySecret: string; state: AccountState }> {
    if (useHostAccountRpc()) {
      return host.call<{ recoverySecret: string; state: AccountState }>(
        "openuu.account.registerWithRecoveryKey",
        { signalUrl, deviceName, recoverySecretOpt },
      );
    }
    const raw = await getNative().OpenuuAccount!.registerWithRecoveryKey(
      signalUrl,
      deviceName,
      recoverySecretOpt,
    );
    return JSON.parse(raw) as { recoverySecret: string; state: AccountState };
  },

  async loginWithRecoveryKey(
    signalUrl: string,
    deviceName: string,
    recoverySecret: string,
  ): Promise<{ state: AccountState }> {
    if (useHostAccountRpc()) {
      return host.call<{ state: AccountState }>("openuu.account.loginWithRecoveryKey", {
        signalUrl,
        deviceName,
        recoverySecret,
      });
    }
    const raw = await getNative().OpenuuAccount!.loginWithRecoveryKey(
      signalUrl,
      deviceName,
      recoverySecret,
    );
    return JSON.parse(raw) as { state: AccountState };
  },

  async completePasskeyRegister(params: Record<string, unknown>): Promise<{
    recoverySecret: string;
    credIdB64: string;
    hasVaultWrap: boolean;
    state: AccountState;
  }> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.completePasskeyRegister", params);
    }
    const raw = await getNative().OpenuuAccount!.completePasskeyRegister(JSON.stringify(params));
    return JSON.parse(raw);
  },

  async completePasskeyLogin(params: Record<string, unknown>): Promise<{
    needsRecoveryUnlock: boolean;
    state?: AccountState;
    ownerId?: string;
    ownerPubkeyB64?: string;
    credIdB64?: string;
    vaultWrap?: unknown;
  }> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.completePasskeyLogin", params);
    }
    const raw = await getNative().OpenuuAccount!.completePasskeyLogin(JSON.stringify(params));
    return JSON.parse(raw);
  },

  async createQrEnrollment(): Promise<{ qrUri: string; slotId: string; expiresAt: number }> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.createQrEnrollment", {});
    }
    const raw = await getNative().OpenuuAccount!.createQrEnrollmentSession();
    return JSON.parse(raw);
  },

  async joinViaQr(qrUri: string, deviceName: string): Promise<{ state: AccountState }> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.joinViaQr", { qrUri, deviceName });
    }
    const raw = await getNative().OpenuuAccount!.joinViaQrEnrollment(qrUri, deviceName);
    return JSON.parse(raw);
  },

  async enableLocalMacSharing(enabled: boolean): Promise<AccountState> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.enableLocalMacSharing", { enabled });
    }
    const raw = await getNative().OpenuuAccount!.enableLocalMacSharing(enabled);
    return JSON.parse(raw);
  },

  async renameDevice(deviceId: string, newName: string): Promise<AccountDevice> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.renameDevice", { deviceId, newName });
    }
    const raw = await getNative().OpenuuAccount!.renameDevice(deviceId, newName);
    return JSON.parse(raw);
  },

  async revokeDevice(deviceId: string): Promise<{ ok: boolean; seq: number; revokedDeviceId: string }> {
    if (useHostAccountRpc()) {
      return host.call("openuu.account.revokeDevice", { deviceId });
    }
    const raw = await getNative().OpenuuAccount!.revokeDevice(deviceId);
    return JSON.parse(raw);
  },

  async listPasskeys(): Promise<PasskeyItem[]> {
    if (useHostAccountRpc()) {
      const res = await host.call<{ passkeys?: PasskeyItem[] }>("openuu.account.listPasskeys", {});
      return Array.isArray(res?.passkeys) ? res.passkeys : [];
    }
    const raw = await getNative().OpenuuAccount!.listPasskeys();
    const parsed = JSON.parse(raw) as { passkeys?: PasskeyItem[] };
    return Array.isArray(parsed.passkeys) ? parsed.passkeys : [];
  },

  async deletePasskey(credIdB64: string): Promise<boolean> {
    if (useHostAccountRpc()) {
      const res = await host.call<{ deleted?: boolean }>("openuu.account.deletePasskey", { credIdB64 });
      return Boolean(res?.deleted ?? true);
    }
    return getNative().OpenuuAccount!.deletePasskey(credIdB64);
  },

  async signOutLocalDevice(): Promise<boolean> {
    if (useHostAccountRpc()) {
      const res = await host.call<{ ok?: boolean }>("openuu.account.signOut", {});
      return Boolean(res?.ok ?? true);
    }
    return getNative().OpenuuAccount!.signOutLocalDevice();
  },

  async exportRecoverySecret(): Promise<string> {
    if (useHostAccountRpc()) {
      const res = await host.call<{ recoverySecret: string }>(
        "openuu.account.exportRecoverySecret",
        {},
      );
      return res.recoverySecret;
    }
    return getNative().OpenuuAccount!.exportRecoverySecret();
  },

  async verifyHostCert(deviceCertJson: string, expectedDeviceId: string): Promise<string> {
    if (useHostAccountRpc()) {
      const res = await host.call<{ hostPubkeyB64: string }>("openuu.account.verifyHostCert", {
        deviceCertJson,
        expectedDeviceId,
      });
      return res.hostPubkeyB64;
    }
    return getNative().OpenuuAccount!.verifyHostCertAndExtractPubkey(
      deviceCertJson,
      expectedDeviceId,
    );
  },

  startDirectoryStream(onEvent: (ev: AccountDirectoryEvent) => void): () => void {
    if (useHostAccountRpc()) {
      void host.call("openuu.account.connectDirectory", {}).catch(() => {});
      return () => {
        void host.call("openuu.account.disconnectDirectory", {}).catch(() => {});
      };
    }
    const Ctor = getNative().AccountDirectorySession;
    if (!Ctor) return () => {};
    let stopped = false;
    const sess = new Ctor();
    try {
      sess.connect();
    } catch {
      return () => {};
    }
    void (async () => {
      while (!stopped) {
        try {
          const raw = await sess.nextEvent();
          const parsed = JSON.parse(raw) as AccountDirectoryEvent;
          onEvent(parsed);
        } catch {
          break;
        }
      }
    })();
    return () => {
      stopped = true;
      sess.disconnect();
    };
  },
};

export const passkeyBridge = {
  async capability(serverRpId: string): Promise<PasskeyCapability> {
    if (useHostAccountRpc()) {
      try {
        return await host.call<PasskeyCapability>("openuu.passkey.capability", { serverRpId });
      } catch {
        return {
          supported: false,
          prfSupported: false,
          domainMatched: false,
          reason: "当前设备未启用系统通行密钥，请使用恢复密钥或扫码加入。",
        };
      }
    }
    const acct = getNative().OpenuuAccount;
    if (acct?.passkeyCapability) {
      try {
        return JSON.parse(acct.passkeyCapability(serverRpId)) as PasskeyCapability;
      } catch {
        // Fall through to explicit unsupported capability when native query fails
      }
    }
    return {
      supported: false,
      prfSupported: false,
      domainMatched: false,
      reason: "当前本地调试构建未配置通行密钥域名，请使用恢复密钥或扫码加入。",
    };
  },

  async register(params: {
    signalUrl: string;
    rpId: string;
    prfEvalFirstB64: string;
    label: string;
  }): Promise<PasskeyRegisterResult> {
    if (useHostAccountRpc()) {
      return host.call<PasskeyRegisterResult>("openuu.passkey.register", params);
    }
    const acct = getNative().OpenuuAccount;
    if (acct?.passkeyRegister) {
      return JSON.parse(await acct.passkeyRegister(JSON.stringify(params))) as PasskeyRegisterResult;
    }
    throw new Error("当前构建未启用系统通行密钥，请使用恢复密钥创建账户");
  },

  async login(params: {
    signalUrl: string;
    rpId: string;
    prfEvalFirstB64: string;
    credentialIdB64?: string;
  }): Promise<PasskeyLoginResult> {
    if (useHostAccountRpc()) {
      return host.call<PasskeyLoginResult>("openuu.passkey.login", params);
    }
    const acct = getNative().OpenuuAccount;
    if (acct?.passkeyLogin) {
      return JSON.parse(await acct.passkeyLogin(JSON.stringify(params))) as PasskeyLoginResult;
    }
    throw new Error("当前构建未启用系统通行密钥，请使用恢复密钥登录");
  },
};
