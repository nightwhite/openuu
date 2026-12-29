import { expect, open, test } from "nsh/test";

test("app catalog batches aggregate, launch resolves by pid, and drawer closes only after window is confirmed on virtual display", async () => {
  const sentControls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  await app.press("窗口");
  await app.waitFor("打开应用");
  const requestAppsCall = sentControls.find((c) => c && c.type === "request_apps");
  expect(Boolean(requestAppsCall)).toBe(true);

  // Empty intermediate batch with malformed entries must not crash or add rows.
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: requestAppsCall.request_id,
    apps: [
      { app_id: "", name: "Bad" },
      { name: "NoId" },
      42,
      null,
    ],
    done: false,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(app.shows("Bad")).toBe(false);
  expect(app.shows("NoId")).toBe(false);

  // First real batch, still not done.
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: requestAppsCall.request_id,
    apps: [{ app_id: "com.apple.Safari", name: "Safari", running: true }],
    done: false,
  });
  await app.waitFor("Safari");
  expect(app.shows("运行中")).toBe(true);

  // A stale batch from a superseded request id must be ignored.
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: Number(requestAppsCall.request_id) + 99,
    apps: [{ app_id: "com.evil.Ghost", name: "幽灵应用", running: false }],
    done: true,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(app.shows("幽灵应用")).toBe(false);
  // Not done yet: still in loading state.
  expect(app.shows("正在获取应用列表…")).toBe(true);

  // Final batch completes the catalog.
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: requestAppsCall.request_id,
    apps: [
      { app_id: "com.microsoft.Word", name: "Microsoft Word", running: false },
      { app_id: "com.apple.finder", name: "访达", running: true },
    ],
    done: true,
  });
  await app.waitFor("Microsoft Word");
  expect(app.shows("正在获取应用列表…")).toBe(false);

  // Case-insensitive search filters the list.
  await app.type("搜索应用", "word");
  await new Promise((r) => setTimeout(r, 30));
  expect(app.shows("Safari")).toBe(false);
  expect(app.shows("访达")).toBe(false);
  expect(app.shows("Microsoft Word")).toBe(true);

  // Tap to launch.
  await app.press("Microsoft Word");
  await app.waitFor("正在启动…");
  const launchCall = sentControls.find((c) => c && c.type === "launch_app");
  expect(Boolean(launchCall)).toBe(true);
  expect(launchCall.app_id).toBe("com.microsoft.Word");

  // A reply for a foreign request id is ignored.
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: Number(launchCall.request_id) + 99,
    app_id: "com.microsoft.Word",
    pid: 999,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(sentControls.some((c) => c && c.type === "switch_window")).toBe(false);

  // Correct reply carries the pid; window polling starts.
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: launchCall.request_id,
    app_id: "com.microsoft.Word",
    pid: 4242,
  });
  await app.waitFor("正在打开窗口…");
  expect(sentControls.some((c) => c && c.type === "request_windows")).toBe(true);

  // The new window appears but is NOT yet on the virtual display: switch_window
  // must be sent, yet the drawer must stay open because there is no explicit
  // success receipt for switch_window — only the next window_list confirms it.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      {
        window_id: 909,
        pid: 4242,
        app_name: "Microsoft Word",
        title: "文档1",
        is_on_virtual_display: false,
      },
    ],
  });
  await new Promise((r) => setTimeout(r, 700));
  const switchCalls = sentControls.filter(
    (c) => c && c.type === "switch_window" && c.window_id === 909,
  );
  expect(switchCalls.length >= 1).toBe(true);
  expect(switchCalls[0].font_delta).toBe(2);
  expect(app.shows("打开应用")).toBe(true);

  // Confirmation arrives: the window is now on the virtual display.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      {
        window_id: 909,
        pid: 4242,
        app_name: "Microsoft Word",
        title: "文档1",
        is_on_virtual_display: true,
      },
    ],
  });
  await new Promise((r) => setTimeout(r, 700));
  expect(app.shows("打开应用")).toBe(false);
  // switch_window must not be sent repeatedly after success.
  const switchCallsAfter = sentControls.filter(
    (c) => c && c.type === "switch_window" && c.window_id === 909,
  );
  expect(switchCallsAfter.length).toBe(1);
});

test("a launched app with several windows requires an explicit window choice", async () => {
  const sent: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "phone", initialScreen: "control" },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
      },
    },
  });

  await app.press("窗口");
  await app.waitFor("打开应用");
  const request = sent.find((message) => message?.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: request.request_id,
    apps: [{ app_id: "app.writer", name: "Writer", running: true }],
    done: true,
  });
  await app.waitFor("Writer");
  await app.press("Writer");
  const launch = sent.find((message) => message?.type === "launch_app");
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: launch.request_id,
    app_id: "app.writer",
    pid: 404,
  });
  const windows = [
    { window_id: 11, pid: 404, app_name: "Writer", title: "文稿 A", is_on_virtual_display: false },
    { window_id: 12, pid: 404, app_name: "Writer", title: "文稿 B", is_on_virtual_display: false },
  ];
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [null, { window_id: -1, pid: 404 }, ...windows],
  });
  await app.waitFor("该应用有多个窗口，请在上方选择要打开的窗口");
  expect(sent.some((message) => message?.type === "switch_window")).toBe(false);

  await app.press("文稿 B");
  await app.waitFor("正在打开…");
  expect(sent.filter((message) => message?.type === "switch_window").map((message) => message.window_id)).toEqual([12]);
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [windows[0], { ...windows[1], is_on_virtual_display: true }],
  });
  await app.wait(500);
  expect(app.shows("打开应用")).toBe(false);
});

