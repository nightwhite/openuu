import { expect, open, test } from "nsh/test";

const signedOut = { signedIn: false, state: null };
const unconfigured = { serverUrl: "", configured: false, hosts: [], sharing: false, online: false };
const serverUrl = "https://192.0.2.8:9443";
const configured = { ...unconfigured, serverUrl, configured: true };
const mac = {
  hostId: "mac-home", hostName: "书房 Mac mini", hostPubkeyB64: "TEST_PUBLIC_KEY",
  fingerprint: "AA-BB-CC", signalUrl: "wss://192.0.2.8:9443/ws", deviceId: "controller-1",
};
const sample = "aB_-".repeat(6);

test("iPhone and iPad need one service setup, then a grouped code or one tap to reconnect", async () => {
  for (const platform of ["ios", "ipad_os"]) {
    let paired = false;
    let setupCalls = 0;
    const pairCalls: unknown[] = [];
    const sessions: any[] = [];
    const app = await open("../App.tsx", {
      width: 320, height: 568, safeArea: { top: 44, bottom: 20 }, colorScheme: "dark",
      host: {
        params: { platform },
        handlers: {
          "openuu.account.loadLocalState": signedOut,
          "openuu.serviceSettings": () => paired ? { ...configured, hosts: [mac] } : unconfigured,
          "openuu.pairedHostStatus": (value: any) => value.hostId === mac.hostId && paired ? "online" : "unknown",
          "openuu.configureService": (value: any) => {
            setupCalls++;
            if (value.serverUrl !== serverUrl || value.serviceKey !== sample) throw new Error();
            return configured;
          },
          "openuu.pairByCode": (value: any) => {
            pairCalls.push(value);
            paired = true;
            return mac;
          },
          "openuu.attachSession": (data: any) => { sessions.push(data); return { ok: true }; },
          "openuu.focusIme": { ok: true },
          "openuu.disconnectSession": { ok: true },
        },
      },
    });
    await app.waitFor("连接服务器");
    for (const label of ["登录账户", "配对新 Mac", "扫码识别", "恢复密钥", "Mac 授权码", "开启共享"]) {
      expect(app.shows(label)).toBe(false);
    }
    for (const width of [320, 375]) {
      await app.setViewport(width, 568);
      for (const selector of ["label:服务器地址", "label:服务密钥", "role:button[连接服务器]"]) {
        const rect = app.layout(selector)!;
        expect(rect.x).toBeGreaterThanOrEqual(0);
        expect(rect.x + rect.width).toBeLessThanOrEqual(width);
        expect(rect.y + rect.height).toBeLessThanOrEqual(548);
      }
    }
    await app.type("label:服务器地址", "192.0.2.8:9443");
    await app.type("label:服务密钥", sample);
    await app.press("连接服务器");
    await app.waitFor("添加新设备");
    expect(app.shows("label:Mac 授权码")).toBe(false);
    await app.press("添加新设备");
    await app.waitFor("Mac 授权码");
    expect(app.shows(`text:${serverUrl}`)).toBe(true);
    expect(app.shows("服务密钥")).toBe(false);
    expect(app.shows("本机授权码")).toBe(false);
    expect(app.shows("开启共享")).toBe(false);
    await app.setViewport(320, 568);
    const connect = app.layout("role:button[配对并连接]")!;
    expect(connect.x + connect.width).toBeLessThanOrEqual(320);
    await app.type("label:Mac 授权码", "001234");
    await app.press("配对并连接");
    await app.waitFor("请输入 8 位数字的 Mac 授权码");
    expect(pairCalls).toEqual([]);
    await app.clear("label:Mac 授权码");
    await app.paste("label:Mac 授权码", { text: "0012 3456" });
    await app.press("配对并连接");
    await app.waitFor("触控板");
    await app.press("断开");
    await app.waitFor("已配对设备");
    await app.waitFor("在线");
    expect(app.shows(mac.hostName)).toBe(true);
    expect(app.shows("label:Mac 授权码")).toBe(false);
    const device = app.layout(`role:button[${mac.hostName}]`)!;
    expect(device.x + device.width).toBeLessThanOrEqual(320);
    expect(device.height).toBeGreaterThanOrEqual(44);
    await app.press(mac.hostName);
    await app.waitFor("触控板");
    expect(setupCalls).toBe(1);
    expect(pairCalls).toEqual([{ code: "00123456" }]);
    expect(sessions.length).toBe(2);
    for (const s of sessions) {
      expect(s.hostId).toBe(mac.hostId);
      expect(s.deviceId).toBe(mac.deviceId);
      expect(s.hostPubkeyB64).toBe(mac.hostPubkeyB64);
      expect(s.signalUrl).toBe(mac.signalUrl);
      expect(JSON.parse(s.viewportJson).virtual_display).toBe(true);
      expect("serviceKey" in s).toBe(false);
    }
    expect(JSON.stringify(app.storage()).includes(sample)).toBe(false);
  }
});

