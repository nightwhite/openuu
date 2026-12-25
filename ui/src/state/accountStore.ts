import { host, signal } from "nsh";
import {
  accountBridge,
  type AccountDevice,
  type AccountDirectoryEvent,
  type AccountState,
  passkeyBridge,
  type PasskeyCapability,
  type PasskeyItem,
  type PasskeyRegisterResult,
  type ServerInfo,
} from "./bridge";
import { screen } from "./sessionStore";

export const accountState = signal<AccountState | null>(null);
export const devices = signal<AccountDevice[]>([]);
export const selectedDeviceId = signal<string | null>(null);
export const syncStatus = signal<"synced" | "reconnecting" | "auth_required" | "offline">("offline");
export const directorySnapshotReady = signal<boolean>(false);
export const serverInfo = signal<ServerInfo | null>(null);
export const passkeyCapability = signal<PasskeyCapability>({
  supported: false,
  prfSupported: false,
  domainMatched: false,
});
export const passkeys = signal<PasskeyItem[]>([]);
export const authNotice = signal<string>("");
export const authError = signal<string>("");
export const needsAssertionConfirm = signal<boolean>(false);
export const pendingRegisterResult = signal<PasskeyRegisterResult | null>(null);
export const needsRecoveryUnlock = signal<boolean>(false);
export const enrollModalOpen = signal<boolean>(false);
export const lastCreatedRecoverySecret = signal<string>("");

let stopDirectoryStream: (() => void) | null = null;
let accountInitStarted = false;
export const accountLoading = signal(false);

export function ensureAccountInitialized(): void {
  if (accountInitStarted) return;
  accountInitStarted = true;
  if (accountState() !== null) return;
  accountLoading.set(true);
  void initAccountState()
    .catch(() => authError.set("无法读取本机账户信息"))
    .finally(() => accountLoading.set(false));
}

function sortDevices(list: AccountDevice[]): AccountDevice[] {
  return [...list].sort((a, b) => {
    if (a.online !== b.online) return a.online ? -1 : 1;
    if (a.isCurrentDevice !== b.isCurrentDevice) return a.isCurrentDevice ? -1 : 1;
    return b.lastSeenAt - a.lastSeenAt;
  });
}

export function isComputerDevice(d: AccountDevice): boolean {
  return d.platform === "mac_os" || d.platform === "windows" || d.canBeControlled;
}

export function computerDevices(): AccountDevice[] {
  return sortDevices(devices().filter(isComputerDevice));
}

export function mobileDevices(): AccountDevice[] {
  return sortDevices(devices().filter((d) => !isComputerDevice(d)));
}

export function selectedDevice(): AccountDevice | null {
  const id = selectedDeviceId();
  const list = devices();
  if (id) {
    const found = list.find((d) => d.deviceId === id);
    if (found) return found;
  }
  const computers = computerDevices();
  if (computers.length > 0) return computers[0];
  return list.length > 0 ? list[0] : null;
}

function ensureValidSelection(list: AccountDevice[]): void {
  const cur = selectedDeviceId();
  if (cur && list.some((d) => d.deviceId === cur)) return;
  const sorted = sortDevices(list.filter(isComputerDevice));
  if (sorted.length > 0) {
    selectedDeviceId.set(sorted[0].deviceId);
  } else if (list.length > 0) {
    selectedDeviceId.set(list[0].deviceId);
  } else {
    selectedDeviceId.set(null);
  }
}

