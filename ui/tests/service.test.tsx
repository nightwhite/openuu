import { signal } from "nsh";
import { expect, open, test } from "nsh/test";
import { applyHomeServerSaved, type HomeService } from "../src/state/homeService";

const signedOut = { signedIn: false, state: null };
const unconfigured = { serverUrl: "", configured: false, hosts: [], sharing: false, online: false };
const serverUrl = "https://192.0.2.8:9443";
const configured = { ...unconfigured, serverUrl, configured: true };
const mac = {
  hostId: "mac-home", hostName: "书房 Mac mini", hostPubkeyB64: "TEST_PUBLIC_KEY",
  fingerprint: "AA-BB-CC", signalUrl: "wss://192.0.2.8:9443/ws", deviceId: "controller-1",
};
const sample = "aB_-".repeat(6);

const code = "label:Mac 授权码";
const sharing = "role:switch[共享这台 Mac]";
const setUp = "role:button[连接服务器]";
const leave = "role:button[断开]";
type App = Awaited<ReturnType<typeof open>>;
/** Lets time pass at once: each timer due meanwhile runs once. */
const skip = (app: App, ms: number) => app.clock!.fastForward(ms);
const shared = (app: App) => app.accessibility(sharing)?.checked === "true";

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
    await app.waitFor(setUp);
    expect(app.shows("第 1 步，共 2 步")).toBe(true);
    expect(app.shows("text:/下一步输入 Mac 上显示的授权码/")).toBe(true);
    for (const label of ["登录账户", "配对新 Mac", "扫码识别", "恢复密钥", code, sharing, "屏幕录制"]) {
      expect(app.shows(label)).toBe(false);
    }
    for (const width of [320, 375]) {
      await app.setViewport(width, 568);
      for (const selector of ["label:服务器地址", "label:服务密钥", setUp]) {
        const rect = app.layout(selector)!;
        expect(rect.x).toBeGreaterThanOrEqual(0);
        expect(rect.x + rect.width).toBeLessThanOrEqual(width);
        expect(rect.y + rect.height).toBeLessThanOrEqual(548);
      }
    }
    await app.setViewport(320, 568);
    await app.type("label:服务器地址", "192.0.2.8:9443");
    await app.type("label:服务密钥", sample);
    await app.press(setUp);
    // The next step is already there: nothing to find or open first.
    await app.waitFor(code);
    expect(app.shows("第 2 步，共 2 步")).toBe(true);
    expect(app.shows("label:服务密钥")).toBe(false);
    expect(app.shows(sharing)).toBe(false);
    const cells = app.layout(code)!;
    expect(cells.x + cells.width).toBeLessThanOrEqual(320);
    await app.type(code, "001234");
    await app.wait(500);
    expect(pairCalls).toEqual([]);
    // The last digit connects: there is no button to press.
    await app.paste(code, { text: "0012 3456" });
    await app.waitFor(leave);
    await app.press(leave);
    await app.waitFor("可以控制的 Mac");
    await app.waitFor("在线");
    expect(app.shows(mac.hostName)).toBe(true);
    expect(app.shows(code)).toBe(false);
    const device = app.layout(`role:button[${mac.hostName}]`)!;
    expect(device.x + device.width).toBeLessThanOrEqual(320);
    expect(device.height).toBeGreaterThanOrEqual(44);
    await app.press(mac.hostName);
    await app.waitFor(leave);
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
  await app.waitFor(setUp);
  await app.type("label:服务密钥", sample);
  for (const url of ["http://192.0.2.8", "https://user@example.org", `${serverUrl}/other`, `${serverUrl}?a=1`, `${serverUrl}#x`]) {
    await app.type("label:服务器地址", url);
    await app.press(setUp);
    await app.waitFor("text:/请填写 HTTPS/");
    await app.clear("label:服务器地址");
  }
  await app.type("label:服务器地址", serverUrl);
  await app.clear("label:服务密钥");
  await app.type("label:服务密钥", "short");
  await app.press(setUp);
  await app.waitFor("text:/服务密钥需为/");
  expect(calls).toBe(0);
  await app.clear("label:服务密钥");
  for (let i = 1; i <= 2; i++) {
    await app.type("label:服务密钥", sample);
    await app.press(setUp);
    await app.waitFor("连接服务器失败，请检查服务器地址和服务密钥");
    expect(calls).toBe(i);
    expect(app.value("label:服务密钥")).toBe("");
    expect(app.shows(code)).toBe(false);
    expect(app.texts().join("\n").includes(sample)).toBe(false);
    expect(app.texts().join("\n").includes("untrusted diagnostic")).toBe(false);
  }
  await app.type("label:服务密钥", sample);
  await app.submit("label:服务密钥");
  await app.waitFor(code);
  await app.press("设置");
  expect(app.shows(`text:${serverUrl}`)).toBe(true);
  expect(app.shows("查看服务密钥")).toBe(false);
  await app.press("更改服务器");
  expect(app.value("label:服务器地址")).toBe(serverUrl);
  expect(app.value("label:服务密钥")).toBe("");
  await app.press("返回");
  await app.waitFor(`text:${serverUrl}`);
  await app.press("返回");
  await app.waitFor(code);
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
  await app.waitFor(setUp);
  await app.type("label:服务器地址", serverUrl);
  await app.type("label:服务密钥", "12345678");
  await app.press(setUp);
  await app.waitFor("这里要填服务密钥，8 位授权码在下一步填写");
  expect(calls).toBe(0);
  await app.clear("label:服务密钥");
  for (const [, notice] of failures) {
    await app.paste("label:服务密钥", { text: ` ${sample} ` });
    await app.press(setUp);
    await app.waitFor(notice);
    expect(app.value("label:服务密钥")).toBe("");
    expect(app.shows(code)).toBe(false);
    expect(app.texts().join("\n").includes(sample)).toBe(false);
  }
  await app.type("label:服务密钥", sample);
  await app.press(setUp);
  // Both directions are on the page that follows, and neither asks who this Mac is.
  await app.waitFor(code);
  expect(app.shows("第 2 步，共 2 步：输入授权码，或打开下面的共享")).toBe(true);
  expect(app.shows("服务器连上了，但这台 Mac 的共享服务没有响应。控制别的 Mac 不受影响。")).toBe(true);
  expect(shared(app)).toBe(false);
  for (const word of ["屏幕录制", "辅助功能"]) expect(app.shows(word)).toBe(false);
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
        if (codes.length === 2) throw new Error("授权码无效");
        if (codes.length === 3) return JSON.stringify({ ...mac, deviceId: "" });
        if (codes.length === 4) return JSON.stringify({ ...mac, signalUrl: "wss://elsewhere.invalid/ws" });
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
  await app.waitFor(setUp);
  await app.type("label:服务器地址", mac.signalUrl);
  await app.type("label:服务密钥", sample);
  await app.press(setUp);
  await app.waitFor(code);
  await app.paste(code, { text: "0012 3456" });
  // The server was busy: the code still counts, so it stays for another try.
  await app.waitFor("尝试次数过多，请稍后再试");
  await app.press("再试一次");
  await app.waitFor("授权码不对或已过期，请在那台 Mac 上重新显示一个");
  expect(app.shows("再试一次")).toBe(false);
  for (let i = 0; i < 2; i++) {
    await app.paste(code, { text: "0012 3456" });
    await app.waitFor("没能确认这台 Mac 的身份，请重新显示一个授权码再试");
    expect(sessions.length).toBe(0);
  }
  await app.paste(code, { text: "0012 3456" });
  await app.waitFor(leave);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.waitFor("可以操作");
  expect(codes).toEqual(Array(5).fill("00123456"));
  expect(sessions.length).toBe(1);
  expect(sessions[0].deviceId).toBe(mac.deviceId);
  expect(sessions[0].hostPubkeyB64).toBe(mac.hostPubkeyB64);
  expect(JSON.parse(sessions[0].viewportJson).virtual_display).toBe(false);
  expect("serviceKey" in sessions[0]).toBe(false);
});

