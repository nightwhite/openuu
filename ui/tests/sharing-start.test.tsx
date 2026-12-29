import { expect, open, test } from "nsh/test";

const signedOut = { signedIn: false, state: null };
const configured = { serverUrl: "https://192.0.2.8:9443", configured: true, hosts: [], sharing: false, online: false };
const sharing = "role:switch[共享这台 Mac]";
type App = Awaited<ReturnType<typeof open>>;

const openHome = (native: Record<string, (...args: never[]) => unknown>) => open("../App.tsx", {
  platform: "macos", width: 900, height: 680, clock: { time: 1_900_000_000_000 },
  modules: { "openuu/native": {
    "RemoteApplication.currentTarget": null,
    "OpenuuAccount.loadLocalState": JSON.stringify(signedOut),
    "OpenuuAuth.serviceSettings": () => JSON.stringify(configured),
    ...native,
  } },
});

test("while the system's prompt is open, the card says what it waits for", async () => {
  let current: App;
  let seen = false;
  const app = await openHome({
    "HostControl.authorizeOwner": async () => {
      // The test driver waits for pending native calls before a step completes.
      await current.waitFor("等待验证…");
      expect(current.shows("text:/系统弹出的验证框/")).toBe(true);
      expect(current.shows("正在打开…")).toBe(false);
      seen = true;
      return false;
    },
  });
  current = app;
  await app.waitFor(sharing);
  await app.press(sharing);
  await app.waitFor("没有通过本机身份验证，共享还没打开");
  expect(seen).toBe(true);
  expect(app.shows("等待验证…")).toBe(false);
  expect(app.shows("text:/系统弹出的验证框/")).toBe(false);
});

test("a background service that will not start says what to do, not to install again", async () => {
  let reason = "";
  const app = await openHome({
    "HostControl.authorizeOwner": () => true,
    "OpenuuAuth.setServiceSharing": () => { throw new Error(reason); },
  });
  await app.waitFor(sharing);
  for (reason of [
    "后台服务没能启动（系统错误 5）。请重启这台 Mac 再试",
    "后台服务没能启动（系统没有响应）。请重启这台 Mac 再试",
    "后台服务没能停下（系统错误 5）。请重启这台 Mac，再打开 OpenUU",
  ]) {
    await app.press(sharing);
    await app.waitFor(reason);
    expect(app.shows("text:/重新安装/")).toBe(false);
  }
});

const shared = { ...configured, sharing: true, online: true, screenRecording: true, accessibility: true };

test("every other prompt of the card says the same, for the code and for SSH", async () => {
  // Allowing SSH asks inside the native call, which fails when nobody is approved.
  for (const [button, method, refuse] of [
    ["显示授权码", "HostControl.authorizeOwner", () => false],
    ["role:switch[允许已配对的 Mac 用 SSH 连接]", "HostControl.setSshAllowed", () => { throw new Error("没有通过本机身份验证"); }],
  ] as const) {
    let current: App;
    let seen = false;
    const app = await openHome({
      "OpenuuAuth.serviceSettings": () => JSON.stringify({ ...shared, ssh: { allowed: false, remoteLogin: true, user: "wang" } }),
      [method]: async () => {
        await current.waitFor("等待验证…");
        expect(current.shows("text:/系统弹出的验证框/")).toBe(true);
        // No code is being made while the question is open.
        expect(current.shows("正在准备授权码…")).toBe(false);
        seen = true;
        return refuse();
      },
    });
    current = app;
    await app.waitFor(button);
    await app.press(button);
    await app.waitFor("text:/没有通过本机身份验证/");
    expect(seen).toBe(true);
    expect(app.shows("等待验证…")).toBe(false);
  }
});