test("launch error surfaces user-readable message and ignores unrelated device replies", async () => {
  const sentControls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  await app.press("窗口");
  await app.waitFor("打开应用");
  const requestAppsCall = sentControls.find((c) => c && c.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: requestAppsCall.request_id,
    apps: [{ app_id: "com.broken.App", name: "Broken App", running: false }],
    done: true,
  });
  await app.waitFor("Broken App");

  // A launch result for an app that was never launched is ignored entirely.
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: 777,
    app_id: "com.broken.App",
    error: "不应出现",
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(app.shows("不应出现")).toBe(false);

  await app.press("Broken App");
  await app.waitFor("正在启动…");
  const launchCall = sentControls.find(
    (c) => c && c.type === "launch_app" && c.app_id === "com.broken.App",
  );
  expect(Boolean(launchCall)).toBe(true);

  // Host reports failure for the correct request id: honest error, drawer stays open.
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: launchCall.request_id,
    app_id: "com.broken.App",
    error: "应用已损坏",
  });
  await app.waitFor("启动失败：应用已损坏");
  expect(app.shows("打开应用")).toBe(true);

  // After the error the flow is finished: late window_list updates must not
  // resurrect a switch, and tapping again issues a fresh launch request.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      {
        window_id: 555,
        pid: 31337,
        app_name: "Other Window",
        title: "",
        is_on_virtual_display: false,
      },
    ],
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(sentControls.some((c) => c && c.type === "switch_window")).toBe(false);

  const launchesBefore = sentControls.filter((c) => c && c.type === "launch_app").length;
  await app.press("Broken App");
  await new Promise((r) => setTimeout(r, 30));
  const launchesAfter = sentControls.filter((c) => c && c.type === "launch_app").length;
  expect(launchesAfter).toBe(launchesBefore + 1);

  // Settle the retried flow so no timer outlives the test.
  const retryCall = sentControls
    .filter((c) => c && c.type === "launch_app")
    .at(-1);
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: retryCall.request_id,
    app_id: "com.broken.App",
    error: "应用已损坏",
  });
  await app.waitFor("启动失败：应用已损坏");
});

test("manual window switch closes the drawer only after a confirming window_list", async () => {
  const sentControls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  await app.host.send("windows", [
    {
      window_id: 101,
      pid: 500,
      app_name: "Safari",
      title: "设计文档",
      is_on_virtual_display: false,
    },
  ]);
  await app.press("窗口");
  await app.waitFor("整个桌面");

  // Tapping a window sends switch_window but must NOT close the drawer:
  // switch_window has no receipt, only a later window_list confirms.
  await app.press("Safari");
  await app.waitFor("正在打开…");
  expect(sentControls.some((c) => c && c.type === "switch_window" && c.window_id === 101)).toBe(true);
  expect(app.shows("打开应用")).toBe(true);

  // A list without confirmation (same content) keeps the drawer open and
  // must not trigger a duplicate switch.
  await app.host.send("windows", [
    {
      window_id: 101,
      pid: 500,
      app_name: "Safari",
      title: "设计文档",
      is_on_virtual_display: false,
    },
  ]);
  await new Promise((r) => setTimeout(r, 700));
  expect(app.shows("打开应用")).toBe(true);
  expect(sentControls.filter((c) => c && c.type === "switch_window").length).toBe(1);

  // The confirming list arrives: drawer closes, still exactly one switch.
  await app.host.send("windows", [
    {
      window_id: 101,
      pid: 500,
      app_name: "Safari",
      title: "设计文档",
      is_on_virtual_display: true,
    },
  ]);
  await new Promise((r) => setTimeout(r, 700));
  expect(app.shows("打开应用")).toBe(false);
  expect(sentControls.filter((c) => c && c.type === "switch_window").length).toBe(1);
});

test("launch uses only window lists newer than the receipt and keeps only the newest launch", async () => {
  const sentControls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  await app.press("窗口");
  await app.waitFor("打开应用");
  const requestAppsCall = sentControls.find((c) => c && c.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: requestAppsCall.request_id,
    apps: [
      { app_id: "app.a", name: "AppA", running: false },
      { app_id: "app.b", name: "AppB", running: false },
    ],
    done: true,
  });
  await app.waitFor("AppA");

  await app.press("AppA");
  await app.waitFor("正在启动…");
  const launchA = sentControls.filter((c) => c && c.type === "launch_app").at(-1);

  // Launching AppB supersedes AppA's flow: only the newest launch survives.
  await app.press("AppB");
  await new Promise((r) => setTimeout(r, 30));
  const launchB = sentControls.filter((c) => c && c.type === "launch_app").at(-1);
  expect(Number(launchB.request_id)).toBeGreaterThan(Number(launchA.request_id));

  // AppA's correct-request-id reply arrives after its flow was superseded:
  // it must be ignored entirely.
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: launchA.request_id,
    app_id: "app.a",
    pid: 111,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(sentControls.some((c) => c && c.type === "switch_window")).toBe(false);

  // A window_list that predates AppB's launch receipt is stale cache and
  // must never be used to pick or confirm the window.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 990, pid: 808, app_name: "AppB", title: "", is_on_virtual_display: true },
    ],
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(sentControls.some((c) => c && c.type === "switch_window")).toBe(false);

  // AppB's receipt arrives; the pre-receipt list still must not select.
  await app.host.send("remoteControl", {
    type: "app_launch_result",
    request_id: launchB.request_id,
    app_id: "app.b",
    pid: 808,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(sentControls.some((c) => c && c.type === "switch_window")).toBe(false);
  expect(app.shows("正在打开窗口…")).toBe(true);

  // First post-receipt list: switch is sent once, drawer stays open.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 990, pid: 808, app_name: "AppB", title: "", is_on_virtual_display: false },
    ],
  });
  await new Promise((r) => setTimeout(r, 700));
  const switchCalls = sentControls.filter(
    (c) => c && c.type === "switch_window" && c.window_id === 990,
  );
  expect(switchCalls.length).toBe(1);
  expect(switchCalls[0].font_delta).toBe(2);
  expect(app.shows("打开应用")).toBe(true);

  // Repeating the same (unconfirmed) list must not resend the switch.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 990, pid: 808, app_name: "AppB", title: "", is_on_virtual_display: false },
    ],
  });
  await new Promise((r) => setTimeout(r, 700));
  expect(sentControls.filter((c) => c && c.type === "switch_window").length).toBe(1);
  expect(app.shows("打开应用")).toBe(true);

  // A different window of the same process cannot confirm the selected one.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 991, pid: 808, app_name: "AppB", title: "Other", is_on_virtual_display: true },
      { window_id: 990, pid: 808, app_name: "AppB", title: "", is_on_virtual_display: false },
    ],
  });
  await app.wait(30);
  expect(app.shows("打开应用")).toBe(true);

  // Confirmation: the window is on the virtual display in a later list.
  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 990, pid: 808, app_name: "AppB", title: "", is_on_virtual_display: true },
    ],
  });
  await new Promise((r) => setTimeout(r, 700));
  expect(app.shows("打开应用")).toBe(false);
  expect(sentControls.filter((c) => c && c.type === "switch_window").length).toBe(1);
});

