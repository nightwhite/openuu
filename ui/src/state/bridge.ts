import { host, nativeModule } from "nsh";

export type FormFactor = "phone" | "tablet" | "desktop";

export interface NativeRsdeskAuth {
  createWalletSecret(): string;
  importWalletSecret(secret: string): string;
  parsePairingQr(uri: string): string;
  ensureControllerPubkey(dataDir: string): string;
  listOnlineHosts(signalUrl: string): Promise<string>;
  pairHost(
    signalUrl: string,
    hostId: string,
    deviceId: string,
    deviceName: string,
    devicePubkeyB64: string,
    code6digit: string,
  ): Promise<string>;
}

export interface NativeHostControl {
  status(): Promise<string>;
  startPairing(): Promise<string>;
  listTrustedDevices(): Promise<string>;
  revokeDevice(deviceId: string): Promise<boolean>;
  installAndStartHostd(): Promise<boolean>;
  stopHostd(): Promise<boolean>;
  authorizeOwner(reason: string): Promise<boolean>;
}

export interface NativeRsdeskSession {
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
  setAudioEnabled(enabled: boolean): void;
  setShortcutPassthrough(enabled: boolean): void;
  switchWindow(windowId: number, fontDelta: number): void;
  restorePhysicalDisplay(): void;
  onState(listener: (stateJson: string) => void): void;
}

export interface NativeRsdeskModule {
  RsdeskAuth: NativeRsdeskAuth;
  HostControl: NativeHostControl;
  RsdeskSession: new (hostId: string) => NativeRsdeskSession;
}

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
}

export interface SessionConnectionConfig {
  signalUrl: string;
  hostId: string;
  hostPubkeyB64: string;
  deviceId: string;
  streamId: string;
}