test("one approval turns sharing on and shows the first code; everything after that is asked for", async () => {
  const now = 1_900_000_000;
  let allowed = false;
  let reads = 0;
  let devices: unknown[] = [];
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
      "HostControl.listTrustedDevices": () => JSON.stringify(devices),
      "HostControl.revokeDevice": (id: string) => {
        actions.push(id);
        devices = [{ device_id: "dev-1", name: "家里的 iPad", platform: "ipad_os", revoked: true }];
        return true;
      },
    } },
  });
  await app.waitFor(sharing);
  // Off: nothing is asked for and nothing is polled.
  await skip(app, 5000);
  expect(reads).toBe(1);
  expect(app.shows("屏幕录制")).toBe(false);
  await app.press(sharing);
  await app.waitFor("没有通过本机身份验证，共享还没打开");
  expect(actions).toEqual(["owner"]);
  expect(shared(app)).toBe(false);
  allowed = true;
  await app.press(sharing);
  await app.waitFor("还差 2 项权限");
  expect(shared(app)).toBe(true);
  expect(actions).toEqual(["owner", "owner", "enable"]);
  expect(app.shows("显示授权码")).toBe(false);
  expect(app.shows("0000 1111")).toBe(false);
  // One permission at a time, one button on the page.
  expect(app.shows("label:去开启辅助功能")).toBe(false);
  await app.press("label:去开启屏幕录制");
  state = { ...online, code: undefined, expiresAt: undefined, accessibility: false };
  await app.wait(4100);
  await app.waitFor("还差 1 项权限");
  expect(app.shows("label:去开启屏幕录制")).toBe(false);
  await app.press("label:去开启辅助功能");
  expect(actions.slice(-2)).toEqual(["screen", "ax"]);
  state = { ...online, code: undefined, expiresAt: undefined };
  await app.wait(4100);
  await app.waitFor("2222 3333");
  expect(actions.slice(-2)).toEqual(["ax", "renew"]);
  expect(actions.filter(a => a === "owner").length).toBe(2);
  expect(app.shows("text:/后失效，只能用一次/")).toBe(true);

  await app.setLifecycle("background");
  const paused = reads;
  await skip(app, 10000);
  expect(reads).toBe(paused);
  await app.setLifecycle("active");
  state = { ...online, code: undefined, expiresAt: undefined };
  await app.wait(4100);
  await app.waitFor("显示授权码");
  expect(app.shows("2222 3333")).toBe(false);
  expect(actions.filter(a => a === "renew").length).toBe(1);
  allowed = false;
  await app.press("显示授权码");
  await app.waitFor("没有通过本机身份验证");
  expect(actions.filter(a => a === "renew").length).toBe(1);
  allowed = true;
  await app.press("显示授权码");
  await app.waitFor("2222 3333");
  expect(actions.slice(-2)).toEqual(["owner", "renew"]);
  await app.press("收起授权码");
  expect(app.shows("2222 3333")).toBe(false);

  devices = [{ device_id: "dev-1", name: "家里的 iPad", platform: "ipad_os", created_at: now, revoked: false }];
  await app.press("允许控制这台 Mac 的设备");
  await app.waitFor("家里的 iPad");
  expect(app.shows("text:/^iPad，2030 年 3 月 1[78] 日添加$/")).toBe(true);
  const away = reads;
  await skip(app, 5000);
  expect(reads).toBe(away);
  await app.press("label:移除 家里的 iPad");
  await app.waitFor("text:/还没有设备/");
  expect(actions.slice(-2)).toEqual(["owner", "dev-1"]);
  // A code this screen did not ask for stays hidden.
  state = { ...online, expiresAt: now + 100 };
  await app.press("返回");
  await app.waitFor("显示授权码");
  expect(app.shows("0000 1111")).toBe(false);

  const keepsRunning = "关掉窗口后，其他设备仍能连接。关闭共享后，后台程序会一起退出。";
  expect(app.shows(keepsRunning)).toBe(true);

  await app.press("设置");
  expect(app.enabled("role:button[更改服务器]")).toBe(false);
  await app.press("查看服务密钥");
  expect(actions.at(-1)).toBe("nativeKeyDialog");
  expect(app.texts().join("\n").includes(sample)).toBe(false);
  await app.press("返回");
  await app.press(sharing);
  await app.waitFor("text:/只用它控制别的 Mac，不用打开/");
  expect(shared(app)).toBe(false);
  expect(app.shows(keepsRunning)).toBe(false);
  expect(app.shows("显示授权码")).toBe(false);
  const stopped = reads;
  await skip(app, 5000);
  expect(reads).toBe(stopped);
  expect(actions.at(-1)).toBe("disable");
  // The list opens without the background service, which ended with sharing.
  devices = [{ device_id: "dev-2", name: "另一台 iPad", platform: "ipad_os", revoked: false }];
  await app.press("允许控制这台 Mac 的设备");
  await app.waitFor("另一台 iPad");
  expect(shared(app)).toBe(false);
  await app.press("返回");
  await app.waitFor("text:/只用它控制别的 Mac，不用打开/");
});