test("choosing another window or physical display cancels a pending app launch", async () => {
  const sent: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "phone", initialScreen: "control" },
      handlers: {
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
        "openuu.attachSession": () => ({ ok: true }),
      },
    },
  });
  await app.host.send("windows", [
    { window_id: 101, pid: 501, app_name: "手动窗口", title: "", is_on_virtual_display: false },
  ]);
  await app.press("窗口");
  await app.waitFor("正在获取应用列表…");
  const request = sent.find((item) => item.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list", request_id: request.request_id,
    apps: [{ app_id: "app.late", name: "待启动应用", running: false }], done: true,
  });
  await app.waitFor("待启动应用");
  await app.press("待启动应用");
  const first = sent.find((item) => item.type === "launch_app");
  await app.press("手动窗口");
  await app.host.send("remoteControl", { type: "app_launch_result", request_id: first.request_id, app_id: "app.late", pid: 777 });
  await app.host.send("remoteControl", {
    type: "window_list", windows: [
      { window_id: 101, pid: 501, app_name: "手动窗口", title: "", is_on_virtual_display: true },
      { window_id: 102, pid: 777, app_name: "待启动应用", title: "", is_on_virtual_display: false },
    ],
  });
  await app.wait(30);
  expect(sent.filter((item) => item.type === "switch_window").length).toBe(1);
  expect(sent.find((item) => item.type === "switch_window").window_id).toBe(101);

  await app.press("窗口");
  await app.waitFor("待启动应用");
  await app.press("待启动应用 >> nth=1");
  const launches = sent.filter((item) => item.type === "launch_app");
  await app.press("整个桌面");
  await app.host.send("remoteControl", { type: "app_launch_result", request_id: launches[1].request_id, app_id: "app.late", pid: 777 });
  await app.host.send("remoteControl", {
    type: "window_list", windows: [
      { window_id: 102, pid: 777, app_name: "待启动应用", title: "", is_on_virtual_display: false },
    ],
  });
  await app.wait(30);
  expect(sent.filter((item) => item.type === "switch_window").length).toBe(1);
});

test("sessionStatus failure ends in-flight app list and launch work with visible errors", async () => {
  const sentControls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  // App list request gets no reply, then the session fails: loading must end
  // in an honest error instead of spinning forever.
  await app.press("窗口");
  await app.waitFor("正在获取应用列表…");
  await app.host.send("sessionStatus", {
    phase: "failed",
    path: "direct",
    rttMs: 0,
    fps: 0,
    bitrateKbps: 0,
    reason: "信令断开",
  });
  await app.waitFor("连接已断开，请重新连接后刷新应用列表");
  expect(app.shows("正在获取应用列表…")).toBe(false);

  // Retry the list, launch an app, then fail the session again: the launch
  // flow must end with an error and late window lists must not switch.
  await app.press("label:刷新应用列表");
  await app.waitFor("正在获取应用列表…");
  const requestAppsCall = sentControls.filter((c) => c && c.type === "request_apps").at(-1);
  await app.host.send("remoteControl", {
    type: "app_list",
    request_id: requestAppsCall.request_id,
    apps: [{ app_id: "app.solo", name: "Solo App", running: false }],
    done: true,
  });
  await app.waitFor("Solo App");
  await app.press("Solo App");
  await app.waitFor("正在启动…");
  await app.host.send("sessionStatus", {
    phase: "failed",
    path: "direct",
    rttMs: 0,
    fps: 0,
    bitrateKbps: 0,
    reason: "信令断开",
  });
  await app.waitFor("连接已断开，无法确认应用是否启动");

  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 700, pid: 4321, app_name: "Solo App", title: "", is_on_virtual_display: true },
    ],
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(sentControls.some((c) => c && c.type === "switch_window")).toBe(false);
  expect(app.shows("正在启动…")).toBe(false);
});


test("a phone keeps the mouse buttons and keys out of the way until they are asked for", async () => {
  const controls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "phone", initialScreen: "control", hostName: "Mac Studio" },
      handlers: { "openuu.sendControl": (data: unknown) => { controls.push(data); return { ok: true }; } },
    },
  });
  for (const label of ["断开", "窗口", "键盘", "更多"]) expect(app.shows(`role:button[${label}]`)).toBe(true);
  expect(app.shows("Mac Studio")).toBe(true);
  expect(app.shows("可以操作")).toBe(true);
  expect(app.shows("role:button[左键]")).toBe(false);

  await app.press("role:button[更多]");
  await app.press("label:显示鼠标按钮和快捷键");
  await app.waitFor("role:button[左键]");
  await app.press("role:button[右键]");
  await app.press("role:button[按住左键]");
  await app.press("role:button[松开左键]");
  expect(controls.filter((c) => c.type === "mouse_button").map((c) => `${c.button} ${c.action}`))
    .toEqual(["right down", "right up", "left down", "left up"]);
  // A click lets go of the button, so the bar must not go on saying it is held.
  await app.press("role:button[按住左键]");
  await app.press("role:button[左键]");
  expect(app.shows("role:button[按住左键]")).toBe(true);

  await app.press("role:button[关闭窗口]");
  const keys = controls.filter((c) => c.type === "key_event");
  expect(keys.length).toBeGreaterThan(0);
  expect(keys.every((key) => key.key_code === 0x0d)).toBe(true);
});

test("desktop viewer exposes the remote application catalog", async () => {
  const sent: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "desktop", initialScreen: "control" },
      handlers: { "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; } },
    },
  });
  await app.press("窗口");
  await app.waitFor("正在获取应用列表…");
  const request = sent.find((item) => item.type === "request_apps");
  await app.host.send("remoteControl", {
    type: "app_list", request_id: request.request_id,
    apps: [{ app_id: "test.finder", name: "Finder", running: true }], done: true,
  });
  await app.waitFor("Finder");
  await app.press("Finder");
  const launch = sent.find((item) => item.type === "launch_app");
  expect(launch.app_id).toBe("test.finder");
});

test("a Mac shows the whole desktop, one window of it, and says where shortcuts go", async () => {
  const controls: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { formFactor: "desktop", initialScreen: "control", hostName: "Mac Studio" },
      handlers: { "openuu.sendControl": (data: unknown) => { controls.push(data); return { ok: true }; } },
    },
  });
  await app.press("快捷键发给对方");
  await app.waitFor("快捷键留在本机");
  expect(app.shows("role:button[键盘]")).toBe(false);

  const editor = { window_id: 7, pid: 70, app_name: "编辑器", title: "文稿", is_on_virtual_display: false };
  await app.host.send("windows", [editor]);
  expect(controls.some((c) => c.type === "switch_window")).toBe(false);
  await app.press("窗口");
  await app.waitFor("编辑器");
  expect(app.accessibility("label:整个桌面")?.selected).toBe(true);
  await app.press("编辑器");
  // Text keeps its size on a screen as large as the Mac's own.
  expect(controls.filter((c) => c.type === "switch_window")).toEqual([{ type: "switch_window", window_id: 7, font_delta: 0 }]);
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }]);
  await app.wait(500);
  expect(app.shows("整个桌面")).toBe(false);

  await app.press("窗口");
  await app.waitFor("编辑器");
  expect(app.accessibility("label:编辑器")?.selected).toBe(true);
  // The row keeps its words as the check moves to it.
  expect(app.texts().includes("文稿")).toBe(true);
  await app.press("整个桌面");
  await app.wait(500);
  expect(controls.some((c) => c.type === "restore_physical_display")).toBe(true);
  expect(app.shows("整个桌面")).toBe(false);
});