test("invalid service addresses, keys and failed admission never expose the key or unlock pairing", async () => {
  let calls = 0;
  const app = await open("../App.tsx", {
    host: {
      params: { platform: "ios" },
      handlers: {
        "openuu.account.loadLocalState": signedOut,
        "openuu.serviceSettings": unconfigured,
        "openuu.configureService": () => {
          calls++;
          if (calls === 1) throw new Error("untrusted diagnostic");
          if (calls === 2) return unconfigured;
          return configured;
        },
      },
    },
  });
  await app.waitFor("连接服务器");
  await app.type("label:服务密钥", sample);
  for (const url of ["http://192.0.2.8", "https://user@example.org", `${serverUrl}/other`, `${serverUrl}?a=1`, `${serverUrl}#x`]) {
    await app.type("label:服务器地址", url);
    await app.press("连接服务器");
    await app.waitFor("text:/请填写 HTTPS/");
    await app.clear("label:服务器地址");
  }
  await app.type("label:服务器地址", serverUrl);
  await app.clear("label:服务密钥");
  await app.type("label:服务密钥", "short");
  await app.press("连接服务器");
  await app.waitFor("text:/服务密钥需为/");
  expect(calls).toBe(0);
  await app.clear("label:服务密钥");
  for (let i = 1; i <= 2; i++) {
    await app.type("label:服务密钥", sample);
    await app.press("连接服务器");
    await app.waitFor("连接服务器失败，请检查服务器地址和服务密钥");
    expect(calls).toBe(i);
    expect(app.value("label:服务密钥")).toBe("");
    expect(app.shows("Mac 授权码")).toBe(false);
    expect(app.shows("服务器已就绪")).toBe(false);
    expect(app.texts().join("\n").includes(sample)).toBe(false);
    expect(app.texts().join("\n").includes("untrusted diagnostic")).toBe(false);
  }
  await app.type("label:服务密钥", sample);
  await app.submit("label:服务密钥");
  await app.waitFor("更改");
  await app.press("更改");
  expect(app.value("label:服务器地址")).toBe(serverUrl);
  expect(app.value("label:服务密钥")).toBe("");
  await app.press("取消");
  await app.waitFor("添加新设备");
  expect(app.shows("label:Mac 授权码")).toBe(false);
});