for (const change of ["locked", "late", "paired"]) {
  test(`the first code waits to be asked for again: ${change}`, async () => {
    const now = 1_900_000_000;
    let renewals = 0;
    const waiting = { ...configured, sharing: true, online: true, screenRecording: false, accessibility: true };
    let state: typeof waiting & { screenLocked?: boolean } | typeof configured = configured;
    const app = await open("../App.tsx", {
      platform: "macos", width: 760, height: 520, clock: { time: now * 1000 },
      modules: { "openuu/native": {
        "RemoteApplication.currentTarget": null,
        "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
        "HostControl.authorizeOwner": true,
        "HostControl.listTrustedDevices": JSON.stringify(change === "paired" ? [{ device_id: "a", name: "iPad", revoked: false }] : []),
        "OpenuuAuth.serviceSettings": () => JSON.stringify(state),
        "OpenuuAuth.setServiceSharing": () => { state = waiting; return JSON.stringify(state); },
        "OpenuuAuth.newPairingCode": () => { renewals++; return JSON.stringify({ ...waiting, screenRecording: true, code: "22223333", expiresAt: now + 60 }); },
      } },
    });
    await app.waitFor(sharing);
    await app.press(sharing);
    await app.waitFor("还差 1 项权限");
    if (change === "locked") {
      state = { ...waiting, screenLocked: true };
      await app.wait(4100);
      await app.waitFor("已锁屏");
    }
    if (change === "late") await app.clock!.fastForward(11 * 60_000);
    state = { ...waiting, screenRecording: true };
    await app.wait(4100);
    await app.waitFor("显示授权码");
    expect(renewals).toBe(0);
  });
}

test("the code input is closed while another action runs so a code typed there cannot be lost", async () => {
  let current: App;
  let disabledWhileOpening = "";
  const paired: unknown[] = [];
  const sessions: unknown[] = [];
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "HostControl.authorizeOwner": true,
      "OpenuuAuth.serviceSettings": () => JSON.stringify({ ...configured, sharing: false, screenRecording: false, accessibility: true }),
      "OpenuuAuth.setServiceSharing": async () => {
        // The driver waits for native calls before a step completes, so look while this one is still running.
        await current.waitFor("正在打开…");
        disabledWhileOpening = String(current.accessibility(code)?.disabled);
        // Sharing did not turn on, so the action ends with an error and the input comes back.
        return JSON.stringify({ ...configured, sharing: false });
      },
      "OpenuuAuth.pairByCode": (value: unknown) => { paired.push(value); return JSON.stringify(mac); },
    } },
    host: {
      params: { platform: "mac_os" },
      handlers: {
        "openuu.attachSession": (value: unknown) => { sessions.push(value); return { ok: true }; },
      },
    },
  });
  current = app;
  await app.waitFor(code);
  await app.press(sharing);
  await app.waitFor("共享状态没有变，请再试一次");
  expect(disabledWhileOpening).toBe("true");
  expect(String(app.accessibility(code)?.disabled)).not.toBe("true");
  expect(paired).toEqual([]);
  await app.paste(code, { text: "87654321" });
  await app.waitFor(leave);
  expect(paired).toEqual(["87654321"]);
  expect(sessions.length).toBe(1);
});