test("a small remote-app window keeps every control and the status in reach", async () => {
  const app = await open("../App.tsx", {
    width: 320, height: 240,
    host: { params: { formFactor: "desktop", initialScreen: "control", hostName: "Windows 工作站", hostPlatform: "windows" } },
  });
  for (const label of ["断开", "窗口", "关掉对方声音", "快捷键发给对方"]) {
    const button = app.layout(`role:button[${label}]`)!;
    expect(button.x).toBeGreaterThanOrEqual(0);
    expect(button.x + button.width).toBeLessThanOrEqual(320);
  }
  expect(app.shows("可以操作")).toBe(true);
});

test("devices, pairing wallet, and host panel show clean end-user Chinese copy", async () => {
  const app = await open("../App.tsx", {
    platform: "macos",
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify({ signedIn: false, state: null }),
      "OpenuuAuth.serviceSettings": JSON.stringify({ configured: false, serverUrl: "", sharing: false, online: false, hosts: [] }),
      "HostControl.status": "{}",
      "HostControl.listTrustedDevices": "[]",
    } },
  });
  await app.waitFor("连接服务器");
  await app.press("用旧版账户或 6 位配对码");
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

test("a device list that cannot be read does not pretend the background service stopped, or that nothing is allowed", async () => {
  let deviceReadFails = true;
  const app = await open("../App.tsx", {
    platform: "macos",
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify({ signedIn: false, state: null }),
      "OpenuuAuth.serviceSettings": JSON.stringify({ configured: false, serverUrl: "", sharing: false, online: false, hosts: [] }),
      "HostControl.status": JSON.stringify({ host_id: "h1", host_name: "书房", host_pubkey_b64: "pk", fingerprint: "AA", active_virtual_display: null, screen_recording: true, accessibility: true, screen_locked: false }),
      "HostControl.listTrustedDevices": () => {
        if (deviceReadFails) throw new Error("无法读取本机的授权记录");
        return JSON.stringify([{ device_id: "d1", name: "客厅 iPad", platform: "ipad_os", revoked: false }]);
      },
    } },
  });
  await app.waitFor("连接服务器");
  await app.press("用旧版账户或 6 位配对码");
  await app.press("本机共享设置");
  await app.waitFor("无法读取已授权设备，请重试");
  expect(app.shows("后台服务未启动")).toBe(false);
  expect(app.shows("启动共享服务")).toBe(false);
  expect(app.shows("暂无已授权的控制端设备")).toBe(false);
  expect(app.shows("屏幕录制已开启")).toBe(true);
  expect(app.shows("text:/系统设置 › 隐私与安全性 › 本地网络/")).toBe(true);

  deviceReadFails = false;
  await app.press("刷新状态");
  await app.waitFor("客厅 iPad");
  expect(app.shows("无法读取已授权设备，请重试")).toBe(false);
});

test("iPhone controls a single Mac window with the system keyboard", async () => {
  const keyboard: boolean[] = [];
  const controls: any[] = [];
  const app = await open("../App.tsx", {
    width: 375, height: 667,
    host: {
      params: { platform: "ios", initialScreen: "control", hostPlatform: "mac_os", hostName: "家里的 Mac mini" },
      handlers: {
        "openuu.focusIme": (data: any) => { keyboard.push(data.focused); return { focused: data.focused }; },
        "openuu.sendControl": (data: any) => { controls.push(data); return { ok: true }; },
      },
    },
  });
  await app.press("键盘");
  expect(app.shows("发送")).toBe(false);
  await app.host.send("imeDismissed", { focused: false });
  await app.press("键盘");
  await app.press("键盘");
  expect(keyboard).toEqual([true, true, false]);
  await app.host.send("remoteControl", { type: "window_list", windows: [
    { window_id: 42, pid: 100, app_name: "访达", title: "文稿", is_on_virtual_display: false },
    { window_id: 43, pid: 101, app_name: "终端", title: "shell", is_on_virtual_display: true },
  ] });
  await app.press("窗口");
  await app.waitFor("访达");
  expect(app.shows("并排")).toBe(false);
  await app.press("访达");
  expect(controls.filter(c => c.type === "switch_window")).toEqual([
    { type: "switch_window", window_id: 42, font_delta: 2 },
  ]);
});

test("iPhone keeps the window picker and disconnect reachable on a narrow screen", async () => {
  const app = await open("../App.tsx", {
    width: 375, height: 667,
    host: { params: { platform: "ios", initialScreen: "control", hostName: "家里的 Mac mini 工作站" } },
  });
  await app.host.send("sessionStatus", { phase: "connected", path: "relay", rttMs: 105, fps: 30 });
  for (const width of [375, 320, 393]) {
    await app.setViewport(width, 667);
    for (const label of ["窗口", "断开"]) {
      const button = app.layout(label);
      expect(button).not.toBeNull();
      expect(button!.x + button!.width).toBeLessThanOrEqual(width);
    }
  }
});

test("Android to Mac and iPhone to Windows keep manual text entry", async () => {
  for (const [platform, hostPlatform] of [["android", "mac_os"], ["ios", "windows"]]) {
    const app = await open("../App.tsx", {
      host: {
        params: { platform, hostPlatform, initialScreen: "control" },
        handlers: { "openuu.focusIme": () => ({ focused: true }) },
      },
    });
    await app.press("键盘");
    expect(app.shows("发送")).toBe(true);
  }
});

test("manual text waits in its box while the network is gone", async () => {
  const texts: string[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { platform: "ios", hostPlatform: "windows", initialScreen: "control" },
      handlers: {
        "openuu.focusIme": () => ({ focused: true }),
        "openuu.sendControl": (data: any) => { if (data.type === "text_commit") texts.push(data.text); return { ok: true }; },
      },
    },
  });
  const field = "label:要输入的文字";
  await app.press("键盘");
  await app.type(field, "你好");
  await app.host.send("sessionStatus", { phase: "reconnecting", path: "direct" });
  await app.submit(field);
  expect(app.value(field)).toBe("你好");
  expect(app.enabled("role:button[发送]")).toBe(false);
  expect(texts).toEqual([]);

  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.press("发送");
  expect(texts).toEqual(["你好"]);
  expect(app.value(field)).toBe("");
});