export function handleDirectoryEvent(ev: AccountDirectoryEvent): void {
  if (!ev || typeof ev.type !== "string") return;
  if (ev.type === "snapshot") {
    directorySnapshotReady.set(false);
    devices.set(Array.isArray(ev.devices) ? ev.devices : []);
    ensureValidSelection(devices());
    syncStatus.set("synced");
    const cur = accountState();
    if (cur) {
      accountState.set({
        ...cur,
        maxRevocationSeq: ev.maxRevocationSeq,
        cachedDevices: devices(),
      });
    }
    directorySnapshotReady.set(true);
  } else if (ev.type === "presence") {
    devices.set(
      devices().map((d) =>
        d.deviceId === ev.deviceId
          ? { ...d, online: ev.online, lastSeenAt: ev.lastSeenAt, sharingEnabled: ev.sharingEnabled }
          : d,
      ),
    );
  } else if (ev.type === "renamed") {
    devices.set(
      devices().map((d) =>
        d.deviceId === ev.deviceId ? { ...d, displayName: ev.displayName } : d,
      ),
    );
    const cur = accountState();
    if (cur && cur.deviceId === ev.deviceId) {
      accountState.set({ ...cur, displayName: ev.displayName });
    }
  } else if (ev.type === "revocation") {
    const removed = new Set(ev.revokedDeviceIds ?? []);
    const next = devices().filter((d) => !removed.has(d.deviceId));
    devices.set(next);
    ensureValidSelection(next);
    const cur = accountState();
    if (cur) {
      const nextSeq =
        typeof ev.maxRevocationSeq === "number"
          ? Math.max(cur.maxRevocationSeq, ev.maxRevocationSeq)
          : cur.maxRevocationSeq;
      accountState.set({
        ...cur,
        maxRevocationSeq: nextSeq,
        cachedDevices: next,
        revokedDeviceIds: Array.from(new Set([...cur.revokedDeviceIds, ...removed])),
      });
    }
  } else if (ev.type === "revoked_self") {
    directorySnapshotReady.set(false);
    if (stopDirectoryStream) {
      stopDirectoryStream();
      stopDirectoryStream = null;
    }
    accountState.set(null);
    devices.set([]);
    selectedDeviceId.set(null);
    passkeys.set([]);
    lastCreatedRecoverySecret.set("");
    pendingRegisterResult.set(null);
    needsAssertionConfirm.set(false);
    needsRecoveryUnlock.set(false);
    syncStatus.set("offline");
    authError.set("");
    authNotice.set("此设备已被移除授权，本地访问密钥已清除，请重新登录。");
    screen.set("auth");
  } else if (ev.type === "connection_state") {
    if (ev.state !== "connected") directorySnapshotReady.set(false);
    syncStatus.set(
      ev.state === "connected"
        ? "synced"
        : ev.state === "auth_required"
          ? "auth_required"
          : "reconnecting",
    );
  }
}

function startStream(): void {
  directorySnapshotReady.set(false);
  if (stopDirectoryStream) {
    stopDirectoryStream();
  }
  stopDirectoryStream = accountBridge.startDirectoryStream(handleDirectoryEvent);
}

export function retryDirectorySync(): void {
  if (!accountState()) return;
  syncStatus.set("reconnecting");
  startStream();
}

export async function initAccountState(): Promise<AccountState | null> {
  const res = await accountBridge.loadLocalState();
  if (res.signedIn && res.state) {
    accountState.set(res.state);
    const cached = Array.isArray(res.state.cachedDevices) ? res.state.cachedDevices : [];
    devices.set(cached);
    ensureValidSelection(cached);
    syncStatus.set("reconnecting");
    startStream();
    return res.state;
  }
  if (accountState() !== null) {
    return accountState();
  }
  accountState.set(null);
  devices.set([]);
  syncStatus.set("offline");
  return null;
}

export async function probeServer(signalUrl: string): Promise<ServerInfo | null> {
  authError.set("");
  authNotice.set("");
  needsAssertionConfirm.set(false);
  needsRecoveryUnlock.set(false);
  try {
    const info = await accountBridge.probeServer(signalUrl);
    serverInfo.set(info);
    if (info.passkeyEnabled && info.rpId) {
      const cap = await passkeyBridge.capability(info.rpId);
      passkeyCapability.set(cap);
      if (!cap.supported || !cap.domainMatched) {
        authNotice.set(
          cap.reason ?? "当前设备或安装包不支持此服务器的通行密钥，请改用恢复密钥或扫码加入。",
        );
      }
    } else {
      passkeyCapability.set({
        supported: false,
        prfSupported: false,
        domainMatched: false,
        reason: "此服务器未开启通行密钥，请使用恢复密钥或扫码加入。",
      });
      authNotice.set("此服务器未开启通行密钥，请使用恢复密钥或扫码加入。");
    }
    return info;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "无法连接服务器，请检查地址后重试");
    return null;
  }
}