test("sharing from the wrong copy of the app says so instead of blaming permissions", async () => {
  const reasons = ["OpenUU 需要安装到「应用程序」才能共享这台 Mac", "请打开 OpenUU 来共享这台 Mac", "这是 Intel 版 OpenUU，这台 Mac 请用苹果芯片版"];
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
  await app.waitFor(sharing);
  for (reason of reasons) {
    await app.press(sharing);
    await app.waitFor(reason);
    expect(shared(app)).toBe(false);
  }
});

test("a shared Mac says where to allow the local network, during setup and afterwards", async () => {
  let state: typeof configured & { screenRecording?: boolean; accessibility?: boolean } = configured;
  const app = await open("../App.tsx", {
    platform: "macos", width: 480, height: 690, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(state),
      "HostControl.authorizeOwner": true,
      "OpenuuAuth.setServiceSharing": () => {
        state = { ...configured, sharing: true, online: true, screenRecording: false, accessibility: false };
        return JSON.stringify(state);
      },
    } },
  });
  // macOS has no way to read this permission, so the place is named whether or not it was refused.
  const where = "text:/系统设置 › 隐私与安全性 › 本地网络/";
  await app.waitFor(sharing);
  expect(app.shows(where)).toBe(false);
  await app.press(sharing);
  await app.waitFor("label:去开启屏幕录制");
  expect(app.shows(where)).toBe(true);
  state.screenRecording = true;
  state.accessibility = true;
  await app.wait(4100);
  await app.waitFor("可以被控制");
  expect(app.shows(where)).toBe(true);
  // A private server on the same network stays out of reach until the permission is given.
  state.online = false;
  await app.wait(4100);
  await app.waitFor("正在上线…");
  expect(app.shows(where)).toBe(true);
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
  const record = "label:去开启屏幕录制";
  const control = "label:去开启辅助功能";
  await app.waitFor(record);
  expect(app.shows(control)).toBe(false);
  const fallback = "text:/^没能打开系统设置。/";
  expect(app.shows(fallback)).toBe(false);
  expect(app.shows("显示授权码")).toBe(false);
  await app.press(record);
  await app.waitFor(fallback);
  // The switch may look on for an older copy, so the same button registers this one again.
  expect(app.shows("text:/再点一次「去开启」/")).toBe(true);
  expect(app.enabled(record)).toBe(true);
  await app.press("在访达中显示 OpenUU");
  expect(app.shows(fallback)).toBe(false);
  await app.setLifecycle("background");
  state.screenRecording = true;
  state.accessibility = false;
  await skip(app, 5000);
  await app.setLifecycle("active");
  await app.waitFor(control);
  expect(app.shows(record)).toBe(false);
  state.accessibility = true;
  await app.wait(4100);
  await app.waitFor("可以被控制");
  expect(app.shows("显示授权码")).toBe(true);
  for (const word of ["屏幕录制", "辅助功能", "在访达中显示 OpenUU"]) expect(app.shows(word)).toBe(false);
  state.screenRecording = false;
  await app.wait(4100);
  await app.waitFor(record);
  expect(app.shows(control)).toBe(false);
});