test("Mac setup distinguishes the server response from the local sharing daemon", async () => {
  const failures = [
    ["service_timeout", "连接超时，请检查网络和服务器端口"],
    ["service_unreachable", "无法连接服务器，请检查地址、端口和网络"],
    ["service_tls", "无法建立安全连接，请核对 HTTPS 地址、证书和系统时间"],
    ["服务密钥不正确", "服务密钥无效，请从已配置的 Mac 重新复制"],
    ["service_incompatible", "此地址没有返回可用的 OpenUU 服务，请核对地址和端口"],
    ["service_storage", "服务器验证通过，但未能保存设置，请检查本机存储和文件权限"],
    ["service_busy", "服务器暂时不可用，请稍后重试"],
    [`unknown 401 / ${sample}`, "连接服务器失败，请检查服务器地址和服务密钥"],
  ];
  let calls = 0;
  const app = await open("../App.tsx", {
    platform: "macos", width: 760, height: 520,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": JSON.stringify(unconfigured),
      "OpenuuAuth.configureService": (address: string, value: string) => {
        if (address !== serverUrl || value !== sample) throw new Error("wrong input");
        const failure = failures[calls++];
        if (failure) throw new Error(failure[0]);
        return JSON.stringify({ ...configured, hostReloadFailed: true });
      },
    } },
  });
  await app.waitFor("连接服务器");
  await app.type("label:服务器地址", serverUrl);
  await app.type("label:服务密钥", "12345678");
  await app.press("连接服务器");
  await app.waitFor("请先输入服务密钥，8 位授权码在「添加新设备」中填写");
  expect(calls).toBe(0);
  await app.clear("label:服务密钥");
  for (const [, notice] of failures) {
    await app.paste("label:服务密钥", { text: ` ${sample} ` });
    await app.press("连接服务器");
    await app.waitFor(notice);
    expect(app.value("label:服务密钥")).toBe("");
    expect(app.shows("Mac 授权码")).toBe(false);
    expect(app.texts().join("\n").includes(sample)).toBe(false);
  }
  await app.type("label:服务密钥", sample);
  await app.press("连接服务器");
  await app.waitFor("添加新设备");
  expect(app.shows("label:Mac 授权码")).toBe(false);
  expect(app.shows("服务器已连接。本机共享服务未响应，仍可连接其他 Mac。")).toBe(true);
  expect(app.shows("开启共享")).toBe(true);
  expect(app.shows("设置辅助功能")).toBe(false);
  expect(calls).toBe(failures.length + 1);
});

test("Mac controller uses OpenuuAuth, validates the service and starts one desktop session", async () => {
  const codes: string[] = [];
  const sessions: any[] = [];
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify(unconfigured),
      "OpenuuAuth.configureService": (address: string, value: string) => {
        if (address !== serverUrl || value !== sample) throw new Error();
        return JSON.stringify(configured);
      },
      "OpenuuAuth.pairByCode": (value: string) => {
        codes.push(value);
        if (codes.length === 1) throw new Error("429");
        if (codes.length === 2) return JSON.stringify({ ...mac, deviceId: "" });
        if (codes.length === 3) return JSON.stringify({ ...mac, signalUrl: "wss://elsewhere.invalid/ws" });
        return JSON.stringify(mac);
      },
    } },
    host: {
      params: { platform: "mac_os" },
      handlers: {
        "openuu.account.loadLocalState": signedOut,
        "openuu.attachSession": (value: unknown) => { sessions.push(value); return { ok: true }; },
      },
    },
  });
  await app.waitFor("连接服务器");
  await app.type("label:服务器地址", mac.signalUrl);
  await app.type("label:服务密钥", sample);
  await app.press("连接服务器");
  await app.waitFor("添加新设备");
  expect(app.shows("label:Mac 授权码")).toBe(false);
  await app.press("添加新设备");
  await app.type("label:Mac 授权码", "44444444");
  await app.press("取消");
  expect(app.shows("label:Mac 授权码")).toBe(false);
  await app.press("添加新设备");
  expect(app.value("label:Mac 授权码")).toBe("");
  await app.type("label:Mac 授权码", "0012 3456");
  await app.press("配对并连接");
  await app.waitFor("尝试次数过多，请稍后再试");
  expect(app.value("label:Mac 授权码")).toBe("0012 3456");
  for (let i = 0; i < 2; i++) {
    await app.press("配对并连接");
    await app.waitFor("无法确认配对设备的身份，请重新配对");
    expect(sessions.length).toBe(0);
  }
  await app.submit("label:Mac 授权码");
  await app.waitFor("快捷键仅本地");
  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.waitFor("快捷键直达");
  expect(codes).toEqual(Array(4).fill("00123456"));
  expect(sessions.length).toBe(1);
  expect(sessions[0].deviceId).toBe(mac.deviceId);
  expect(sessions[0].hostPubkeyB64).toBe(mac.hostPubkeyB64);
  expect(JSON.parse(sessions[0].viewportJson).virtual_display).toBe(false);
  expect("serviceKey" in sessions[0]).toBe(false);
});