test("long manual text reaches the Mac whole, in pieces it accepts", async () => {
  const sent: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { platform: "android", hostPlatform: "mac_os", initialScreen: "control" },
      handlers: {
        "openuu.focusIme": () => ({ focused: true }),
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
      },
    },
  });
  await app.press("键盘");
  const text = "长文本👋".repeat(100); // 1,300 bytes
  await app.paste("label:要输入的文字", { text });
  await app.press("发送");
  const pieces: string[] = sent.filter((message) => message.type === "text_commit").map((message) => message.text);
  expect(pieces.join("")).toBe(text);
  expect(pieces.length).toBeGreaterThan(1);
  for (const piece of pieces) expect(encodeURIComponent(piece).replace(/%../g, "x").length).toBeLessThanOrEqual(512);
});

test("iPad uses the native keyboard and opens two different windows in one session", async () => {
  const pairs: any[] = [];
  const keyboard: boolean[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: { platform: "ipad_os", initialScreen: "control", hostPlatform: "mac_os" },
      handlers: {
        "openuu.focusIme": (data: any) => { keyboard.push(data.focused); return { focused: data.focused }; },
        "openuu.sendControl": () => ({ ok: true }),
        "openuu.openWindowPair": (data: any) => { pairs.push(data); return { ok: true }; },
      },
    },
  });
  await app.press("键盘");
  expect(app.shows("发送")).toBe(false);
  const windows = [
    { window_id: 1, pid: 801, app_name: "编辑器", title: "文稿", is_on_virtual_display: true },
    { window_id: 2, pid: 802, app_name: "终端", title: "shell", is_on_virtual_display: false },
  ];
  await app.host.send("remoteControl", { type: "window_list", windows });
  await app.press("窗口");
  // One press: the chosen window opens next to the one on screen.
  await app.press("label:并排打开 终端");
  await app.wait(500);
  expect(keyboard).toEqual([true, false]);
  expect(pairs.length).toBe(1);
  expect(pairs[0].windows.map((w: any) => w.window_id)).toEqual([1, 2]);
  expect(app.shows("打开应用")).toBe(false);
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
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  // A connected channel without measured telemetry must not invent metrics.
  expect(app.shows("text:/ ms|fps/")).toBe(false);
  expect(app.shows("可以操作")).toBe(true);
  expect(app.shows("直连")).toBe(true);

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

test("legacy iOS pairing refuses ambiguous hosts, reports errors and connects the only matching Mac", async () => {
  const hosts = [
    { host_id: "mac-home", host_name: "家里 Mac", host_pubkey_b64: "AAAA" },
    { host_id: "mac-work", host_name: "办公室 Mac", host_pubkey_b64: "BBBB" },
  ];
  const paired: string[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ios",
        widthPt: 393,
        heightPt: 852,
        scale: 3,
      },
      handlers: {
        "openuu.serviceSettings": () => ({ configured: false, serverUrl: "", sharing: false, online: false, hosts: [] }),
        "openuu.listOnlineHosts": () => hosts,
        "openuu.pair": (data: any) => {
          paired.push(data.hostId);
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
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": () => ({ ok: true }),
        "openuu.disconnectSession": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("连接服务器");
  await app.press("用旧版账户或 6 位配对码");
  expect(app.shows("本机共享设置")).toBe(false);
  for (const width of [320, 375, 393]) {
    await app.setViewport(width, 852);
    const title = app.layout("我的 Mac 设备")!;
    const pair = app.layout("role:button[配对新 Mac]")!;
    expect(pair.y).toBeGreaterThanOrEqual(title.y + title.height);
    expect(pair.x + pair.width).toBeLessThanOrEqual(width);
  }

  await app.press("配对新 Mac");
  await app.waitFor("确认配对");

  await app.type("label:旧版配对码", "000000");
  await app.press("确认配对");
  await app.waitFor("text:/有多台 Mac 在线/");
  expect(paired).toEqual([]);
  hosts.pop();
  await app.press("确认配对");
  await app.waitFor("配对码无效或已过期");
  await app.clear("label:旧版配对码");
  await app.type("label:旧版配对码", "123456");
  await app.press("确认配对");
  await app.waitFor("家里 Mac");
  expect(paired).toEqual(["mac-home", "mac-home"]);
  await app.press("连接桌面");
  await app.waitFor("role:button[断开]");
});

test("auth screen shows explicit passkey domain mismatch notice and recovery-key / QR entry without silent fallback", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.probeServer": () => ({
          protocolVersion: 2,
          passkeyEnabled: true,
          rpId: "other.example.com",
          prfEvalFirstB64: "AAAA",
          signalUrl: "wss://other.example.com/ws",
        }),
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: true,
          domainMatched: false,
          reason: "当前安装包未绑定该服务器域名，无法使用通行密钥登录，请改用恢复密钥或扫码加入。",
        }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("连接服务器");
  await app.waitFor("当前安装包未绑定该服务器域名，无法使用通行密钥登录，请改用恢复密钥或扫码加入。");
  expect(app.shows("使用恢复密钥登录")).toBe(true);
  expect(app.shows("扫码加入已有账户")).toBe(true);
});

test("android assertion-time PRF notice and non-PRF explicit recovery prompt render cleanly", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "android",
        widthPt: 412,
        heightPt: 915,
        scale: 3,
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.probeServer": () => ({
          protocolVersion: 2,
          passkeyEnabled: true,
          rpId: "openuu.example.com",
          prfEvalFirstB64: "AAAA",
          signalUrl: "wss://openuu.example.com/ws",
        }),
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: true,
          domainMatched: true,
        }),
        "openuu.passkey.register": () => ({
          prfState: "needs_assertion",
          challengeId: "ch-1",
          credentialIdB64: "cred-1",
          clientDataJsonB64: "cdj",
          attestationObjectB64: "att",
        }),
        "openuu.passkey.login": () => ({
          prfState: "unsupported",
          challengeId: "ch-2",
          credentialIdB64: "cred-1",
          clientDataJsonB64: "cdj",
          authenticatorDataB64: "auth",
          signatureB64: "sig",
        }),
        "openuu.account.completePasskeyLogin": () => ({
          needsRecoveryUnlock: true,
          ownerId: "aabbccdd11223344aabbccdd11223344",
          ownerPubkeyB64: "AAAA",
        }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("连接服务器");
  await app.waitFor("使用通行密钥创建账户");

  // Android registration returning prfState="needs_assertion" shows explicit second-confirmation prompt
  await app.press("使用通行密钥创建账户");
  await app.waitFor("请再次验证指纹或面容以完成密钥加密绑定");

  // Passkey login returning prfState="unsupported" explicitly opens recovery-key unlock without silent bypass
  await app.press("使用通行密钥登录");
  await app.waitFor("当前系统不支持免密自动解锁，请输入恢复密钥完成本机解锁");
});