test("a Mac that has to be installed first says so, and the settings button shows that something is happening", async () => {
  const wanted = "OpenUU 需要安装到「应用程序」才能共享这台 Mac";
  let state: typeof configured & { screenRecording?: boolean; accessibility?: boolean } = configured;
  let installed = false;
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "HostControl.authorizeOwner": true,
      "HostControl.listTrustedDevices": "[]",
      "OpenuuAuth.serviceSettings": () => JSON.stringify(state),
      "OpenuuAuth.setServiceSharing": () => {
        if (!installed) throw new Error(wanted);
        state = { ...configured, sharing: true, online: true, screenRecording: false, accessibility: false };
        return JSON.stringify(state);
      },
      "OpenuuAuth.openPrivacyPane": true,
    } },
  });
  await app.waitFor(sharing);
  await app.press(sharing);
  await app.waitFor(wanted);
  expect(shared(app)).toBe(false);
  installed = true;
  await app.press(sharing);

  const record = "label:去开启屏幕录制";
  await app.waitFor(record);
  expect(app.shows(wanted)).toBe(false);
  await app.press(record);
  expect(app.shows("正在打开…")).toBe(true);
  expect(app.enabled("label:正在打开系统设置")).toBe(false);
  // System Settings came to the front.
  await app.setLifecycle("inactive");
  await app.setLifecycle("active");
  expect(app.enabled(record)).toBe(true);
  // This time it never does.
  await app.press(record);
  expect(app.shows("正在打开…")).toBe(true);
  await skip(app, 10_000);
  await app.waitFor(record);
  expect(app.enabled(record)).toBe(true);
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
  const own = "这是这台 Mac 自己的授权码，请在另一台设备上输入";
  await app.waitFor("显示授权码");
  expect(app.shows("0000 1111")).toBe(false);
  // A Mac that is only controlled is not asked for a code.
  expect(app.shows(code)).toBe(false);
  const devices = app.layout("可以控制的 Mac")!;
  const card = app.layout("共享这台 Mac")!;
  expect(card.y).toBeGreaterThan(devices.y + devices.height);
  expect(card.x + card.width).toBeLessThanOrEqual(900);
  await app.press("显示授权码");
  await app.waitFor("正在准备授权码…");
  expect(app.shows("0000 1111")).toBe(false);
  profile.publishing = false;
  await app.wait(800);
  await app.waitFor("0000 1111");
  await app.press("添加 Mac");
  expect(app.shows("0000 1111")).toBe(false);
  await app.paste(code, { text: "0000 1111" });
  await app.waitFor(own);
  expect(requests).toBe(0);
  expect(app.shows("再试一次")).toBe(false);
  await app.press("返回");
  await app.waitFor("显示授权码");
  expect(app.shows("0000 1111")).toBe(false);
  await app.press("显示授权码");
  profile.publishing = false;
  await app.wait(800);
  await app.waitFor("0000 1111");
  profile.screenLocked = true;
  await app.wait(4100);
  await app.waitFor("已锁屏");
  expect(app.shows("0000 1111")).toBe(false);
  expect(app.shows("显示授权码")).toBe(false);
  profile.screenLocked = false; profile.online = false;
  await app.wait(4100);
  await app.waitFor("正在上线…");
  expect(app.shows("0000 1111")).toBe(false);
  profile.online = true; profile.controlling = true;
  await app.wait(1600);
  await app.waitFor("正在被控制");
  expect(shared(app)).toBe(true);
  expect(app.shows("0000 1111")).toBe(false);
  // Newly issued local code, before the next settings refresh.
  await app.press("添加 Mac");
  profile.code = "22223333";
  await app.paste(code, { text: "2222 3333" });
  await app.waitFor(own);
  expect(requests).toBe(1);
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
  expect(app.shows(code)).toBe(false);
  await app.press(mac.hostName);
  await app.waitFor("正在连接…");
  expect(app.shows("text:/ ms$/")).toBe(false);
  await app.host.send("sessionStatus", { phase: "failed", reason: "对方已离线" });
  await app.waitFor("已断开");
  await app.host.send("remoteControl", { type: "path_report", rtt_ms: 9 });
  expect(app.shows("可以操作")).toBe(false);
  await app.press("重新连接");
  await app.waitFor("正在连接…");
  expect(attempts.length).toBe(2);
  expect(attempts[1].streamId === attempts[0].streamId).toBe(false);
  expect(attempts[1].deviceId).toBe(mac.deviceId);
  await app.host.send("sessionStatus", { phase: "switching_relay" });
  await app.waitFor("正在改走中转…");
  await app.host.send("sessionStatus", { phase: "waiting_video", path: "relay", fps: 60 });
  await app.waitFor("正在等画面…");
  await app.host.send("remoteControl", { type: "path_report", relayed: true, fps: 60 });
  expect(app.shows("正在等画面…")).toBe(true);
  expect(app.shows("可以操作")).toBe(false);
  await app.host.send("sessionStatus", { phase: "connected", path: "relay", rttMs: 34 });
  await app.waitFor("中转 34 ms");
  expect(app.shows("可以操作")).toBe(true);
  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await app.waitFor("只能看");
  await app.host.send("remoteControl", { type: "path_report", rtt_ms: 10 });
  await app.host.send("sessionStatus", { phase: "connected", path: "relay", rttMs: 11 });
  expect(app.shows("只能看")).toBe(true);
  expect(app.shows("可以操作")).toBe(false);
  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.waitFor("中转 11 ms");
  expect(app.shows("可以操作")).toBe(true);
  await app.press(leave);
  await app.waitFor("可以控制的 Mac");
  expect(shared(app)).toBe(true);
  expect(app.shows(mac.hostName)).toBe(true);
  // The row keeps the route the last session took.
  expect(app.shows("上次中转")).toBe(true);
  expect(app.shows(code)).toBe(false);
});

test("trying again keeps where the shortcuts go, and a new visit starts by sending them over", async () => {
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
      "openuu.attachSession": { ok: true }, "openuu.disconnectSession": { ok: true },
      "openuu.sendControl": { ok: true }, "openuu.focusIme": { ok: true },
    } },
  });
  const over = "role:button[快捷键发给对方]";
  const here = "role:button[快捷键留在本机]";
  const connected = async () => {
    await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
    await app.waitFor("可以操作");
  };
  const again = async () => {
    await app.host.send("sessionStatus", { phase: "failed", reason: "连接已中断，请重新连接" });
    await app.waitFor("已断开");
    // Nothing goes over while there is no session, whatever was chosen.
    expect(app.shows(here)).toBe(true);
    expect(app.enabled(here)).toBe(false);
    await app.press("重新连接");
    await connected();
  };
  await app.waitFor("在线");
  await app.press(mac.hostName);
  await connected();
  expect(app.shows(over)).toBe(true);
  await app.press(over);
  await again();
  expect(app.shows(here)).toBe(true);
  await app.press(here);
  await again();
  expect(app.shows(over)).toBe(true);

  await app.press(over);
  await app.press(leave);
  await app.waitFor("可以控制的 Mac");
  await app.press(mac.hostName);
  await connected();
  expect(app.shows(over)).toBe(true);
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
  expect(app.shows("可以被控制")).toBe(true);
  expect(app.shows(code)).toBe(false);
  expect(app.layout(mac.hostName)!.y).toBeLessThan(app.layout("添加 Mac")!.y);
  await app.wait(12300);
  expect(requests).toEqual([mac.hostId, other.hostId]);
  work = "error";
  await app.wait(3000);
  await app.waitFor("状态未知");
  expect(app.shows("离线")).toBe(false);
  expect(app.texts().join("").includes(sample)).toBe(false);
  await app.setLifecycle("background");
  await skip(app, 40000);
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
  await skip(app, 20000);
  expect(requests.length).toBe(8);
  expect(pairings).toBe(0);
  expect(issues).toBe(0);
});

