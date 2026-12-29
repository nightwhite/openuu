import { effect, signal } from "nsh";
import { connectAccountMac } from "../components/DeviceDetailPanel";
import { accountState, devices, directorySnapshotReady, ensureAccountInitialized } from "./accountStore";
import { type RemoteApplicationTarget } from "./bridge";
import { appLaunchStatuses, drawerOpen, launchRemoteApp, sessionStats, windowsLocked } from "./sessionStore";

export const remoteApplicationNotice = signal("");

/** Starts a bundle's saved target only after the current account directory is verified. */
export function startRemoteApplication(target: RemoteApplicationTarget): void {
  ensureAccountInitialized();
  let connecting = false;
  let launched = false;
  /** The failure that brought up the list: once, so that it can be closed. */
  let shown: unknown;
  effect(() => {
    const account = accountState();
    const ready = directorySnapshotReady();
    const available = devices();
    const stats = sessionStats();
    const launchStatus = appLaunchStatuses().find((status) => status.appId === target.appId);
    if (!connecting) {
      if (!account || !ready) return;
      const device = available.find((item) => item.deviceId === target.hostId);
      if (!device) {
        remoteApplicationNotice.set("找不到此远程应用所属的电脑，请确认设备仍在当前账户中");
        return;
      }
      if (!device.online || !device.canBeControlled || !device.sharingEnabled) {
        remoteApplicationNotice.set("远程电脑当前离线或未开启共享");
        return;
      }
      connecting = true;
      remoteApplicationNotice.set("");
      connectAccountMac(device);
      return;
    }
    if (!launched && stats.phase === "connected" && !windowsLocked()) {
      launched = true;
      launchRemoteApp(target.appId, target.appName);
      return;
    }
    if (launched && launchStatus?.phase === "error") {
      remoteApplicationNotice.set(launchStatus.message ?? "无法打开远程应用");
      if (shown !== launchStatus) drawerOpen.set(true);
      shown = launchStatus;
    } else if (launched) {
      remoteApplicationNotice.set("");
    }
  });
}
