import { expect, open, test } from "nsh/test";

const device = {
  deviceId: "windows-1",
  displayName: "Windows 工作站",
  platform: "windows",
  canBeControlled: true,
  canControl: true,
  sharingEnabled: true,
  hostPubkeyB64: "host-key",
  certVersion: 1,
  deviceCertJson: "host-certificate",
  online: true,
  lastSeenAt: 1,
  isCurrentDevice: false,
};
const state = {
  ownerId: "owner-1",
  ownerShortId: "OWNER",
  ownerPubkeyB64: "owner-key",
  displayName: "Mac",
  deviceId: "mac-1",
  signalUrl: "wss://openuu.example.com/ws",
  certVersion: 1,
  deviceCertJson: "controller-certificate",
  sharingEnabled: false,
  canBeControlled: false,
  maxRevocationSeq: 0,
  cachedDevices: [device],
  revokedDeviceIds: [],
};
const target = { hostId: "windows-1", appId: "app.editor", appName: "Editor" };

test("a remote-app bundle waits for a verified directory snapshot before connecting", async () => {
  const attached: any[] = [];
  const controls: any[] = [];
  const app = await open("../App.tsx", {
    modules: { "openuu/native": { "RemoteApplication.currentTarget": JSON.stringify(target) } },
    host: {
      params: { formFactor: "desktop", initialScreen: "devices" },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: true, state }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": () => ({ hostPubkeyB64: "verified-host-key" }),
        "openuu.attachSession": (data: unknown) => { attached.push(data); return { ok: true }; },
        "openuu.sendControl": (data: unknown) => { controls.push(data); return { ok: true }; },
      },
    },
  });

  await app.waitFor("Windows 工作站");
  await app.host.send("accountEvent", { type: "connection_state", state: "connected" });
  await app.wait(30);
  expect(attached.length).toBe(0);
  await app.host.send("accountEvent", { type: "snapshot", devices: [device], maxRevocationSeq: 4 });
  await app.waitFor("窗口");
  await app.wait(30);
  expect(attached.length).toBe(1);
  expect(attached[0].hostId).toBe("windows-1");
  expect(attached[0].hostPubkeyB64).toBe("verified-host-key");
  expect(app.shows("主显示器")).toBe(false);
  expect(controls.some((message) => message?.type === "launch_app")).toBe(false);

  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.wait(30);
  const launch = controls.find((message) => message?.type === "launch_app");
  expect(launch.app_id).toBe("app.editor");
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: launch.request_id,
    app_id: "app.editor",
    error: "应用不存在",
  });
  await app.waitFor("启动失败：应用不存在");
  // The failure brought up the list once. Closed, it stays closed while the session goes on reporting.
  await app.waitFor("打开应用");
  await app.press("关闭");
  await app.wait(600);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 9 });
  await app.wait(600);
  expect(app.shows("打开应用")).toBe(false);
});

test("a Windows app can open as a separate Mac application", async () => {
  const opened: unknown[][] = [];
  const controls: any[] = [];
  const app = await open("../App.tsx", {
    modules: {
      "openuu/native": {
        "RemoteApplication.currentTarget": null,
        "RemoteApplication.supported": true,
        "RemoteApplication.open": async (...args: unknown[]) => { opened.push(args); return true; },
      },
    },
    host: {
      params: { formFactor: "desktop", initialScreen: "control", hostPlatform: "windows", hostId: "windows-1" },
      handlers: {
        "openuu.sendControl": (data: unknown) => { controls.push(data); return { ok: true }; },
      },
    },
  });
  await app.press("窗口");
  await app.waitFor("打开应用");
  await app.wait(30);
  const request = controls.find((message) => message?.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list", request_id: request.request_id,
    apps: [{ app_id: "app.editor", name: "Editor", running: false }], done: true,
  });
  await app.waitFor("在 Mac 单独打开");
  await app.press("在 Mac 单独打开");
  await app.wait(30);
  expect(opened.length).toBe(1);
  expect(opened[0]).toEqual(["windows-1", "app.editor", "Editor"]);
  expect(controls.some((message) => message?.type === "launch_app")).toBe(false);
});

test("independent application errors remain visible in the catalog", async () => {
  const controls: any[] = [];
  const app = await open("../App.tsx", {
    modules: {
      "openuu/native": {
        "RemoteApplication.currentTarget": null,
        "RemoteApplication.supported": true,
        "RemoteApplication.open": async () => { throw new Error("无法签名应用"); },
      },
    },
    host: {
      params: { formFactor: "desktop", initialScreen: "control", hostPlatform: "windows" },
      handlers: {
        "openuu.sendControl": (data: unknown) => { controls.push(data); return { ok: true }; },
      },
    },
  });
  await app.press("窗口");
  await app.waitFor("打开应用");
  await app.wait(30);
  const request = controls.find((message) => message?.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list", request_id: request.request_id,
    apps: [{ app_id: "app.editor", name: "Editor", running: false }], done: true,
  });
  await app.waitFor("在 Mac 单独打开");
  await app.press("在 Mac 单独打开");
  await app.waitFor("无法签名应用");
});

test("a removed remote-app host is never connected from cached state", async () => {
  const attached: any[] = [];
  const app = await open("../App.tsx", {
    modules: { "openuu/native": { "RemoteApplication.currentTarget": JSON.stringify(target) } },
    host: {
      params: { formFactor: "desktop", initialScreen: "devices" },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: true, state }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.attachSession": (data: unknown) => { attached.push(data); return { ok: true }; },
      },
    },
  });
  await app.waitFor("Windows 工作站");
  await app.host.send("accountEvent", { type: "snapshot", devices: [], maxRevocationSeq: 5 });
  await app.waitFor("找不到此远程应用所属的电脑，请确认设备仍在当前账户中");
  expect(attached.length).toBe(0);
});