test("a long list puts the Mac used last first, can be searched and tells equal names apart", async () => {
  const names = ["Mac", "Mac", ...Array.from({ length: 8 }, (_, i) => `机房 ${i + 1}`)];
  const hosts = names.map((hostName, i) => ({ ...mac, hostId: `mac-${i}`, hostName, fingerprint: `F${i}-00-00` }));
  const app = await open("../App.tsx", {
    width: 390, height: 844, storage: { "openuu.prefs": JSON.stringify({ macs: { "mac-9": { at: 5, path: "direct" } } }) },
    host: { params: { platform: "ios" }, handlers: {
      "openuu.account.loadLocalState": signedOut,
      "openuu.serviceSettings": { ...configured, hosts },
      "openuu.pairedHostStatus": "online",
    } },
  });
  await app.waitFor("上次直连");
  expect(app.layout("机房 8")!.y).toBeLessThan(app.layout("Mac >> nth=0")!.y);
  expect(app.shows("F0-00-00")).toBe(true);
  expect(app.shows("F9-00-00")).toBe(false);
  await app.type("label:查找 Mac", "机房 3");
  expect(app.shows("机房 3")).toBe(true);
  expect(app.shows("机房 8")).toBe(false);
  await app.type("label:查找 Mac", "x");
  expect(app.shows("没有叫这个名字的 Mac")).toBe(true);
});

test("an old server reply cannot overwrite a new profile or keep polling while editing", async () => {
  let current: App;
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
          await current.press("设置");
          await current.press("更改服务器");
          await current.wait(20000);
          expect(calls).toBe(2);
          await current.type("label:服务密钥", sample);
          await current.press(setUp);
          await current.waitFor("在线");
          return "offline";
        }
        return "online";
      },
    } },
  });
  current = app;
  await app.waitFor("离线");
  await app.wait(15500);
  expect(calls).toBe(3);
  expect(app.shows("在线")).toBe(true);
  expect(app.shows("离线")).toBe(false);
});

test("a pending status read cannot restart sharing or restore an expired code", async () => {
  const now = 1_900_000_000;
  let reads = 0;
  let current: App;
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
        await current.waitFor("显示授权码");
        expect(current.shows("0000 1111")).toBe(false);
        await current.press(sharing);
        await current.waitFor("text:/只用它控制别的 Mac，不用打开/");
        disabledBeforeReply = true;
        return JSON.stringify({ ...enabled, expiresAt: now + 60 });
      },
      "OpenuuAuth.setServiceSharing": JSON.stringify(configured),
    } },
  });
  current = app;
  await app.waitFor("显示授权码");
  await app.press("显示授权码");
  await app.waitFor("0000 1111");
  await app.wait(9000);
  await app.waitFor("text:/只用它控制别的 Mac，不用打开/");
  expect(disabledBeforeReply).toBe(true);
  await skip(app, 5000);
  expect(reads).toBe(2);
  expect(shared(app)).toBe(false);
  expect(app.shows("0000 1111")).toBe(false);
});

test("the sharing status badge changes color when the state changes without leaving the card", async () => {
  const state: typeof configured & { screenRecording?: boolean; accessibility?: boolean } = {
    ...configured, sharing: true, online: true, screenRecording: false, accessibility: false,
  };
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680, clock: { time: 1_900_000_000_000 },
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(state),
    } },
  });
  await app.waitFor("还差 2 项权限");
  const warnColor = app.spanStyle("text:还差 2 项权限")?.color;
  state.screenRecording = true;
  state.accessibility = true;
  await app.wait(4100);
  await app.waitFor("可以被控制");
  const readyColor = app.spanStyle("text:可以被控制")?.color;
  expect(warnColor).toBeTruthy();
  expect(readyColor).toBeTruthy();
  expect(readyColor).not.toBe(warnColor);
});

test("going back while changing the server still applies the saved server in the app", async () => {
  const newOrigin = "https://192.0.2.99:9443";
  let state = { ...configured };
  let current: App;
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(state),
      "OpenuuAuth.configureService": async () => {
        await current.press("返回");
        state = { ...configured, serverUrl: newOrigin, hosts: [] };
        return JSON.stringify(state);
      },
    } },
  });
  current = app;
  await app.waitFor("设置");
  await app.press("设置");
  await app.waitFor("更改服务器");
  await app.press("更改服务器");
  await app.waitFor("label:服务器地址");
  await app.clear("label:服务器地址");
  await app.type("label:服务器地址", newOrigin);
  await app.type("label:服务密钥", sample);
  await app.press("连接服务器");
  await app.waitFor(`text:${newOrigin}`);
  expect(app.shows("更改服务器")).toBe(true);
  expect(app.shows(`text:${serverUrl}`)).toBe(false);
});

test("going back from Add Mac while a code is checked never opens a session afterwards", async () => {
  let current: App;
  const sessions: unknown[] = [];
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify({ ...configured, hosts: [mac] }),
      "OpenuuAuth.pairByCode": async () => {
        await current.press("返回");
        return JSON.stringify(mac);
      },
    } },
    host: {
      params: { platform: "mac_os" },
      handlers: {
        "openuu.attachSession": (value: unknown) => { sessions.push(value); return { ok: true }; },
      },
    },
  });
  current = app;
  await app.waitFor("添加 Mac");
  await app.press("添加 Mac");
  await app.waitFor(code);
  await app.paste(code, { text: "87654321" });
  await app.waitFor(mac.hostName);
  await app.wait(50);
  expect(sessions.length).toBe(0);
  expect(app.shows(leave)).toBe(false);
});

