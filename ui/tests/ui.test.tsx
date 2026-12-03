import { expect, open, test } from "nsh/test";

test("mobile HUD renders virtual mouse buttons, drag lock, edge scroll wheel, and window drawer", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
    },
  });

  await app.host.send("windows", [
    {
      window_id: 101,
      pid: 500,
      app_name: "Safari",
      title: "设计文档",
      is_on_virtual_display: true,
    },
  ]);

  expect(app.shows("Mac Studio")).toBe(true);
  expect(app.shows("窗口")).toBe(true);
  expect(app.shows("断开")).toBe(true);
  expect(app.shows("左键")).toBe(true);
  expect(app.shows("右键")).toBe(true);
  expect(app.shows("拖拽")).toBe(true);
  expect(app.shows("触控板")).toBe(true);
  expect(app.shows("滚轮")).toBe(true);
  expect(app.shows("换侧")).toBe(true);
  expect(app.shows("键盘")).toBe(true);

  await app.press("拖拽");
  await app.waitFor("拖拽锁定");

  await app.press("触控板");
  await app.waitFor("直点");

  await app.press("窗口");
  await app.waitFor("切回 Mac 物理屏");
  expect(app.shows("Safari")).toBe(true);
});

test("mac viewer renders display switcher and shortcut passthrough without mobile bar", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
    },
  });

  expect(app.shows("快捷键直达")).toBe(true);
  expect(app.shows("主显示器")).toBe(true);
  expect(app.shows("拖拽")).toBe(false);
});

test("devices, pairing wallet, and host panel show clean end-user Chinese copy", async () => {
  const app = await open("../App.tsx");
  expect(app.shows("我的 Mac 设备")).toBe(true);

  await app.press("配对新 Mac");
  await app.waitFor("生成恢复密钥");
  await app.press("生成恢复密钥");
  await app.waitFor("text:/^rsdesk-rk1:/");

  await app.press("返回");
  await app.press("本机共享设置");
  await app.waitFor("已授权设备");

  const allText = app.texts().join("\n");
  for (const forbidden of ["fallback", "WebRTC", "QuickJS", "CGVirtualDisplay", "ICE"]) {
    expect(allText.includes(forbidden)).toBe(false);
  }
});

test("derives tablet formFactor for ipad_os, avoids fake 12ms latency, and passes font_delta 0", async () => {
  const sentControls: unknown[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ipad_os",
        widthPt: 1024,
        heightPt: 1366,
        scale: 2,
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "rsdesk.attachSession": () => ({ ok: true }),
        "rsdesk.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "rsdesk.disconnectSession": () => ({ ok: true }),
        "rsdesk.focusIme": () => ({ focused: true }),
      },
    },
  });

  // Must start at 0 ms (not fake 12 ms) until real stats arrive.
  expect(app.shows("直连 12 ms · 60 fps")).toBe(false);
  expect(app.shows("直连 0 ms · 0 fps")).toBe(true);
  expect(app.shows("拖拽")).toBe(true);
  expect(app.shows("剪贴板")).toBe(true);
  expect(app.shows("静音")).toBe(true);

  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 202, pid: 700, app_name: "Xcode", title: "Project", is_on_virtual_display: false },
    ],
  });

  await app.press("窗口");
  await app.waitFor("Xcode");
  await app.press("Xcode");

  expect(
    sentControls.some(
      (c: any) => c && c.type === "switch_window" && c.window_id === 202 && c.font_delta === 0,
    ),
  ).toBe(true);
});

test("embedded ios flow pairs and connects via rsdesk.* host handlers with honest errors", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ios",
        widthPt: 393,
        heightPt: 852,
        scale: 3,
      },
      handlers: {
        "rsdesk.pair": (data: any) => {
          if (data?.code === "000000") {
            throw new Error("配对码无效或已过期");
          }
          return {
            hostId: "mac-home",
            hostName: "家里 Mac",
            hostPubkeyB64: "AAAA",
            fingerprint: "FP-HOME-1234",
            signalUrl: "wss://signal.example.com/ws",
          };
        },
        "rsdesk.attachSession": () => ({ ok: true }),
        "rsdesk.sendControl": () => ({ ok: true }),
        "rsdesk.disconnectSession": () => ({ ok: true }),
      },
    },
  });

  // Mobile device screen hides desktop-only Host Share Settings button.
  expect(app.shows("本机共享设置")).toBe(false);
  expect(app.shows("配对新 Mac")).toBe(true);

  await app.press("配对新 Mac");
  await app.waitFor("确认配对");

  await app.type("例如 482910", "000000");
  await app.press("确认配对");
  await app.waitFor("配对码无效或已过期");
});
