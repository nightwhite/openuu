import type { Signal } from "nsh";
import { openuuBridge, type ServiceSettings } from "../../state/bridge";
import { canIssueCode, hasLiveCode, type Service } from "../../state/service";
import { serviceError } from "../../state/serviceErrors";
import type { TrustedDevice } from "../../state/sessionStore";

export type Sharing = "off" | "locked" | "permissions" | "offline" | "ready";

/** Turning sharing on is approved once; for this long that also covers the first code, which has to wait for the permissions. */
export const APPROVAL_MS = 10 * 60_000;
/** System Settings usually comes up within a second, at worst in about ten. */
export const OPENING_MS = 10_000;

export interface SharingFlow {
  approvedUntil: number;
  disposed: boolean;
}

export interface SharingContext {
  service: Service;
  error: Signal<string>;
  showing: Signal<boolean>;
  triedPrivacy: Signal<boolean>;
  opening: Signal<"screenRecording" | "accessibility" | null>;
  /** The system is asking who is at the Mac. */
  verifying: Signal<boolean>;
  flow: SharingFlow;
}

/** While the system asks who is at the Mac, the card says what it waits for. */
export function whileVerifying<T>(ctx: SharingContext, prompt: Promise<T>): Promise<T> {
  ctx.verifying.set(true);
  return prompt.finally(() => ctx.verifying.set(false));
}

export function sharingState(now: ServiceSettings): Sharing {
  if (!now.sharing) return "off";
  if (now.screenLocked) return "locked";
  if (now.screenRecording !== true || now.accessibility !== true) return "permissions";
  return now.online ? "ready" : "offline";
}

export function sharingBadge(service: Service, state: Sharing, verifying: boolean): string {
  const now = service.settings();
  if (verifying) return "等待验证…";
  if (service.pending() === "enable") return "正在打开…";
  if (service.pending() === "disable") return "正在关闭…";
  switch (state) {
    case "locked": return "已锁屏";
    case "permissions": return now.screenRecording === true || now.accessibility === true ? "还差 1 项权限" : "还差 2 项权限";
    case "offline": return "正在上线…";
    case "ready": return now.controlling ? "正在被控制" : "可以被控制";
    default: return "";
  }
}

/** Shares off resets any pending first-code approval; sharing on without a controller shows its first code once. */
export function syncSharingApproval(ctx: SharingContext, local: ServiceSettings): void {
  if (!local.sharing || local.screenLocked) ctx.flow.approvedUntil = 0;
  if (ctx.showing() && (!canIssueCode(local) || (!local.publishing && !hasLiveCode(local)))) ctx.showing.set(false);
  if (!ctx.flow.approvedUntil || !canIssueCode(local)) return;
  const approved = Date.now() < ctx.flow.approvedUntil;
  ctx.flow.approvedUntil = 0;
  if (approved) void showFirstSharingCode(ctx);
}

export function turnSharing(ctx: SharingContext, on: boolean): void {
  void ctx.service.run(on ? "enable" : "disable", async () => {
    ctx.error.set("");
    ctx.showing.set(false);
    ctx.flow.approvedUntil = 0;
    try {
      if (on) {
        const approved = await whileVerifying(ctx, openuuBridge.authorizeOwner("允许其他设备控制这台 Mac"));
        if (approved !== true) {
          ctx.error.set("没有通过本机身份验证，共享还没打开");
          return;
        }
      }
      if (ctx.flow.disposed) return;
      const next = await openuuBridge.setServiceSharing(on);
      if (ctx.flow.disposed) return;
      if (next.sharing !== on) ctx.error.set("共享状态没有变，请再试一次");
      else if (on) ctx.flow.approvedUntil = Date.now() + APPROVAL_MS;
      ctx.service.apply(next);
    } catch (cause) {
      ctx.error.set(serviceError(cause, "没能更改共享，请再试一次"));
      try {
        ctx.service.apply(await openuuBridge.serviceSettings());
      } catch {
        ctx.error.set("无法确认共享状态，请重新打开 OpenUU");
      }
    }
  });
}

async function showFirstSharingCode(ctx: SharingContext): Promise<void> {
  try {
    const devices = JSON.parse(await openuuBridge.listTrustedDevices()) as TrustedDevice[];
    if (!ctx.flow.disposed && Array.isArray(devices) && devices.every((device) => device.revoked)) showSharingCode(ctx, true);
  } catch {
    // Unknown is not "none": leave it to the button.
  }
}

export function showSharingCode(ctx: SharingContext, approved = false): void {
  const now = ctx.service.settings();
  if (!canIssueCode(now) || now.publishing) return;
  void ctx.service.run("code", async () => {
    ctx.error.set("");
    try {
      if (!approved && await whileVerifying(ctx, openuuBridge.authorizeOwner("显示这台 Mac 的授权码")) !== true) {
        ctx.error.set("没有通过本机身份验证");
        return;
      }
      if (ctx.flow.disposed) return;
      const next = await openuuBridge.newPairingCode();
      if (ctx.flow.disposed) return;
      ctx.showing.set(true);
      ctx.service.apply(next);
      if (!next.publishing && !hasLiveCode(next)) ctx.error.set("没能生成授权码，请再试一次");
    } catch (cause) {
      ctx.error.set(serviceError(cause, "没能生成授权码，请再试一次"));
    }
  });
}

export function openSharingPrivacy(ctx: SharingContext, screenCapture: boolean): void {
  if (ctx.service.pending() || !ctx.service.settings().sharing) return;
  ctx.error.set("");
  ctx.triedPrivacy.set(true);
  try {
    if (openuuBridge.openPrivacyPane(screenCapture)) return ctx.opening.set(screenCapture ? "screenRecording" : "accessibility");
  } catch {
    // Fall through to the manual instruction.
  }
  ctx.error.set(`没能打开系统设置。请自己打开「系统设置 › 隐私与安全性 › ${screenCapture ? "屏幕录制" : "辅助功能"}」，添加 OpenUU`);
}

export function revealSharingApp(ctx: SharingContext): void {
  ctx.error.set("");
  try {
    if (openuuBridge.revealHostApp()) return;
  } catch {
    // Same instruction either way.
  }
  ctx.error.set("请在访达的「应用程序」里找到 OpenUU，拖进权限列表");
}