test("a failed device reload after removing a device never keeps stale removable rows on screen", async () => {
  let reads = 0;
  const devices = [
    { device_id: "dev-1", name: "家里的 iPad", platform: "ipad_os", created_at: 1_700_000_000, revoked: false },
    { device_id: "dev-2", name: "另一台 iPad", platform: "ipad_os", created_at: 1_700_000_100, revoked: false },
  ];
  const app = await open("../App.tsx", {
    platform: "macos", width: 900, height: 680,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(configured),
      "HostControl.authorizeOwner": () => true,
      "HostControl.revokeDevice": () => true,
      "HostControl.listTrustedDevices": () => {
        reads += 1;
        if (reads === 1) return JSON.stringify(devices);
        throw new Error("read failed");
      },
    } },
  });
  await app.waitFor("允许控制这台 Mac 的设备");
  await app.press("允许控制这台 Mac 的设备");
  await app.waitFor("家里的 iPad");
  await app.press("label:移除 家里的 iPad");
  await app.waitFor("没能读取设备列表，请再试一次。");
  expect(app.shows("家里的 iPad")).toBe(false);
  expect(app.shows("另一台 iPad")).toBe(false);
  expect(app.shows("label:移除 另一台 iPad")).toBe(false);
});

test("a server save finishing after ServiceScreen unmounts touches none of its local signals", async () => {
  await open("../App.tsx", {
    platform: "macos", width: 900, height: 680,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
      "OpenuuAuth.serviceSettings": () => JSON.stringify(unconfigured),
    } },
  });
  let disposed = false;
  let applies = 0, serverReads = 0, homeGos = 0;
  const hs: HomeService = {
    isDisposed: () => disposed,
    lastUpdate: () => 0,
    service: {
      mac: false,
      settings: signal(unconfigured),
      pending: signal(""),
      apply: () => { applies += 1; },
      run: async () => {},
    },
  };
  const onServer = () => { serverReads += 1; return true; };
  const goHome = () => { homeGos += 1; };
  disposed = true;
  applyHomeServerSaved(hs, configured, onServer, goHome);
  expect({ applies, serverReads, homeGos }).toEqual({ applies: 0, serverReads: 0, homeGos: 0 });

  disposed = false;
  applyHomeServerSaved(hs, configured, onServer, goHome);
  expect({ applies, serverReads, homeGos }).toEqual({ applies: 1, serverReads: 1, homeGos: 1 });

  applyHomeServerSaved(hs, configured, () => false, goHome);
  expect(applies).toBe(2);
  expect(homeGos).toBe(1);
});

const sshSwitch = "role:switch[允许已配对的 Mac 用 SSH 连接]";

test("SSH beside a Mac gives the command that reaches it, ready to copy", async () => {
  const asked: string[] = [];
  let refuse = false;
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify({ ...configured, hosts: [mac] }),
      "OpenuuAuth.pairedHostStatus": "online",
      "HostControl.sshTo": (id: string) => {
        asked.push(id);
        if (refuse) throw new Error("设备网络没有启动");
        return JSON.stringify({ command: "ssh -p 42001 -o HostKeyAlias=openuu-abc 用户名@127.0.0.1" });
      },
    } },
    host: { params: { platform: "mac_os" }, handlers: { "openuu.account.loadLocalState": signedOut } },
  });
  await app.waitFor(mac.hostName);
  const ssh = `role:button[SSH 连接 ${mac.hostName}]`;
  await app.press(ssh);
  await app.waitFor("text:/ssh -p 42001/");
  expect(asked).toEqual([mac.hostId]);
  await app.press("复制命令");
  expect(app.clipboard()).toContain("ssh -p 42001");
  refuse = true;
  await app.press(ssh);
  await app.waitFor("设备网络没有启动");
});

test("SSH says why there is no way, offers the one out of a removal, and owns up to a failed copy", async () => {
  let refusal = "OpenUU 需要安装到「应用程序」才能共享这台 Mac";
  const allowed: string[] = [];
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620,
    modules: {
      nsh: { "Clipboard.writeText": async () => "failed" },
      "openuu/native": {
        "RemoteApplication.currentTarget": null,
        "OpenuuAuth.serviceSettings": JSON.stringify({ ...configured, hosts: [mac] }),
        "OpenuuAuth.pairedHostStatus": "online",
        "HostControl.sshTo": () => { throw new Error(refusal); },
        "HostControl.allowSshTo": (id: string) => {
          allowed.push(id);
          return JSON.stringify({ command: "ssh -p 42002 用户名@127.0.0.1" });
        },
      },
    },
    host: { params: { platform: "mac_os" }, handlers: { "openuu.account.loadLocalState": signedOut } },
  });
  await app.waitFor(mac.hostName);
  const ssh = `role:button[SSH 连接 ${mac.hostName}]`;
  await app.press(ssh);
  // What no restart would fix is said as it is.
  await app.waitFor(refusal);
  refusal = "「应用程序」里有另一款同名的 OpenUU，请先给它改名";
  await app.press(ssh);
  await app.waitFor(refusal);
  expect(app.shows("重新允许")).toBe(false);
  refusal = "这台 Mac 在本机被移除过授权";
  await app.press(ssh);
  await app.waitFor("重新允许");
  await app.press("重新允许");
  await app.waitFor("text:/ssh -p 42002/");
  expect(allowed).toEqual([mac.hostId]);
  expect(app.shows("重新允许")).toBe(false);
  await app.press("复制命令");
  await app.waitFor("没能复制，请手动选中命令复制");
  expect(app.shows("已复制")).toBe(false);
});