test("sharing requires owner approval, only shows registered live codes and stops polling off screen", async () => {
  const now = 1_900_000_000;
  let allowed = false;
  let reads = 0;
  let revoked = false;
  const actions: string[] = [];
  const online = { ...configured, sharing: true, online: true, code: "00001111", expiresAt: now + 60,
    screenRecording: true, accessibility: true };
  let state: typeof configured & { code?: string; expiresAt?: number; screenRecording?: boolean; accessibility?: boolean } = configured;
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680, clock: { time: now * 1000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "HostControl.authorizeOwner": () => { actions.push("owner"); return allowed; },
      "OpenuuAuth.showServiceKey": () => { actions.push("nativeKeyDialog"); return true; },
      "OpenuuAuth.openPrivacyPane": (screen: boolean) => { actions.push(screen ? "screen" : "ax"); return true; },
      "OpenuuAuth.serviceSettings": () => { reads++; return JSON.stringify(state); },
      "OpenuuAuth.setServiceSharing": (enabled: boolean) => {
        actions.push(enabled ? "enable" : "disable");
        state = enabled ? { ...online, screenRecording: false, accessibility: false } : configured;
        return JSON.stringify(state);
      },
      "OpenuuAuth.newPairingCode": () => {
        actions.push("renew");
        state = { ...online, code: "22223333" };
        return JSON.stringify(state);
      },
      "HostControl.listTrustedDevices": () => JSON.stringify([{ device_id: "dev-1", name: "家里的 iPad", revoked }]),
      "HostControl.revokeDevice": (id: string) => {
        actions.push(id);
        revoked = true;
        return true;
      },
    } },
  });
  await app.waitFor("开启共享");
  await app.wait(5000);
  expect(reads).toBe(1);
  await app.press("开启共享");
  await app.waitFor("未通过本机身份验证");
  expect(actions).toEqual(["owner"]);
  allowed = true;
  await app.press("开启共享");
  await app.waitFor("关闭共享");
  expect(actions).toEqual(["owner", "owner", "enable"]);
  expect(app.shows("0000 1111")).toBe(false);
  expect(app.shows("请为 OpenUU 开启屏幕录制和辅助功能。")).toBe(true);
  expect(app.shows("等待授权")).toBe(true);
  expect(app.shows("允许新设备")).toBe(false);
  expect(app.shows("text:/在系统设置里打开 OpenUU 的开关/")).toBe(true);
  expect(app.shows("只用这台 Mac 控制其他设备时不需要授权，可以关闭共享。")).toBe(true);
  expect(app.shows("label:Mac 授权码")).toBe(false);
  expect(app.shows("role:button[添加新设备]")).toBe(true);
  await app.press("设置屏幕录制");
  await app.press("设置辅助功能");
  await app.press("查看服务密钥");
  expect(actions.slice(-3)).toEqual(["screen", "ax", "nativeKeyDialog"]);
  expect(app.texts().join("\n").includes(sample)).toBe(false);
  state = online;
  await app.wait(4100);
  await app.waitFor("允许新设备");
  expect(app.shows("0000 1111")).toBe(false);
  expect(app.shows("本机授权码")).toBe(false);
  await app.setLifecycle("background");
  const paused = reads;
  await app.wait(10000);
  expect(reads).toBe(paused);
  state = { ...online, code: undefined, expiresAt: undefined };
  await app.setLifecycle("active");
  await app.waitFor("允许新设备");
  expect(app.shows("text:/暂无有效授权码/")).toBe(false);
  expect(actions.includes("renew")).toBe(false);
  allowed = false;
  await app.press("允许新设备");
  await app.waitFor("未通过本机身份验证");
  expect(actions.includes("renew")).toBe(false);
  allowed = true;
  await app.press("允许新设备");
  await app.waitFor("2222 3333");
  expect(app.shows("text:/剩余 .*只能使用一次/")).toBe(true);
  expect(actions.slice(-2)).toEqual(["owner", "renew"]);
  state = { ...online, code: undefined, expiresAt: undefined };
  await app.wait(4100);
  await app.waitFor("允许新设备");
  expect(app.shows("2222 3333")).toBe(false);
  expect(app.shows("本机授权码")).toBe(false);
  expect(actions.filter(a => a === "renew").length).toBe(1);
  await app.press("允许新设备");
  await app.waitFor("2222 3333");
  await app.press("管理已配对设备");
  await app.waitFor("家里的 iPad");
  expect(app.shows("生成配对码")).toBe(false);
  const away = reads;
  await app.wait(5000);
  expect(reads).toBe(away);
  await app.press("撤销权限");
  await app.waitFor("已撤销");
  expect(actions.slice(-2)).toEqual(["owner", "dev-1"]);
  state = { ...online, expiresAt: now + 1 };
  await app.press("返回");
  await app.waitFor("关闭共享");
  expect(app.shows("0000 1111")).toBe(false);
  const keepsRunning = "关掉窗口后，其他设备仍能连接。关闭共享后，后台程序会一起退出。";
  expect(app.shows(keepsRunning)).toBe(true);
  await app.press("关闭共享");
  await app.waitFor("开启共享");
  expect(app.shows(keepsRunning)).toBe(false);
  expect(app.shows("本机授权码")).toBe(false);
  expect(app.shows("label:Mac 授权码")).toBe(false);
  expect(app.shows("role:button[添加新设备]")).toBe(true);
  const stopped = reads;
  await app.wait(5000);
  expect(reads).toBe(stopped);
  expect(actions.at(-1)).toBe("disable");
  // The list must open without the background service, which ended with sharing.
  await app.press("管理已配对设备");
  await app.waitFor("家里的 iPad");
});