test("revoked_self event wipes session and redirects to auth screen with clear Chinese notice", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "account_security",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "办公室 Mac",
            deviceId: "dev_mac_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 1,
            cachedDevices: [
              {
                deviceId: "dev_mac_1",
                displayName: "办公室 Mac",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                deviceCertJson: "{}",
                certVersion: 1,
                online: true,
                lastSeenAt: 1733280000,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.listPasskeys": () => ({ passkeys: [] }),
      },
    },
  });

  await app.waitFor("账户与安全");
  await app.host.send("accountEvent", { type: "revoked_self", reason: "device_revoked" });
  await app.waitFor("text:/此设备已被移除授权/");
  expect(app.shows("登录或创建账户")).toBe(true);
});

test("account security screen lists passkeys, allows adding/deleting, and never leaks forbidden engineering jargon", async () => {
  let deletedCred = "";
  let passkeys = [
    {
      cred_id_b64: "cred-icloud-01",
      label: "iCloud 钥匙串",
      supports_prf: true,
      has_vault_wrap: true,
      created_at: 1733280000,
      last_used_at: 1733280100,
    },
  ];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "account_security",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "办公室 Mac",
            deviceId: "dev_mac_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.listPasskeys": () => ({ passkeys }),
        "openuu.account.deletePasskey": (data: any) => {
          deletedCred = String(data?.credIdB64 ?? "");
          passkeys = passkeys.filter((p) => p.cred_id_b64 !== deletedCred);
          return { deleted: true };
        },
        "openuu.account.exportRecoverySecret": () => ({
          recoverySecret: "rsdesk-rk1:TESTRECOVERYSECRET123456",
        }),
      },
    },
  });

  await app.waitFor("账户与安全");
  await app.waitFor("iCloud 钥匙串");
  expect(app.shows("text:/A1B2·C3D4/")).toBe(true);

  const allText = app.texts().join("\n");
  for (const forbidden of [
    "PRF",
    "Ed25519",
    "SQLite",
    "WebAuthn",
    "RP ID",
    "AASA",
    "fallback",
    "WebRTC",
    "QuickJS",
    "ICE",
  ]) {
    expect(allText.includes(forbidden)).toBe(false);
  }

  await app.press("删除");
  await app.waitFor("已删除通行密钥");
  expect(deletedCred).toBe("cred-icloud-01");
});

test("desktop workspace renders left grouped sidebar with computers and mobile devices and right detail panel", async () => {
  let renamedPayload: Record<string, unknown> | null = null;
  let attachedHost = "";
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "本机 MacBook",
            deviceId: "dev_mac_local",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 2,
            deviceCertJson: "{\"device_id\":\"dev_mac_local\"}",
            sharingEnabled: true,
            canBeControlled: true,
            hostPubkeyB64: "LOCALPK",
            maxRevocationSeq: 1,
            cachedDevices: [
              {
                deviceId: "dev_mac_remote",
                displayName: "工作室 Mac Studio",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "REMOTEPK",
                certVersion: 2,
                deviceCertJson: "{\"device_id\":\"dev_mac_remote\"}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_mac_local",
                displayName: "本机 MacBook",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "LOCALPK",
                certVersion: 2,
                deviceCertJson: "{\"device_id\":\"dev_mac_local\"}",
                online: true,
                lastSeenAt: 1733280100,
                isCurrentDevice: true,
              },
              {
                deviceId: "dev_iphone_1",
                displayName: "随身 iPhone",
                platform: "ios",
                canBeControlled: false,
                canControl: true,
                sharingEnabled: false,
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_iphone_1\"}",
                online: true,
                lastSeenAt: 1733280050,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
        "openuu.account.renameDevice": (data: any) => {
          renamedPayload = data;
          return { deviceId: data.deviceId, displayName: data.newName };
        },
        "openuu.account.verifyHostCert": () => ({ hostPubkeyB64: "REMOTEPK" }),
        "openuu.attachSession": (data: any) => {
          attachedHost = String(data?.hostId ?? "");
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("text:/我的电脑/");
  expect(app.shows("text:/手机与平板/")).toBe(true);
  expect(app.shows("本机")).toBe(true);
  expect(app.shows("工作室 Mac Studio")).toBe(true);
  expect(app.shows("随身 iPhone")).toBe(true);

  // Selecting current Mac shows host sharing toggle instead of self-connect button
  await app.press("本机 MacBook");
  await app.waitFor("text:/允许远程连接/");
  expect(app.shows("连接桌面")).toBe(false);

  // Selecting remote Mac shows Connect Desktop button and inline rename
  await app.press("工作室 Mac Studio");
  await app.waitFor("连接桌面");

  await app.type("输入设备备注名", "剪辑主力 Mac");
  await app.press("保存");
  await app.waitFor("已保存设备名称");
  expect(renamedPayload).not.toBe(null);

  await app.press("连接桌面");
  await app.waitFor("快捷键留在本机");
  expect(attachedHost).toBe("dev_mac_remote");
  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.waitFor("快捷键发给对方");

  await app.press("断开");
  await app.waitFor("text:/我的电脑/");
  expect(app.shows("连接桌面")).toBe(true);
});

test("iPhone connects to a shared account Mac on a virtual display and can disconnect and sign out", async () => {
  let signedOut = false;
  const verified: string[] = [];
  const attached: any[] = [];
  let disconnects = 0;
  const app = await open("../App.tsx", {
    width: 393, height: 852, safeArea: { top: 59, bottom: 34 },
    host: {
      params: {
        platform: "ios",
        widthPt: 393,
        heightPt: 852,
        scale: 3,
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "我的 iPhone",
            deviceId: "dev_phone_cur",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_mac_home",
                displayName: "家里 Mac",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "HOMEPK",
                certVersion: 1,
                deviceCertJson: "{}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_phone_cur",
                displayName: "我的 iPhone",
                platform: "ios",
                canBeControlled: false,
                canControl: true,
                sharingEnabled: false,
                certVersion: 1,
                deviceCertJson: "{}",
                online: true,
                lastSeenAt: 1733280100,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": (data: any) => {
          verified.push(data.expectedDeviceId);
          return { hostPubkeyB64: "VERIFIED_MAC_KEY" };
        },
        "openuu.attachSession": (data: any) => { attached.push(data); return { ok: true }; },
        "openuu.disconnectSession": () => { disconnects++; return { ok: true }; },
        "openuu.focusIme": (data: any) => ({ focused: data.focused }),
        "openuu.account.signOut": () => {
          signedOut = true;
          return { ok: true };
        },
      },
    },
  });

  await app.waitFor("text:/我的电脑/");
  expect(app.shows("text:/手机与平板/")).toBe(true);
  expect(app.shows("家里 Mac")).toBe(true);
  expect(app.enabled("连接")).toBe(true);
  await app.press("连接");
  await app.waitFor("role:button[断开]");
  expect(verified).toEqual(["dev_mac_home"]);
  expect(attached.length).toBe(1);
  expect(attached[0].hostId).toBe("dev_mac_home");
  expect(attached[0].deviceId).toBe("dev_phone_cur");
  expect(attached[0].hostPubkeyB64).toBe("VERIFIED_MAC_KEY");
  expect(JSON.parse(attached[0].viewportJson)).toEqual({
    // The room under the toolbar and inside the safe area, not the whole screen.
    width: 1179, height: (852 - 59 - 34 - 48) * 3, scale: 3, orientation: "portrait", virtual_display: true,
  });
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 20, fps: 60 });
  await app.press("断开");
  await app.waitFor("家里 Mac");
  expect(disconnects).toBe(1);

  await app.press("管理");
  await app.waitFor("退出此设备");
  await app.press("退出此设备");
  await app.waitFor("登录或创建账户");
  expect(signedOut).toBe(true);
});