test("why the background service did not start is said in words, never as its diagnostics", async () => {
  let refusal = "";
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620,
    modules: {
      "openuu/native": {
        "RemoteApplication.currentTarget": null,
        "OpenuuAuth.serviceSettings": JSON.stringify({ ...configured, hosts: [mac] }),
        "OpenuuAuth.pairedHostStatus": "online",
        "HostControl.sshTo": () => { throw new Error(refusal); },
      },
    },
    host: { params: { platform: "mac_os" }, handlers: { "openuu.account.loadLocalState": signedOut } },
  });
  await app.waitFor(mac.hostName);
  // A path or a code in it is no pairing code that is wrong.
  for (const raw of [
    "未找到 openuu-hostd 可执行文件：/Users/someone/Applications/openuu.app/Contents/MacOS/openuu-hostd",
    "launchctl 执行失败（5）：Bootstrap failed: 401",
    "LaunchAgent install failed",
    "本机共享服务尚未启动",
    "共享服务响应无效",
  ]) {
    refusal = raw;
    await app.press(`role:button[SSH 连接 ${mac.hostName}]`);
    await app.waitFor("本机后台服务没能启动，请重新安装 OpenUU 后再试");
    expect(app.texts().some((text) => text.includes("授权码") || text.includes("服务密钥无效"))).toBe(false);
    await app.press("收起");
  }
});

test("a copy that fails no longer says that it was made", async () => {
  const results = ["written", "failed"];
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620,
    modules: {
      nsh: { "Clipboard.writeText": async () => results.shift() },
      "openuu/native": {
        "RemoteApplication.currentTarget": null,
        "OpenuuAuth.serviceSettings": JSON.stringify({ ...configured, hosts: [mac] }),
        "OpenuuAuth.pairedHostStatus": "online",
        "HostControl.sshTo": JSON.stringify({ command: "ssh -p 42001 用户名@127.0.0.1" }),
      },
    },
    host: { params: { platform: "mac_os" }, handlers: { "openuu.account.loadLocalState": signedOut } },
  });
  await app.waitFor(mac.hostName);
  await app.press(`role:button[SSH 连接 ${mac.hostName}]`);
  await app.waitFor("复制命令");
  await app.press("复制命令");
  await app.waitFor("已复制");
  await app.press("已复制");
  await app.waitFor("没能复制，请手动选中命令复制");
  expect(app.shows("已复制")).toBe(false);
});

test("a shared Mac lets paired Macs in over SSH and says what else that needs", async () => {
  let ssh = { allowed: false, remoteLogin: false, user: "wang" };
  let opened = 0;
  const shared = { ...configured, sharing: true, online: true, screenRecording: true, accessibility: true };
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 900, clock: {},
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": () => JSON.stringify({ ...shared, ssh }),
      "HostControl.setSshAllowed": (on: boolean) => { ssh = { ...ssh, allowed: on }; return true; },
      "HostControl.openSharingSettings": () => { opened++; return true; },
    } },
    host: { params: { platform: "mac_os" }, handlers: { "openuu.account.loadLocalState": signedOut } },
  });
  await app.waitFor(sshSwitch);
  expect(app.accessibility(sshSwitch)?.checked).toBe("false");
  expect(app.shows("打开共享设置")).toBe(false);
  await app.press(sshSwitch);
  await app.waitFor("打开共享设置");
  await app.press("打开共享设置");
  expect(opened).toBe(1);
  // Turned on in System Settings meanwhile: it is noticed.
  ssh = { ...ssh, remoteLogin: true };
  await app.wait(4100);
  await app.waitFor("text:/登录名是 wang/");
  expect(app.shows("打开共享设置")).toBe(false);
});

test("SSH is at hand during a session, for the Mac on screen", async () => {
  const asked: string[] = [];
  const local = { ...configured, sharing: true, online: true, screenRecording: true, accessibility: true, hosts: [mac] };
  const app = await open("../App.tsx", {
    platform: "macos", width: 760, height: 520,
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify(local),
      "OpenuuAuth.pairedHostStatus": "online",
      "HostControl.sshTo": (id: string) => {
        asked.push(id);
        return JSON.stringify({ command: "ssh -p 42001 -o HostKeyAlias=openuu-abc 用户名@127.0.0.1" });
      },
    } },
    host: { params: { platform: "mac_os" }, handlers: {
      "openuu.account.loadLocalState": signedOut,
      "openuu.attachSession": { ok: true }, "openuu.disconnectSession": { ok: true },
      "openuu.sendControl": { ok: true }, "openuu.focusIme": { ok: true },
    } },
  });
  await app.waitFor("在线");
  await app.press(mac.hostName);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.waitFor("可以操作");
  // The session goes on while the terminal reaches the same Mac.
  await app.press("role:button[SSH]");
  await app.waitFor("text:/ssh -p 42001/");
  expect(asked).toEqual([mac.hostId]);
  await app.press("复制命令");
  expect(app.clipboard()).toContain("ssh -p 42001");
  await app.press("收起");
  expect(app.shows("可以操作")).toBe(true);
});