export async function createAccountWithPasskey(
  signalUrl: string,
  deviceName: string,
): Promise<boolean> {
  authError.set("");
  authNotice.set("");
  const info = serverInfo();
  if (!info || !info.passkeyEnabled || !info.rpId) {
    authError.set("请先连接支持通行密钥的服务器");
    return false;
  }
  try {
    const reg = await passkeyBridge.register({
      signalUrl,
      rpId: info.rpId,
      prfEvalFirstB64: info.prfEvalFirstB64,
      label: `${deviceName || "我的设备"} 通行密钥`,
    });
    if (reg.prfState === "needs_assertion") {
      pendingRegisterResult.set(reg);
      needsAssertionConfirm.set(true);
      authNotice.set("请再次验证指纹或面容以完成密钥加密绑定");
      return false;
    }
    const supportsPrf = reg.prfState === "wrapped_immediate" && Boolean(reg.prfOutputB64);
    const done = await accountBridge.completePasskeyRegister({
      signalUrl,
      deviceName,
      label: `${deviceName || "我的设备"} 通行密钥`,
      challengeId: reg.challengeId,
      credentialIdB64: reg.credentialIdB64,
      clientDataJsonB64: reg.clientDataJsonB64,
      attestationObjectB64: reg.attestationObjectB64,
      supportsPrf,
      prfOutputB64: supportsPrf ? reg.prfOutputB64 : undefined,
    });
    lastCreatedRecoverySecret.set(done.recoverySecret);
    if (!supportsPrf) {
      authNotice.set(
        "已创建通行密钥。此设备暂不支持免密自动解锁，请妥善保存恢复密钥，更换新设备时需输入恢复密钥解锁。",
      );
    }
    accountState.set(done.state);
    devices.set(done.state.cachedDevices ?? []);
    ensureValidSelection(devices());
    startStream();
    screen.set("devices");
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "通行密钥创建失败");
    return false;
  }
}

export async function confirmPasskeyRegistrationAssertion(
  signalUrl: string,
  deviceName: string,
): Promise<boolean> {
  const pending = pendingRegisterResult();
  const info = serverInfo();
  if (!pending || !info?.rpId) return false;
  authError.set("");
  try {
    const assertion = await passkeyBridge.login({
      signalUrl,
      rpId: info.rpId,
      prfEvalFirstB64: info.prfEvalFirstB64,
      credentialIdB64: pending.credentialIdB64,
    });
    const supportsPrf = assertion.prfState !== "unsupported" && Boolean(assertion.prfOutputB64);
    const done = await accountBridge.completePasskeyRegister({
      signalUrl,
      deviceName,
      label: `${deviceName || "我的设备"} 通行密钥`,
      challengeId: pending.challengeId,
      credentialIdB64: pending.credentialIdB64,
      clientDataJsonB64: pending.clientDataJsonB64,
      attestationObjectB64: pending.attestationObjectB64,
      supportsPrf,
      prfOutputB64: supportsPrf ? assertion.prfOutputB64 : undefined,
    });
    pendingRegisterResult.set(null);
    needsAssertionConfirm.set(false);
    lastCreatedRecoverySecret.set(done.recoverySecret);
    if (!supportsPrf) {
      authNotice.set(
        "已创建通行密钥。此设备暂不支持免密自动解锁，请妥善保存恢复密钥，更换新设备时需输入恢复密钥解锁。",
      );
    }
    accountState.set(done.state);
    devices.set(done.state.cachedDevices ?? []);
    ensureValidSelection(devices());
    startStream();
    screen.set("devices");
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "二次验证失败");
    return false;
  }
}

export async function signInWithPasskey(
  signalUrl: string,
  deviceName: string,
): Promise<boolean> {
  authError.set("");
  authNotice.set("");
  const info = serverInfo();
  if (!info || !info.passkeyEnabled || !info.rpId) {
    authError.set("请先连接支持通行密钥的服务器");
    return false;
  }
  try {
    const loginRes = await passkeyBridge.login({
      signalUrl,
      rpId: info.rpId,
      prfEvalFirstB64: info.prfEvalFirstB64,
    });
    const done = await accountBridge.completePasskeyLogin({
      signalUrl,
      deviceName,
      challengeId: loginRes.challengeId,
      credentialIdB64: loginRes.credentialIdB64,
      clientDataJsonB64: loginRes.clientDataJsonB64,
      authenticatorDataB64: loginRes.authenticatorDataB64,
      signatureB64: loginRes.signatureB64,
      prfOutputB64: loginRes.prfOutputB64,
    });
    if (loginRes.prfState === "unsupported" || done.needsRecoveryUnlock || !done.state) {
      needsRecoveryUnlock.set(true);
      authNotice.set("当前系统不支持免密自动解锁，请输入恢复密钥完成本机解锁");
      return false;
    }
    lastCreatedRecoverySecret.set("");
    accountState.set(done.state);
    devices.set(done.state.cachedDevices ?? []);
    ensureValidSelection(devices());
    startStream();
    screen.set("devices");
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "通行密钥登录失败");
    return false;
  }
}

export interface AddPasskeyOutcome {
  ok: boolean;
  needsAssertion?: boolean;
  message: string;
}