export interface SessionBridge {
  readonly streamId: string;
  connect(viewportJson: string, config?: SessionConnectionConfig): void;
  disconnect(): void;
  sendPointerMove(x: number, y: number): void;
  sendWheel(dx: number, dy: number, precise: boolean): void;
  sendMouseButton(x: number, y: number, button: "left" | "right", down?: boolean): void;
  sendKey(keyCode: number, modifiers: number): void;
  sendTextCommit(text: string): void;
  sendClipboard(text: string): void;
  setAudioEnabled(enabled: boolean): void;
  setShortcutPassthrough(enabled: boolean): void;
  switchWindow(windowId: number, fontDelta: number): void;
  restorePhysicalDisplay(): void;
  focusIme(focused: boolean): void;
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

let cachedNative: NativeRsdeskModule | null = null;
function getNative(): NativeRsdeskModule {
  if (cachedNative) return cachedNative;
  cachedNative = nativeModule<NativeRsdeskModule>("rsdesk/native");
  return cachedNative;
}

export const rsdeskBridge = {
  isEmbeddedMobile: isEmbeddedMobileHost,

  async createWalletSecret(): Promise<string> {
    if (isEmbeddedMobileHost()) {
      const res = await host.call<{ secret: string }>("rsdesk.createWalletSecret", {});
      return res.secret;
    }
    return getNative().RsdeskAuth.createWalletSecret();
  },

  async importWalletSecret(secret: string): Promise<string> {
    if (isEmbeddedMobileHost()) {
      const res = await host.call<{ pubkeyB64: string }>("rsdesk.importWalletSecret", { secret });
      return res.pubkeyB64;
    }
    return getNative().RsdeskAuth.importWalletSecret(secret);
  },

  async parsePairingQr(uri: string): Promise<ParsedQrPayload> {
    if (isEmbeddedMobileHost()) {
      return host.call<ParsedQrPayload>("rsdesk.parsePairingQr", { uri });
    }
    return JSON.parse(getNative().RsdeskAuth.parsePairingQr(uri)) as ParsedQrPayload;
  },

  async scanQr(): Promise<string> {
    const res = await host.call<{ uri: string }>("rsdesk.scanQr", {});
    return res.uri;
  },

  async listOnlineHosts(signalUrl: string): Promise<Array<{ host_id: string; host_name: string; host_pubkey_b64: string }>> {
    if (isEmbeddedMobileHost()) {
      const res = await host.call<Array<{ host_id: string; host_name: string; host_pubkey_b64: string }>>(
        "rsdesk.listOnlineHosts",
        { signalUrl },
      );
      return Array.isArray(res) ? res : [];
    }
    const raw = await getNative().RsdeskAuth.listOnlineHosts(signalUrl);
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
    if (isEmbeddedMobileHost()) {
      return host.call<PairedHostResult>("rsdesk.pair", opts);
    }
    const nat = getNative().RsdeskAuth;
    const pubkeyB64 = nat.ensureControllerPubkey("");
    let targetHostId = opts.hostId;
    let targetHostName = opts.hostName ?? opts.hostId;
    if (!targetHostId) {
      const online = await this.listOnlineHosts(opts.signalUrl);
      if (online.length === 0) {
        throw new Error("未在牵线服务器上找到在线的 Mac");
      }
      targetHostId = online[0].host_id;
      targetHostName = online[0].host_name;
    }
    const deviceId = `mac-${pubkeyB64.slice(0, 12).replace(/[^a-zA-Z0-9]/g, "")}`;
    const raw = await nat.pairHost(
      opts.signalUrl,
      targetHostId,
      deviceId,
      opts.deviceName,
      pubkeyB64,
      opts.code,
    );
    const parsed = JSON.parse(raw) as { host_id: string; host_pubkey_b64: string; fingerprint: string };
    return {
      hostId: parsed.host_id,
      hostName: targetHostName,
      hostPubkeyB64: parsed.host_pubkey_b64,
      fingerprint: parsed.fingerprint,
      signalUrl: opts.signalUrl,
    };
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

  createSession(hostId: string): SessionBridge {
    const streamId = `stream-${hostId}`;
    if (isEmbeddedMobileHost()) {
      let currentViewport = "{}";
      return {
        streamId,
        connect(viewportJson: string, config?: SessionConnectionConfig) {
          currentViewport = viewportJson;
          void host.call("rsdesk.attachSession", {
            signalUrl: config?.signalUrl ?? "",
            hostId,
            deviceId: config?.deviceId ?? "mobile-device",
            hostPubkeyB64: config?.hostPubkeyB64 ?? "",
            streamId,
            viewportJson: currentViewport,
          });
        },
        disconnect() {
          void host.call("rsdesk.disconnectSession", {});
        },
        sendPointerMove(x: number, y: number) {
          void host.post("rsdesk.sendPointer", { type: "mouse_move", x, y });
        },
        sendWheel(dx: number, dy: number, precise: boolean) {
          void host.post("rsdesk.sendPointer", { type: "wheel", dx, dy, precise });
        },
        sendMouseButton(x: number, y: number, button: "left" | "right", down?: boolean) {
          if (down === undefined) {
            void host.call("rsdesk.sendControl", { type: "mouse_button", x, y, button, action: "down" });
            void host.call("rsdesk.sendControl", { type: "mouse_button", x, y, button, action: "up" });
            return;
          }
          void host.call("rsdesk.sendControl", {
            type: "mouse_button",
            x,
            y,
            button,
            action: down ? "down" : "up",
          });
        },
        sendKey(keyCode: number, modifiers: number) {
          void host.call("rsdesk.sendControl", { type: "key_event", key_code: keyCode, modifiers, action: "down" });
          void host.call("rsdesk.sendControl", { type: "key_event", key_code: keyCode, modifiers, action: "up" });
        },
        sendTextCommit(text: string) {
          void host.call("rsdesk.sendControl", { type: "text_commit", text });
        },
        sendClipboard(text: string) {
          void host.call("rsdesk.sendControl", { type: "clipboard_text", text });
        },
        setAudioEnabled(enabled: boolean) {
          void host.call("rsdesk.sendControl", { type: "audio_control", enabled });
        },
        setShortcutPassthrough(_enabled: boolean) {},
        switchWindow(windowId: number, fontDelta: number) {
          void host.call("rsdesk.sendControl", {
            type: "switch_window",
            window_id: windowId,
            font_delta: fontDelta,
          });
        },
        restorePhysicalDisplay() {
          void host.call("rsdesk.sendControl", { type: "restore_physical_display", display_id: null });
        },
        focusIme(focused: boolean) {
          void host.call("rsdesk.focusIme", { focused });
        },
      };
    }

    const nativeSess = new (getNative().RsdeskSession)(hostId);
    let stopped = false;
    return {
      streamId: nativeSess.streamId,
      connect(viewportJson: string, config?: SessionConnectionConfig) {
        if (config?.signalUrl && config.hostPubkeyB64) {
          nativeSess.configure(
            JSON.stringify({
              signal_url: config.signalUrl,
              host_pubkey_b64: config.hostPubkeyB64,
              device_id: config.deviceId,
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
      sendClipboard(text: string) {
        nativeSess.sendClipboard(text);
      },
      setAudioEnabled(enabled: boolean) {
        nativeSess.setAudioEnabled(enabled);
      },
      setShortcutPassthrough(enabled: boolean) {
        nativeSess.setShortcutPassthrough(enabled);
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
              const parsed = JSON.parse(raw) as { event: string; data: unknown };
              onEvent(parsed);
            } catch {
              break;
            }
          }
        })();
      },
    };
  },
};