test("sharing from the wrong copy of the app says so instead of blaming permissions", async () => {
  const reasons = ["OpenUU 需要安装到「应用程序」才能共享这台 Mac", "请打开 OpenUU 来共享这台 Mac"];
  let reason = "";
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "HostControl.authorizeOwner": () => true,
      "OpenuuAuth.serviceSettings": () => JSON.stringify(configured),
      "OpenuuAuth.setServiceSharing": () => { throw new Error(reason); },
    } },
  });
  await app.waitFor("开启共享");
  for (reason of reasons) {
    await app.press("开启共享");
    await app.waitFor(reason);
    expect(app.shows("开启共享")).toBe(true);
  }
});

test("Mac permissions follow the host check, including unknown status and a return from Settings", async () => {
  const state: typeof configured & { screenRecording?: boolean; accessibility?: boolean } = { ...configured, sharing: true, online: true };
  const app = await open("../App.tsx", {
    platform: "macos", width: 480, height: 690, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(state),
      // NativeShell returns a Promise for callback fakes. Use values for synchronous native results.
      "OpenuuAuth.openPrivacyPane": false,
      "OpenuuAuth.revealHostApp": true,
    } },
  });
  await app.waitFor("设置屏幕录制");
  expect(app.shows("设置辅助功能")).toBe(true);
  const fallback = "请打开系统设置中的「隐私与安全性」，手动添加 OpenUU";
  expect(app.shows(fallback)).toBe(false);
  expect(app.shows("允许新设备")).toBe(false);
  await app.press("设置辅助功能");
  await app.waitFor(fallback);
  await app.press("在访达中显示");
  expect(app.shows(fallback)).toBe(false);
  expect(app.shows("设置屏幕录制")).toBe(true);
  expect(app.shows("屏幕录制和辅助功能已开启")).toBe(false);
  await app.setLifecycle("background");
  state.screenRecording = true;
  state.accessibility = false;
  await app.wait(5000);
  await app.setLifecycle("active");
  await app.waitFor("text:/还需开启辅助功能/");
  expect(app.shows("设置屏幕录制")).toBe(false);
  expect(app.shows("设置辅助功能")).toBe(true);
  state.accessibility = true;
  await app.wait(4100);
  await app.waitFor("可连接");
  expect(app.shows("允许新设备")).toBe(true);
  expect(app.shows("本机授权码")).toBe(false);
  expect(app.shows("设置辅助功能")).toBe(false);
  expect(app.shows("在访达中显示")).toBe(false);
  state.screenRecording = false;
  await app.wait(4100);
  await app.waitFor("text:/还需开启屏幕录制/");
  expect(app.shows("设置屏幕录制")).toBe(true);
  expect(app.shows("设置辅助功能")).toBe(false);
});