export async function addPasskeyToCurrentAccount(): Promise<AddPasskeyOutcome> {
  const st = accountState();
  if (!st) {
    return { ok: false, message: "当前未登录账户" };
  }
  authError.set("");
  authNotice.set("");
  let info = serverInfo();
  if (!info || info.signalUrl !== st.signalUrl) {
    info = await probeServer(st.signalUrl);
  }
  if (!info || !info.passkeyEnabled || !info.rpId) {
    return { ok: false, message: authError() || "当前服务器未开启通行密钥" };
  }
  const cap = passkeyCapability();
  if (!cap.supported || !cap.domainMatched) {
    return { ok: false, message: cap.reason ?? "当前设备或安装包不支持此服务器的通行密钥" };
  }
  try {
    const label = `${st.displayName || "我的设备"} 通行密钥`;
    const reg = await passkeyBridge.register({
      signalUrl: st.signalUrl,
      rpId: info.rpId,
      prfEvalFirstB64: info.prfEvalFirstB64,
      label,
    });
    if (reg.prfState === "needs_assertion") {
      pendingRegisterResult.set(reg);
      needsAssertionConfirm.set(true);
      return {
        ok: false,
        needsAssertion: true,
        message: "请再次验证指纹或面容以完成通行密钥绑定",
      };
    }
    const supportsPrf = reg.prfState === "wrapped_immediate" && Boolean(reg.prfOutputB64);
    await accountBridge.completePasskeyRegister({
      signalUrl: st.signalUrl,
      deviceName: st.displayName,
      label,
      challengeId: reg.challengeId,
      credentialIdB64: reg.credentialIdB64,
      clientDataJsonB64: reg.clientDataJsonB64,
      attestationObjectB64: reg.attestationObjectB64,
      supportsPrf,
      prfOutputB64: supportsPrf ? reg.prfOutputB64 : undefined,
    });
    pendingRegisterResult.set(null);
    needsAssertionConfirm.set(false);
    await refreshPasskeys();
    return {
      ok: true,
      message: supportsPrf
        ? "已添加新通行密钥"
        : "已添加新通行密钥（当前设备暂不支持免密自动解锁）",
    };
  } catch (e) {
    return { ok: false, message: e instanceof Error ? e.message : "添加通行密钥失败" };
  }
}

export async function confirmAddPasskeyAssertion(): Promise<AddPasskeyOutcome> {
  const st = accountState();
  const pending = pendingRegisterResult();
  const info = serverInfo();
  if (!st || !pending || !info?.rpId) {
    return { ok: false, message: "当前没有待确认的通行密钥绑定" };
  }
  try {
    const assertion = await passkeyBridge.login({
      signalUrl: st.signalUrl,
      rpId: info.rpId,
      prfEvalFirstB64: info.prfEvalFirstB64,
      credentialIdB64: pending.credentialIdB64,
    });
    const supportsPrf = assertion.prfState !== "unsupported" && Boolean(assertion.prfOutputB64);
    await accountBridge.completePasskeyRegister({
      signalUrl: st.signalUrl,
      deviceName: st.displayName,
      label: `${st.displayName || "我的设备"} 通行密钥`,
      challengeId: pending.challengeId,
      credentialIdB64: pending.credentialIdB64,
      clientDataJsonB64: pending.clientDataJsonB64,
      attestationObjectB64: pending.attestationObjectB64,
      supportsPrf,
      prfOutputB64: supportsPrf ? assertion.prfOutputB64 : undefined,
    });
    pendingRegisterResult.set(null);
    needsAssertionConfirm.set(false);
    await refreshPasskeys();
    return {
      ok: true,
      message: supportsPrf
        ? "已添加新通行密钥"
        : "已添加新通行密钥（当前设备暂不支持免密自动解锁）",
    };
  } catch (e) {
    return { ok: false, message: e instanceof Error ? e.message : "二次验证失败" };
  }
}

export async function createAccountWithRecoveryKey(
  signalUrl: string,
  deviceName: string,
  existingSecret = "",
): Promise<string | null> {
  authError.set("");
  authNotice.set("");
  try {
    const res = await accountBridge.registerWithRecoveryKey(signalUrl, deviceName, existingSecret);
    lastCreatedRecoverySecret.set(res.recoverySecret);
    accountState.set(res.state);
    devices.set(res.state.cachedDevices ?? []);
    ensureValidSelection(devices());
    startStream();
    screen.set("devices");
    return res.recoverySecret;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "创建账户失败");
    return null;
  }
}