test("offline startup displays cached device list with reconnecting status banner", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "本机 Mac",
            deviceId: "dev_mac_cached",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_mac_cached",
                displayName: "缓存的电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                certVersion: 1,
                deviceCertJson: "{}",
                online: false,
                lastSeenAt: 1733280000,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("缓存的电脑");
  expect(app.shows("text:/未连接服务器/")).toBe(true);
});

test("account mode connection fails closed when target host cert is missing and passes expectedDeviceId when present", async () => {
  let attachCalled = false;
  let verifiedArgs: { deviceCertJson?: string; expectedDeviceId?: string } | null = null;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{\"valid\":true}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 2,
            cachedDevices: [
              {
                deviceId: "dev_evil_nocert",
                displayName: "伪造电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "EVIL_SERVER_PUBKEY",
                certVersion: 1,
                deviceCertJson: "",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_good_mac",
                displayName: "可信电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "GOOD_PUBKEY",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_good_mac\"}",
                online: true,
                lastSeenAt: 1733280300,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": (p: any) => {
          verifiedArgs = p;
          return { hostPubkeyB64: "VERIFIED_HOST_PK" };
        },
        "openuu.attachSession": () => {
          attachCalled = true;
          return { ok: true };
        },
      },
    },
  });

  // C5: clicking connect on a Mac whose deviceCertJson is blank MUST fail closed without calling attachSession!
  await app.waitFor("伪造电脑");
  await app.press("伪造电脑");
  await app.press("连接桌面");
  await app.waitFor("text:/缺少账户身份证书/");
  expect(attachCalled).toBe(false);

  // Return to devices, select dev_good_mac, connect -> M7 verifies expectedDeviceId is passed
  await app.press("断开");
  await app.waitFor("可信电脑");
  await app.press("可信电脑");
  await app.press("连接桌面");
  await new Promise((r) => setTimeout(r, 40));
  expect(verifiedArgs).not.toBeNull();
  expect(verifiedArgs!.expectedDeviceId).toBe("dev_good_mac");
  expect(attachCalled).toBe(true);
});

test("passkey registration with unsupported PRF still completes registration with supportsPrf=false and shows recovery key", async () => {
  let completedPayload: any = null;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.probeServer": () => ({
          protocolVersion: 2,
          passkeyEnabled: true,
          rpId: "openuu.example.com",
          prfEvalFirstB64: "AAAA",
          signalUrl: "wss://openuu.example.com/ws",
        }),
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: false,
          domainMatched: true,
        }),
        "openuu.passkey.register": () => ({
          prfState: "unsupported",
          challengeId: "ch-noprf",
          credentialIdB64: "cred-noprf",
          clientDataJsonB64: "cdj",
          attestationObjectB64: "att",
        }),
        "openuu.account.completePasskeyRegister": (payload: any) => {
          completedPayload = payload;
          return {
            recoverySecret: "rsdesk-rk1:TEST-RECOVERY-NO-PRF",
            credIdB64: "cred-noprf",
            hasVaultWrap: false,
            state: {
              ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
              ownerShortId: "A1B2·C3D4",
              ownerPubkeyB64: "AAAA",
              displayName: "旧款 Mac",
              deviceId: "dev_noprf",
              signalUrl: "wss://openuu.example.com/ws",
              certVersion: 1,
              deviceCertJson: "{}",
              sharingEnabled: false,
              canBeControlled: false,
              maxRevocationSeq: 0,
              cachedDevices: [],
              revokedDeviceIds: [],
            },
          };
        },
        "openuu.account.connectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("连接服务器");
  await app.waitFor("使用通行密钥创建账户");
  await app.press("使用通行密钥创建账户");
  await app.waitFor("text:/rsdesk-rk1:TEST-RECOVERY-NO-PRF/");
  expect(completedPayload).not.toBeNull();
  expect(completedPayload.supportsPrf).toBe(false);
  expect(completedPayload.challengeId).toBe("ch-noprf");
});

test("live revocation event updates maxRevocationSeq used on subsequent connection", async () => {
  let lastKnownRevSeq: number | undefined;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_m6",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 1,
            cachedDevices: [
              {
                deviceId: "dev_mac_alive",
                displayName: "在线电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "PK1",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_mac_alive\"}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_mac_revoked",
                displayName: "被移除电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "PK2",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_mac_revoked\"}",
                online: true,
                lastSeenAt: 1733280100,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": () => ({ hostPubkeyB64: "VERIFIED_PK" }),
        "openuu.attachSession": (params: any) => {
          lastKnownRevSeq = params.knownRevocationSeq;
          return { ok: true };
        },
      },
    },
  });

  await app.waitFor("被移除电脑");
  await app.host.send("accountEvent", {
    type: "revocation",
    revokedDeviceIds: ["dev_mac_revoked"],
    maxRevocationSeq: 7,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(app.shows("被移除电脑")).toBe(false);

  await app.press("连接桌面");
  await new Promise((r) => setTimeout(r, 40));
  expect(lastKnownRevSeq).toBe(7);
});