test("Mac separates both directions, never pairs itself and only reveals a usable code", async () => {
  const profile = { ...configured, sharing: true, online: true, screenRecording: true, accessibility: true,
    screenLocked: false, publishing: false, controlling: false, code: "00001111", expiresAt: 1_900_000_090 };
  let requests = 0;
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 650, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(profile),
      "HostControl.authorizeOwner": true,
      "OpenuuAuth.newPairingCode": () => { profile.publishing = true; return JSON.stringify(profile); },
      "OpenuuAuth.pairByCode": () => { requests++; throw new Error("这是本机的授权码"); },
    } },
  });
  await app.waitFor("允许新设备");
  expect(app.shows("0000 1111")).toBe(false);
  const devices = app.layout("已配对设备")!;
  const sharing = app.layout("共享这台 Mac")!;
  expect(sharing.y).toBeGreaterThan(devices.y + devices.height);
  expect(sharing.x + sharing.width).toBeLessThanOrEqual(900);
  await app.press("允许新设备");
  await app.waitFor("正在确认授权码…");
  expect(app.shows("0000 1111")).toBe(false);
  profile.publishing = false;
  await app.wait(800);
  await app.waitFor("0000 1111");
  await app.press("添加新设备");
  expect(app.shows("本机授权码")).toBe(false);
  await app.type("label:Mac 授权码", "0000 1111");
  await app.press("配对并连接");
  await app.waitFor("这是本机的授权码，请在另一台设备输入");
  expect(requests).toBe(0);
  expect(app.value("label:Mac 授权码")).toBe("");
  expect(app.shows("0000 1111")).toBe(false);
  await app.press("允许新设备");
  profile.publishing = false;
  await app.wait(800);
  await app.waitFor("0000 1111");
  expect(app.shows("label:Mac 授权码")).toBe(false);
  profile.screenLocked = true;
  await app.wait(4100);
  await app.waitFor("本机已锁屏");
  expect(app.shows("本机授权码")).toBe(false);
  expect(app.shows("0000 1111")).toBe(false);
  expect(app.shows("允许新设备")).toBe(false);
  profile.screenLocked = false; profile.online = false;
  await app.wait(4100);
  await app.waitFor("正在上线…");
  expect(app.shows("0000 1111")).toBe(false);
  profile.online = true; profile.controlling = true;
  await app.wait(1600);
  await app.waitFor("正在被控制");
  expect(app.shows("role:button[关闭共享]")).toBe(true);
  expect(app.shows("本机授权码")).toBe(false);
  // Newly issued local code, before the next settings refresh.
  await app.press("添加新设备");
  profile.code = "22223333";
  await app.type("label:Mac 授权码", "2222 3333");
  await app.press("配对并连接");
  await app.waitFor("这是本机的授权码，请在另一台设备输入");
  expect(requests).toBe(1);
  expect(app.value("label:Mac 授权码")).toBe("");
});

