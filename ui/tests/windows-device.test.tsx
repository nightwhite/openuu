import { expect, open, test } from "nsh/test";

test("controller-only Windows devices remain computers and cannot be connected to", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "desktop", initialScreen: "devices" },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "owner-1",
            ownerShortId: "OWNER",
            ownerPubkeyB64: "AAAA",
            displayName: "本机 Mac",
            deviceId: "mac-1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 2,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [{
              deviceId: "windows-1",
              displayName: "Windows 工作站",
              platform: "windows",
              canBeControlled: false,
              canControl: true,
              sharingEnabled: true,
              certVersion: 2,
              deviceCertJson: "{}",
              online: true,
              lastSeenAt: 1,
              isCurrentDevice: false,
            }],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("Windows 工作站");
  await app.press("Windows 工作站");
  await app.waitFor("设备类型：Windows 电脑");
  expect(app.shows("该电脑未启用被控功能。")).toBe(true);
});

test("Windows window sessions do not offer Mac display controls", async () => {
  const sent: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "phone", initialScreen: "control", hostPlatform: "windows" },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
        "openuu.disconnectSession": () => ({ ok: true }),
      },
    },
  });
  await app.press("窗口");
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [{
      window_id: 42,
      pid: 1234,
      app_name: "Editor",
      title: "Document",
      is_on_virtual_display: false,
    }],
  });
  await app.waitFor("Editor");
  expect(app.shows("切回 Mac 物理屏")).toBe(false);
  expect(app.shows("字号 +")).toBe(false);
  expect(app.shows("字号 -")).toBe(false);
  await app.press("Editor");
  const switchCall = sent.find((message) => message?.type === "switch_window");
  expect(switchCall?.window_id).toBe(42);
  expect(switchCall?.font_delta).toBe(0);
});

test("a failed window listing shows the host reason instead of an empty list", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "phone", initialScreen: "control", hostPlatform: "windows" },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": () => ({ ok: true }),
        "openuu.disconnectSession": () => ({ ok: true }),
      },
    },
  });
  await app.press("窗口");
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [],
    error: "无法获取窗口列表",
  });
  await app.waitFor("无法获取窗口列表");
  expect(app.shows("当前没有可切换的应用窗口")).toBe(false);

  // A later successful listing clears the failure.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [{
      window_id: 42,
      pid: 1234,
      app_name: "Editor",
      title: "Document",
      is_on_virtual_display: false,
    }],
  });
  await app.waitFor("Editor");
  expect(app.shows("无法获取窗口列表")).toBe(false);
});

test("only a Mac is offered the picture choice it can follow", async () => {
  for (const [hostPlatform, offered] of [["mac_os", true], ["windows", false]] as const) {
    const app = await open("../App.tsx", {
      width: 860, height: 620,
      host: { params: { formFactor: "desktop", initialScreen: "control", hostPlatform } },
    });
    await app.waitFor("role:button[断开]");
    expect(app.shows("role:button[画面]")).toBe(offered);
  }
});