test("signing out clears previous account recovery secret banner before switching accounts", async () => {
  let accountStage: "a" | "b" = "a";
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.registerWithRecoveryKey": () => ({
          recoverySecret: "rsdesk-rk1:ACCOUNT_A_SECRET_MUST_NOT_LEAK",
          state: {
            ownerId: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ownerShortId: "AAAA·AAAA",
            ownerPubkeyB64: "AAAA",
            displayName: "账号A Mac",
            deviceId: "dev_a_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_a_1",
                displayName: "账号A Mac",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: false,
                certVersion: 1,
                deviceCertJson: "{}",
                online: true,
                lastSeenAt: 1733280000,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.loginWithRecoveryKey": () => {
          accountStage = "b";
          return {
            state: {
              ownerId: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
              ownerShortId: "BBBB·BBBB",
              ownerPubkeyB64: "BBBB",
              displayName: "账号B Mac",
              deviceId: "dev_b_1",
              signalUrl: "wss://openuu.example.com/ws",
              certVersion: 1,
              deviceCertJson: "{}",
              sharingEnabled: false,
              canBeControlled: false,
              maxRevocationSeq: 0,
              cachedDevices: [
                {
                  deviceId: "dev_b_1",
                  displayName: "账号B Mac",
                  platform: "mac_os",
                  canBeControlled: true,
                  canControl: true,
                  sharingEnabled: false,
                  certVersion: 1,
                  deviceCertJson: "{}",
                  online: true,
                  lastSeenAt: 1733280100,
                  isCurrentDevice: true,
                },
              ],
              revokedDeviceIds: [],
            },
          };
        },
        "openuu.account.signOut": () => ({ ok: true }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
        "openuu.account.listPasskeys": () => ({ passkeys: [] }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("使用恢复密钥登录");
  await app.press("生成新恢复密钥并创建账户");
  await app.waitFor("text:/ACCOUNT_A_SECRET_MUST_NOT_LEAK/");

  // Sign out without dismissing the backup banner, then log into Account B
  await app.press("账户与安全");
  await app.waitFor("退出当前设备");
  await app.press("退出当前设备");
  await app.waitFor("登录或创建账户");
  await app.press("使用恢复密钥登录");
  await app.type("text:rsdesk-rk1:...", "rsdesk-rk1:ACCOUNT_B_SECRET");
  await app.press("登录已有账户");
  await app.waitFor("账号B Mac");
  expect(accountStage).toBe("b");
  expect(app.shows("text:/ACCOUNT_A_SECRET_MUST_NOT_LEAK/")).toBe(false);
});

test("account security add-passkey auto-probes server on relaunch and stays on security screen", async () => {
  let probedUrl = "";
  let listCount = 0;
  let passkeyItems: Array<Record<string, unknown>> = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "account_security",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "办公室 Mac",
            deviceId: "dev_mac_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.probeServer": (p: any) => {
          probedUrl = String(p?.signalUrl ?? "");
          return {
            protocolVersion: 2,
            passkeyEnabled: true,
            rpId: "openuu.example.com",
            prfEvalFirstB64: "AAAA",
            signalUrl: "wss://openuu.example.com/ws",
          };
        },
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: true,
          domainMatched: true,
        }),
        "openuu.passkey.register": () => ({
          prfState: "wrapped_immediate",
          challengeId: "ch-add-pk",
          credentialIdB64: "cred-added-1",
          clientDataJsonB64: "cdj",
          attestationObjectB64: "att",
          prfOutputB64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        }),
        "openuu.account.completePasskeyRegister": () => {
          passkeyItems = [
            {
              cred_id_b64: "cred-added-1",
              label: "办公室 Mac 通行密钥",
              supports_prf: true,
              has_vault_wrap: true,
              created_at: 1733280500,
              last_used_at: 1733280500,
            },
          ];
          return {
            recoverySecret: "rsdesk-rk1:UNUSED",
            credIdB64: "cred-added-1",
            hasVaultWrap: true,
            state: null,
          };
        },
        "openuu.account.listPasskeys": () => {
          listCount += 1;
          return { passkeys: passkeyItems };
        },
      },
    },
  });

  await app.waitFor("账户与安全");
  await app.press("添加新通行密钥");
  await app.waitFor("已添加新通行密钥");
  expect(probedUrl).toBe("wss://openuu.example.com/ws");
  expect(app.shows("账户与安全")).toBe(true);
  expect(app.shows("办公室 Mac 通行密钥")).toBe(true);
  expect(listCount).toBeGreaterThanOrEqual(2);
});

test("cancelling control session before async verifyHostCert resolves prevents zombie attach", async () => {
  let attachCalls = 0;
  let verifyStarted = false;
  let verifyResolved = false;
  let cancelledDuringVerify = false;
  let appRef: Awaited<ReturnType<typeof open>> | null = null;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_zombie",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_mac_slow_verify",
                displayName: "慢校验电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "PK_SLOW",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_mac_slow_verify\"}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": async () => {
          verifyStarted = true;
          // User cancels (presses 断开) while verifyHostCert is still in flight
          await appRef!.waitFor("断开");
          await appRef!.press("断开");
          cancelledDuringVerify = true;
          verifyResolved = true;
          return { hostPubkeyB64: "VERIFIED_AFTER_CANCEL" };
        },
        "openuu.attachSession": () => {
          attachCalls += 1;
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ ok: true }),
      },
    },
  });
  appRef = app;

  await app.waitFor("慢校验电脑");
  await app.press("连接桌面");
  await app.waitFor("连接桌面");
  await new Promise((r) => setTimeout(r, 40));
  expect(verifyStarted).toBe(true);
  expect(cancelledDuringVerify).toBe(true);
  expect(verifyResolved).toBe(true);
  expect(attachCalls).toBe(0);
});

test("auth_required directory state shows retry button and restarts stream on press", async () => {
  let connectCount = 0;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_auth",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => {
          connectCount += 1;
          return { ok: true };
        },
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("账户 A1B2·C3D4");
  const initialConnects = connectCount;
  await app.host.send("accountEvent", {
    type: "connection_state",
    state: "auth_required",
  });
  await app.waitFor("重新验证");
  await app.press("重新验证");
  await new Promise((r) => setTimeout(r, 30));
  expect(connectCount).toBeGreaterThan(initialConnects);
});