test("retry uses the paired identity, ignores stale telemetry and keeps local sharing on", async () => {
  const attempts: any[] = [];
  const local = { ...configured, sharing: true, online: true, screenRecording: true, accessibility: true, hosts: [mac] };
  const app = await open("../App.tsx", {
    platform: "macos", width: 760, height: 520,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify(local),
      "OpenuuAuth.pairedHostStatus": "online",
    } },
    host: { params: { platform: "mac_os" }, handlers: {
      "openuu.account.loadLocalState": signedOut,
      "openuu.attachSession": (config: unknown) => {attempts.push(config);return {ok:true};},
      "openuu.disconnectSession": {ok:true}, "openuu.focusIme": {ok:true},
    } },
  });
  await app.waitFor("在线");
  expect(app.shows("重新连接")).toBe(false);
  expect(app.shows("label:Mac 授权码")).toBe(false);
  await app.press(mac.hostName);
  await app.waitFor("正在连接…");
  expect(app.shows("text:/直连 0 ms/")).toBe(false);
  await app.host.send("sessionStatus", { phase: "failed", reason: "对方已离线" });
  await app.waitFor("对方已离线");
  await app.host.send("remoteControl", { type: "path_report", rtt_ms: 9 });
  expect(app.shows("重新连接")).toBe(true);
  await app.press("重新连接");
  await app.waitFor("正在连接…");
  expect(attempts.length).toBe(2);
  expect(attempts[1].streamId === attempts[0].streamId).toBe(false);
  expect(attempts[1].deviceId).toBe(mac.deviceId);
  await app.host.send("sessionStatus", { phase: "switching_relay" });
  await app.waitFor("正在尝试中继…");
  await app.host.send("sessionStatus", { phase: "waiting_video", path: "relay", fps: 60 });
  await app.waitFor("正在等待画面…");
  await app.host.send("remoteControl", { type: "path_report", relayed: true, fps: 60 });
  expect(app.shows("正在等待画面…")).toBe(true);
  expect(app.shows("快捷键仅本地")).toBe(true);
  await app.host.send("sessionStatus", { phase: "connected", path: "relay", rttMs: 34 });
  await app.waitFor("中继 34 ms");
  expect(app.shows("快捷键直达")).toBe(true);
  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await app.waitFor("快捷键仅本地");
  await app.host.send("remoteControl", { type: "path_report", rtt_ms: 10 });
  await app.host.send("sessionStatus", { phase: "connected", path: "relay", rttMs: 11 });
  expect(app.shows("对方已锁屏")).toBe(true);
  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.waitFor("中继 11 ms");
  expect(app.shows("快捷键直达")).toBe(true);
  await app.press("断开");
  await app.waitFor("已配对设备");
  expect(app.shows("关闭共享")).toBe(true);
  expect(app.shows(mac.hostName)).toBe(true);
  expect(app.shows("label:Mac 授权码")).toBe(false);
});

test("saved Macs refresh separately from local sharing and remain clickable when status is unavailable", async () => {
  const other = { ...mac, hostId: "mac-work", hostName: "工作 Mac", hostPubkeyB64: "WORK_KEY" };
  const requests: string[] = [];
  const sessions: any[] = [];
  let pairings = 0;
  let issues = 0;
  let work = "offline";
  const app = await open("../App.tsx", {
    platform: "macos", width: 760, height: 520, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify({ ...configured, hosts: [mac, other], sharing: true, online: true,
        screenRecording: true, accessibility: true }),
      "OpenuuAuth.pairedHostStatus": (id: string) => {
        requests.push(id);
        if (id === mac.hostId) return "online";
        if (work === "error") throw new Error(sample);
        return work;
      },
      "OpenuuAuth.pairByCode": () => { pairings++; },
      "OpenuuAuth.newPairingCode": () => { issues++; },
    } },
    host: { params: { platform: "mac_os" }, handlers: {
      "openuu.account.loadLocalState": signedOut,
      "openuu.attachSession": (value: any) => { sessions.push(value); return { ok: true }; },
    } },
  });
  await app.waitFor("离线");
  expect(app.shows("在线")).toBe(true);
  expect(app.shows("可连接")).toBe(true);
  expect(app.shows("label:Mac 授权码")).toBe(false);
  expect(app.layout(mac.hostName)!.y).toBeLessThan(app.layout("添加新设备")!.y);
  await app.wait(12300);
  expect(requests).toEqual([mac.hostId, other.hostId]);
  work = "error";
  await app.wait(3000);
  await app.waitFor("状态未知");
  expect(app.shows("离线")).toBe(false);
  expect(app.texts().join("").includes(sample)).toBe(false);
  await app.setLifecycle("background");
  await app.wait(40000);
  expect(requests.length).toBe(4);
  work = "offline";
  await app.setLifecycle("active");
  await app.waitFor("离线");
  expect(requests.length).toBe(6);
  work = "unexpected";
  await app.wait(15100);
  await app.waitFor("状态未知");
  await app.press(other.hostName);
  await app.waitFor("正在连接…");
  expect(sessions.length).toBe(1);
  expect(sessions[0].hostId).toBe(other.hostId);
  expect(sessions[0].hostPubkeyB64).toBe(other.hostPubkeyB64);
  expect(sessions[0].deviceId).toBe(other.deviceId);
  await app.wait(20000);
  expect(requests.length).toBe(8);
  expect(pairings).toBe(0);
  expect(issues).toBe(0);
});