export async function signInWithRecoveryKey(
  signalUrl: string,
  deviceName: string,
  recoverySecret: string,
): Promise<boolean> {
  authError.set("");
  authNotice.set("");
  try {
    const res = await accountBridge.loginWithRecoveryKey(signalUrl, deviceName, recoverySecret);
    needsRecoveryUnlock.set(false);
    lastCreatedRecoverySecret.set("");
    accountState.set(res.state);
    devices.set(res.state.cachedDevices ?? []);
    ensureValidSelection(devices());
    startStream();
    screen.set("devices");
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "恢复密钥登录失败");
    return false;
  }
}

export async function joinWithQr(qrUri: string, deviceName: string): Promise<boolean> {
  authError.set("");
  authNotice.set("");
  try {
    const res = await accountBridge.joinViaQr(qrUri, deviceName);
    lastCreatedRecoverySecret.set("");
    accountState.set(res.state);
    devices.set(res.state.cachedDevices ?? []);
    ensureValidSelection(devices());
    startStream();
    screen.set("devices");
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "扫码加入失败");
    return false;
  }
}

export async function renameDevice(deviceId: string, newName: string): Promise<boolean> {
  try {
    const updated = await accountBridge.renameDevice(deviceId, newName);
    devices.set(devices().map((d) => (d.deviceId === deviceId ? { ...d, ...updated } : d)));
    const cur = accountState();
    if (cur && cur.deviceId === deviceId) {
      accountState.set({ ...cur, displayName: updated.displayName });
    }
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "修改设备备注名失败");
    return false;
  }
}

export async function revokeDevice(deviceId: string): Promise<boolean> {
  try {
    const res = await accountBridge.revokeDevice(deviceId);
    const cur = accountState();
    if (cur && cur.deviceId === deviceId) {
      handleDirectoryEvent({ type: "revoked_self", reason: "self_revoked" });
      return true;
    }
    const next = devices().filter((d) => d.deviceId !== deviceId);
    devices.set(next);
    ensureValidSelection(next);
    if (cur) {
      const nextSeq =
        typeof res?.seq === "number" ? Math.max(cur.maxRevocationSeq, res.seq) : cur.maxRevocationSeq;
      accountState.set({
        ...cur,
        maxRevocationSeq: nextSeq,
        cachedDevices: next,
        revokedDeviceIds: Array.from(new Set([...cur.revokedDeviceIds, deviceId])),
      });
    }
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "移除设备失败");
    return false;
  }
}

export async function toggleLocalMacSharing(enabled: boolean): Promise<boolean> {
  try {
    const nextState = await accountBridge.enableLocalMacSharing(enabled);
    accountState.set(nextState);
    devices.set(
      devices().map((d) =>
        d.deviceId === nextState.deviceId
          ? {
              ...d,
              sharingEnabled: nextState.sharingEnabled,
              canBeControlled: nextState.canBeControlled,
              hostPubkeyB64: nextState.hostPubkeyB64,
              deviceCertJson: nextState.deviceCertJson,
              certVersion: nextState.certVersion,
            }
          : d,
      ),
    );
    return true;
  } catch (e) {
    authError.set(e instanceof Error ? e.message : "切换远程连接开关失败");
    return false;
  }
}

export async function refreshPasskeys(): Promise<void> {
  try {
    const list = await accountBridge.listPasskeys();
    passkeys.set(list);
  } catch {
    passkeys.set([]);
  }
}

export async function deletePasskey(credIdB64: string): Promise<boolean> {
  const ok = await accountBridge.deletePasskey(credIdB64);
  if (ok) {
    passkeys.set(passkeys().filter((p) => p.cred_id_b64 !== credIdB64));
  }
  return ok;
}

export async function signOutCurrentDevice(): Promise<void> {
  if (stopDirectoryStream) {
    stopDirectoryStream();
    stopDirectoryStream = null;
  }
  try {
    await accountBridge.signOutLocalDevice();
  } catch (err) {
    if (accountState()) {
      startStream();
    }
    throw err;
  }
  directorySnapshotReady.set(false);
  accountState.set(null);
  devices.set([]);
  selectedDeviceId.set(null);
  passkeys.set([]);
  lastCreatedRecoverySecret.set("");
  pendingRegisterResult.set(null);
  needsAssertionConfirm.set(false);
  needsRecoveryUnlock.set(false);
  syncStatus.set("offline");
  authNotice.set("已退出当前设备登录");
  screen.set("auth");
}

host.on<AccountDirectoryEvent>("accountEvent", (ev) => {
  handleDirectoryEvent(ev);
});