test("an old server reply cannot overwrite a new profile or keep polling while editing", async () => {
  let current: Awaited<ReturnType<typeof open>>;
  let calls = 0;
  const initial = { ...configured, hosts: [mac] };
  const app = await open("../App.tsx", {
    platform: "macos", width: 760, height: 520, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": JSON.stringify(initial),
      "OpenuuAuth.configureService": JSON.stringify(initial),
      "OpenuuAuth.pairedHostStatus": async () => {
        if (++calls === 1) return "offline";
        if (calls === 2) {
          await current.press("更改");
          await current.wait(20000);
          expect(calls).toBe(2);
          await current.type("label:服务密钥", sample);
          await current.press("连接服务器");
          await current.waitFor("在线");
          return "offline";
        }
        return "online";
      },
    } },
  });
  current = app;
  await app.waitFor("离线");
  await app.press("添加新设备");
  await app.type("label:Mac 授权码", "1234");
  await app.wait(15500);
  expect(calls).toBe(3);
  expect(app.shows("在线")).toBe(true);
  expect(app.shows("离线")).toBe(false);
  expect(app.shows("label:Mac 授权码")).toBe(false);
  await app.press("添加新设备");
  expect(app.value("label:Mac 授权码")).toBe("");
});

test("a pending status read cannot restart sharing or restore an expired code", async () => {
  const now = 1_900_000_000;
  let reads = 0;
  let current: Awaited<ReturnType<typeof open>>;
  let disabledBeforeReply = false;
  const enabled = { ...configured, sharing: true, online: true, screenRecording: true, accessibility: true, code: "00001111", expiresAt: now + 6 };
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680, clock: { time: now * 1000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "HostControl.authorizeOwner": true,
      "OpenuuAuth.newPairingCode": JSON.stringify(enabled),
      "OpenuuAuth.serviceSettings": async () => {
        if (++reads === 1) return JSON.stringify({ ...enabled, code: undefined, expiresAt: undefined });
        // The test driver waits for pending native calls before a step completes.
        // Interleave the user's action while this specific call is still running.
        await current.waitFor("允许新设备");
        expect(current.shows("0000 1111")).toBe(false);
        await current.press("关闭共享");
        await current.waitFor("开启共享");
        disabledBeforeReply = true;
        return JSON.stringify({ ...enabled, expiresAt: now + 60 });
      },
      "OpenuuAuth.setServiceSharing": JSON.stringify(configured),
    } },
  });
  current = app;
  await app.waitFor("允许新设备");
  await app.press("允许新设备");
  await app.waitFor("0000 1111");
  await app.press("更改");
  await app.waitFor("更改服务器或密钥前，请先关闭本机共享");
  await app.wait(9000);
  await app.waitFor("开启共享");
  expect(disabledBeforeReply).toBe(true);
  await app.wait(5000);
  expect(reads).toBe(2);
  expect(app.shows("开启共享")).toBe(true);
  expect(app.shows("0000 1111")).toBe(false);
});
