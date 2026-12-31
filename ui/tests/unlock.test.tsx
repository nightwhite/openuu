import { expect, open, test } from "nsh/test";

const mac = {
  hostId: "mac-home", hostName: "书房 Mac mini", hostPubkeyB64: "TEST_PUBLIC_KEY",
  fingerprint: "AA-BB-CC", signalUrl: "wss://192.0.2.8:9443/ws", deviceId: "controller-1",
};
const studio = { ...mac, hostId: "mac-studio", hostName: "工作室 Mac", hostPubkeyB64: "STUDIO_KEY", fingerprint: "DD-EE-FF" };
const settings = { serverUrl: "https://192.0.2.8:9443", configured: true, hosts: [mac, studio], sharing: false, online: false };
const windows = {
  deviceId: "windows-1", displayName: "Windows 工作站", platform: "windows", canBeControlled: true, canControl: true, sharingEnabled: true,
  hostPubkeyB64: "host-key", certVersion: 1, deviceCertJson: "host-certificate", online: true, lastSeenAt: 1, isCurrentDevice: false,
};
const secret = "correct horse 电池";
const leave = "role:button[断开]";
const manual = "那台 Mac 已锁屏，输入它的登录密码即可解锁";
const automatic = "那台 Mac 已锁屏，正在自动解锁…";
const unlock = "role:button[自动解锁…]";
const password = "label:登录密码";
const username = "label:登录用户名";
const autoUnlock = "role:switch[锁屏时自动解锁]";
const failed = "自动解锁失败，请检查保存的密码";
const unread = "没能从钥匙串读出保存的密码，这次请手动解锁";
const refusedNote = "text:/上次自动输入两次都没解开/";
const updateFirst = "text:/要先把它更新到最新版本/";
/** From a password to the next try: a Mac was seen to take up to 4 s to check a password and unlock. */
const again = 10_000;
type App = Awaited<ReturnType<typeof open>>;

/** What the Keychain of this Mac does. The real one is never asked. */
function fakeKeychain(items: Record<string, string>) {
  const keychain = { items, reads: [] as string[], asked: 0, refuses: false, denies: false };
  const change = (work: () => void) => {
    if (keychain.refuses) throw new Error("钥匙串没有存取这个密码");
    work();
    return true;
  };
  return { keychain, modules: {
    "HostControl.unlockSecretSaved": (id: string) => id in keychain.items,
    "HostControl.saveUnlockSecret": (id: string, secret: string) => change(() => { keychain.items[id] = secret; }),
    "HostControl.clearUnlockSecret": (id: string) => change(() => { delete keychain.items[id]; }),
  } };
}

/** A session with a paired Mac, from a Mac whose Keychain has the login passwords `saved`. The session
 * hands the password to the Mac: that is the only thing that ever reads it. */
async function connectMac(options: { saved?: Record<string, string>; prefs?: Record<string, unknown> } = {}) {
  const { keychain, modules } = fakeKeychain({ ...options.saved });
  /** `slow`: the password is on its way for a while, and `counted` has the tries that are on record meanwhile. */
  const link = { gone: false, calls: 0, slow: false, counted: [] as (number | undefined)[] };
  const sent: any[] = [];
  const sessions: any[] = [];
  const ssh: unknown[][] = [];
  const way = (user: string) => JSON.stringify({ command: `ssh -p 42001 -o HostKeyAlias=openuu-abc ${user}@127.0.0.1` });
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620, clock: {},
    storage: options.prefs ? { "openuu.prefs": JSON.stringify({ macs: { [mac.hostId]: { at: 1, ...options.prefs } } }) } : {},
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify(settings),
      "OpenuuAuth.pairedHostStatus": "online",
      "HostControl.sshTo": (...args: unknown[]) => { ssh.push(args); return way("用户名"); },
      "HostControl.sshToAs": (...args: unknown[]) => { ssh.push(args); return way(String(args[1])); },
      ...modules,
    } },
    host: {
      params: { platform: "mac_os" },
      handlers: {
        "openuu.account.loadLocalState": { signedIn: false, state: null },
        "openuu.attachSession": (data: unknown) => { sessions.push(data); return { ok: true }; },
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
        "openuu.typeUnlockSecret": async () => {
          link.calls += 1;
          if (link.gone) throw new Error("not typed");
          keychain.asked += 1;
          const kept = keychain.denies ? undefined : keychain.items[mac.hostId];
          if (!kept) return { ok: false };
          keychain.reads.push(mac.hostId);
          sent.push({ type: "unlock", password: kept });
          if (link.slow) {
            await new Promise((written) => setTimeout(written, 50));
            link.counted.push(saved(app).unlockTries);
          }
          return { ok: true };
        },
        "openuu.setClipboardSync": { ok: true },
        "openuu.disconnectSession": { ok: true },
      },
    },
  });
  await app.waitFor(mac.hostName);
  await app.press(mac.hostName);
  await app.waitFor(leave);
  // A Mac from this version says that it takes the password, once its session is up.
  const phase = (phase: string, more: Record<string, unknown> = {}) =>
    app.host.send("sessionStatus", { phase, path: "direct", takesUnlock: true, ...more });
  await phase("connected");
  return { app, sent, sessions, ssh, keychain, link, phase };
}

/** The Mac says that it is locked, with its lock screen in the picture and taking input, or that it was unlocked. */
const lock = (app: App, locked = true, controllable = locked) =>
  app.host.send("remoteControl", { type: "session_locked", locked, controllable });
/** What went to the Mac: a password as it is, a text as it is, a key by its code. */
const keys = (sent: any[]) => sent.flatMap((m) =>
  m.type === "unlock" ? [m.password] : m.type === "text_commit" ? [m.text] : m.type === "key_event" ? [`${m.key_code} ${m.modifiers} ${m.action}`] : []);
const saved = (app: App) => JSON.parse(app.storage()["openuu.prefs"] ?? "{}").macs?.[mac.hostId] ?? {};

test("the saved password goes to the lock screen of a Mac by themselves", async () => {
  const { app, sent, keychain } = await connectMac({ saved: { [mac.hostId]: secret } });
  await app.wait(1_000);
  expect(keys(sent)).toEqual([]);

  await lock(app);
  expect(app.shows(automatic)).toBe(true);
  expect(keys(sent)).toEqual([secret]);
  await lock(app, false);
  await app.clock!.runFor(20_000);
  expect(keys(sent)).toEqual([secret]);
  expect(app.shows(failed)).toBe(false);

  // Locked again, after it was unlocked: it is unlocked again.
  await lock(app);
  expect(keys(sent)).toEqual([secret, secret]);
  expect(keychain.reads).toEqual([mac.hostId, mac.hostId]);
  // A Mac that takes the password is never told to be updated first.
  await app.press(unlock);
  expect(app.shows(updateFirst)).toBe(false);
});

test("the password is typed by the session, and the screen and the storage never hold it", async () => {
  const { app, sent } = await connectMac({ saved: { [mac.hostId]: secret } });
  await lock(app);
  expect(keys(sent)).toEqual([secret]);
  expect(app.texts().join("\n")).not.toContain(secret);
  expect(JSON.stringify(app.storage())).not.toContain(secret);
});

test("a password that does not unlock the Mac is typed twice, and not once more until it is saved again", async () => {
  const { app, sent, phase } = await connectMac({ saved: { [mac.hostId]: "wrong" } });
  await lock(app);
  await app.clock!.runFor(again - 1);
  expect(keys(sent)).toEqual(["wrong"]);
  await app.clock!.runFor(1);
  expect(keys(sent)).toEqual(["wrong", "wrong"]);
  expect(app.shows(automatic)).toBe(true);
  await app.clock!.runFor(again);
  expect(app.shows(failed)).toBe(true);
  expect(app.shows(manual)).toBe(true);
  for (let second = 0; second < 30; second++) {
    await phase("connected", { lockScreen: true });
    await app.clock!.runFor(1_000);
  }
  expect(keys(sent)).toEqual(["wrong", "wrong"]);
  expect(app.shows(failed)).toBe(false);

  // Unlocked and locked anew, still nothing is typed: the person has to save the password again.
  await lock(app, false);
  await lock(app);
  await app.clock!.runFor(3 * again);
  expect(keys(sent)).toEqual(["wrong", "wrong"]);
  expect(saved(app).unlockTries).toBe(2);
});

test("a wrong password is typed twice in all, also when the person unlocks the Mac in between", async () => {
  const { app, sent } = await connectMac({ saved: { [mac.hostId]: "wrong" } });
  await lock(app);
  await app.clock!.runFor(2 * again + 100);
  expect(app.shows(failed)).toBe(true);
  // The person types the right one: that says nothing for the saved one.
  await lock(app, false);
  expect(saved(app).unlockTries).toBe(2);
  for (let times = 0; times < 3; times++) {
    await lock(app);
    await app.clock!.runFor(3 * again);
    await lock(app, false);
  }
  expect(keys(sent)).toEqual(["wrong", "wrong"]);
  expect(saved(app).unlockTries).toBe(2);
});

test("a person who types their own password right after a wrong one does not make that one right", async () => {
  const { app, sent, phase } = await connectMac({ saved: { [mac.hostId]: "wrong" } });
  for (let times = 1; times <= 4; times++) {
    await lock(app);
    await app.clock!.runFor(4_000);
    await phase("connected", { lockScreen: true, unlockByHand: true });
    await lock(app, false);
    // Said once, when it is not typed any more from here on.
    expect(app.shows(failed)).toBe(times === 2);
    await app.clock!.runFor(3 * again);
  }
  expect(keys(sent)).toEqual(["wrong", "wrong"]);
  expect(saved(app).unlockTries).toBe(2);
});

test("the right password is typed on every lock screen, also for a Mac that is slow to check it", async () => {
  const { app, sent } = await connectMac({ saved: { [mac.hostId]: secret } });
  for (let times = 1; times <= 4; times++) {
    await lock(app);
    // Far longer than a Mac was seen to take, and just before the next try.
    await app.clock!.runFor(again - 1);
    await lock(app, false);
    expect(keys(sent)).toEqual(Array.from({ length: times }, () => secret));
  }
  expect(saved(app).unlockTries).toBeUndefined();
});

test("a try counts from when the password goes, so that leaving meanwhile buys no more of them", async () => {
  const { app, link } = await connectMac({ saved: { [mac.hostId]: "wrong" } });
  link.slow = true;
  await lock(app);
  await app.clock!.runFor(again + 100);
  expect(link.counted).toEqual([1, 2]);
});

test("connecting anew or starting the app again buys a wrong password no more tries", async () => {
  const first = await connectMac({ saved: { [mac.hostId]: "wrong" } });
  await lock(first.app);
  await first.app.press(leave);
  await first.app.waitFor(mac.hostName);
  await first.app.press(mac.hostName);
  await first.app.waitFor(leave);
  await first.phase("connected", { lockScreen: true });
  await first.app.clock!.runFor(5 * again);
  expect(keys(first.sent)).toEqual(["wrong", "wrong"]);

  const next = await connectMac({ saved: { [mac.hostId]: "wrong" }, prefs: { unlockTries: 1 } });
  await lock(next.app);
  await next.app.clock!.runFor(5 * again);
  expect(keys(next.sent)).toEqual(["wrong"]);

  const refused = await connectMac({ saved: { [mac.hostId]: "wrong" }, prefs: { unlockTries: 2 } });
  await lock(refused.app);
  await refused.app.clock!.runFor(5 * again);
  expect(keys(refused.sent)).toEqual([]);
  expect(refused.app.shows(manual)).toBe(true);
});

test("a password the Keychain does not give out is asked for once on a lock screen, and that is said", async () => {
  const { app, sent, keychain, phase } = await connectMac({ saved: { [mac.hostId]: secret } });
  keychain.denies = true;
  await lock(app);
  await app.waitFor(unread);
  expect(app.shows(manual)).toBe(true);
  for (let second = 0; second < 30; second++) {
    await phase("connected", { lockScreen: true });
    await app.clock!.runFor(1_000);
  }
  expect(keychain.asked).toBe(1);
  expect(keys(sent)).toEqual([]);
  // Nothing was typed, so that was no try. The next lock screen asks again.
  expect(saved(app).unlockTries).toBeUndefined();
  keychain.denies = false;
  await lock(app, false);
  await lock(app);
  expect(keys(sent)).toEqual([secret]);
});

test("a password that is gone from the Keychain is no longer called saved", async () => {
  const { app, keychain } = await connectMac({ saved: { [mac.hostId]: secret } });
  delete keychain.items[mac.hostId];
  await lock(app);
  await app.waitFor(unread);
  await app.press(unlock);
  await app.waitFor("text:/还没有保存密码/");
});

test("a password that was not typed is no try, and is typed again ten seconds later", async () => {
  const { app, sent, link, phase } = await connectMac({ saved: { [mac.hostId]: secret } });
  link.gone = true;
  await lock(app);
  expect(link.calls).toBe(1);
  expect(saved(app).unlockTries).toBeUndefined();
  // Not a try, and not asked again with every state report: the next one waits its ten seconds.
  for (let second = 0; second < 9; second++) {
    await phase("connected", { lockScreen: true });
    await app.clock!.runFor(1_000);
  }
  expect(link.calls).toBe(1);
  expect(keys(sent)).toEqual([]);
  link.gone = false;
  await app.clock!.runFor(1_000);
  expect(keys(sent)).toEqual([secret]);
  expect(app.shows(unread)).toBe(false);
  expect(saved(app).unlockTries).toBe(1);
});

test("a reconnect in the middle of the tries carries them on, and does not start them over", async () => {
  const { app, sent, sessions, phase } = await connectMac({ saved: { [mac.hostId]: "wrong" } });
  await lock(app);
  await phase("failed", { reason: "连接已断开，请检查网络后重试", network: true });
  await app.waitUntil(() => sessions.length === 2);
  await phase("connected", { lockScreen: true });
  await app.clock!.runFor(5 * again);
  expect(keys(sent)).toEqual(["wrong", "wrong"]);
  expect(app.shows(failed)).toBe(false);
  expect(saved(app).unlockTries).toBe(2);
});

test("the password saved again after a refusal is the confirmation, and it is typed at once", async () => {
  const { app, sent, keychain } = await connectMac({ saved: { [mac.hostId]: "wrong" }, prefs: { unlockTries: 2 } });
  await lock(app);
  await app.clock!.runFor(20_000);
  expect(keys(sent)).toEqual([]);

  await app.press(unlock);
  await app.waitFor(refusedNote);
  await app.type(password, secret);
  await app.press("保存");
  await app.clock!.runFor(300);
  expect(keychain.items).toEqual({ [mac.hostId]: secret });
  expect(keys(sent)).toEqual([secret]);
  // Counted anew from here on.
  expect(saved(app).unlockTries).toBe(1);
  await lock(app, false);
  expect(saved(app).unlockTries).toBeUndefined();
});

test("nothing is typed on a lock screen that takes no input, for a Mac without a password, or once switched off", async () => {
  const viewed = await connectMac({ saved: { [mac.hostId]: secret } });
  await lock(viewed.app, true, false);
  await viewed.app.clock!.runFor(20_000);
  expect(keys(viewed.sent)).toEqual([]);
  expect(viewed.app.shows(unlock)).toBe(false);

  const unknown = await connectMac({ saved: { [studio.hostId]: secret } });
  await lock(unknown.app);
  await unknown.app.waitFor(manual);
  await unknown.app.clock!.runFor(20_000);
  expect(keys(unknown.sent)).toEqual([]);

  const off = await connectMac({ saved: { [mac.hostId]: secret }, prefs: { autoUnlock: false } });
  await lock(off.app);
  await off.app.waitFor(manual);
  await off.app.clock!.runFor(20_000);
  expect(keys(off.sent)).toEqual([]);
  // Switched on in front of the lock screen, it starts at once.
  await off.app.press(unlock);
  await off.app.press(autoUnlock);
  await off.app.clock!.runFor(300);
  expect(keys(off.sent)).toEqual([secret]);
  expect(saved(off.app).autoUnlock).toBe(true);
});

test("a Mac from before does not take the password: nothing is typed or counted, and the sheet says it has to be updated", async () => {
  const { app, sent, keychain, phase } = await connectMac({ saved: { [mac.hostId]: secret } });
  await phase("connected", { takesUnlock: false });
  await lock(app);
  await app.waitFor(manual);
  await app.clock!.runFor(20_000);
  expect(keys(sent)).toEqual([]);
  expect(keychain.asked).toBe(0);
  expect(saved(app).unlockTries).toBeUndefined();
  await app.press(unlock);
  await app.waitFor(updateFirst);
  // Its lock screen can only be watched, and the sheet can still be opened.
  await phase("locked", { takesUnlock: false });
  expect(app.shows(updateFirst)).toBe(true);
});

test("a Windows computer is left alone at its lock screen, and no password is offered for it", async () => {
  const { keychain, modules } = fakeKeychain({ [windows.deviceId]: secret });
  const sent: any[] = [];
  const state = {
    ownerId: "owner-1", ownerShortId: "OWNER", ownerPubkeyB64: "owner-key", displayName: "Mac", deviceId: "mac-1", signalUrl: "wss://openuu.example.com/ws",
    certVersion: 1, deviceCertJson: "controller-certificate", sharingEnabled: false, canBeControlled: false, maxRevocationSeq: 0,
    cachedDevices: [windows], revokedDeviceIds: [],
  };
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620, clock: {},
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": JSON.stringify({ hostId: windows.deviceId, appId: "app.editor", appName: "Editor" }), ...modules,
    } },
    host: {
      params: { platform: "mac_os", formFactor: "desktop", initialScreen: "devices" },
      handlers: {
        "openuu.account.loadLocalState": { signedIn: true, state },
        "openuu.account.connectDirectory": { ok: true },
        "openuu.account.verifyHostCert": { hostPubkeyB64: "verified-host-key" },
        "openuu.attachSession": { ok: true },
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
      },
    },
  });
  await app.waitFor("Windows 工作站");
  await app.host.send("accountEvent", { type: "connection_state", state: "connected" });
  await app.host.send("accountEvent", { type: "snapshot", devices: [windows], maxRevocationSeq: 4 });
  await app.waitFor(leave);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await lock(app);
  await app.waitFor(manual);
  await app.clock!.runFor(20_000);
  expect(keys(sent)).toEqual([]);
  expect(keychain.items).toEqual({ [windows.deviceId]: secret });
  expect(app.shows(unlock)).toBe(false);
});

test("the password waits for the picture to come back, and stays away from a Mac unlocked in the meantime", async () => {
  const { app, sent, phase } = await connectMac({ saved: { [mac.hostId]: secret } });
  await phase("waiting_video", { lockScreen: true });
  // The capture starts over when a Mac locks. What is typed until its picture is there gets lost.
  await lock(app);
  await app.clock!.runFor(3_000);
  expect(keys(sent)).toEqual([]);
  await phase("connected", { lockScreen: true });
  expect(keys(sent)).toEqual([secret]);

  await lock(app, false);
  sent.length = 0;
  await lock(app);
  await app.waitFor(automatic);
  await lock(app, false);
  await app.clock!.runFor(20_000);
  expect(keys(sent)).toEqual([secret]);
});

test("nobody is asked to type a password while nothing gets through", async () => {
  const { app, phase } = await connectMac();
  await phase("connected", { lockScreen: true });
  expect(app.shows(manual)).toBe(true);
  for (const away of ["reconnecting", "waiting_video"]) {
    await phase(away, { lockScreen: true });
    expect(app.shows(manual)).toBe(false);
    await phase("connected", { lockScreen: true });
    expect(app.shows(manual)).toBe(true);
  }
});

test("a password that is too long to be typed is refused when it is saved", async () => {
  const { app, keychain } = await connectMac();
  await lock(app);
  await app.press(unlock);
  await app.type(password, "密".repeat(171));
  await app.press("保存");
  await app.waitFor("text:/密码太长/");
  expect(keychain.items).toEqual({});
  await app.clear(password);
  await app.type(password, "密".repeat(170));
  await app.press("保存");
  await app.clock!.runFor(300);
  expect(keychain.items).toEqual({ [mac.hostId]: "密".repeat(170) });
});

test("a password filled in at the lock screen goes into the Keychain only, and unlocks at once", async () => {
  const { app, sent, keychain } = await connectMac();
  await lock(app);
  await app.waitFor(manual);
  await app.press(unlock);
  await app.waitFor("text:/还没有保存密码/");
  expect(app.shows("清除密码")).toBe(false);
  // What is typed now is for the sheet, not for the Mac.
  await app.keyboard.press("x");
  expect(app.value(password)).toBe("x");
  await app.clear(password);
  await app.type(username, " wang ");
  await app.type(password, secret);
  expect(app.texts().join("\n")).not.toContain(secret);
  await app.press("保存");
  await app.clock!.runFor(300);
  expect(app.shows(password)).toBe(false);
  expect(keychain.items).toEqual({ [mac.hostId]: secret });
  expect(keys(sent)).toEqual([secret]);
  expect(saved(app).username).toBe("wang");
  expect(JSON.stringify(app.storage())).not.toContain(secret);
});

test("the session's menu shows what is saved for the Mac and forgets the password on demand", async () => {
  const { app, sent, keychain } = await connectMac({ saved: { [mac.hostId]: secret }, prefs: { username: "wang" } });
  const show = async () => {
    await app.press("role:button[画面]");
    await app.press("label:自动解锁…");
    await app.waitFor(username);
  };
  await show();
  expect(app.shows("text:/密码已保存/")).toBe(true);
  expect(app.value(username)).toBe("wang");
  expect(app.value(password)).toBe("");
  // The menu that opened it does not take the keyboard back.
  await app.keyboard.press("x");
  expect(app.value(password)).toBe("x");
  await app.clear(password);

  // A name the SSH command could not take is not kept, and an empty password changes nothing.
  await app.type(username, " x");
  await app.press("保存");
  await app.waitFor("text:/登录用户名只能包含/");
  expect(saved(app).username).toBe("wang");
  await app.clear(username);
  await app.press("保存");
  await app.clock!.runFor(300);
  expect(app.shows(username)).toBe(false);
  expect(saved(app).username).toBeUndefined();
  expect(keychain.items).toEqual({ [mac.hostId]: secret });

  await show();
  keychain.refuses = true;
  await app.press("清除密码");
  await app.waitFor("text:/没能从这台 Mac 的钥匙串里清除密码/");
  await app.type(password, "new");
  await app.press("保存");
  await app.waitFor("text:/没能把密码存进这台 Mac 的钥匙串/");
  expect(keychain.items).toEqual({ [mac.hostId]: secret });
  keychain.refuses = false;
  await app.press("清除密码");
  await app.waitFor("text:/还没有保存密码/");
  expect(keychain.items).toEqual({});
  await app.press("label:关闭");
  await lock(app);
  await app.clock!.runFor(20_000);
  expect(keys(sent)).toEqual([]);
});

test("the SSH command has the login name saved for the Mac, and asks for it only without one", async () => {
  const named = await connectMac({ prefs: { username: "wang" } });
  await named.app.press("role:button[SSH]");
  await named.app.waitFor("text:/ wang@127.0.0.1/");
  expect(named.ssh).toEqual([[mac.hostId, "wang"]]);
  expect(named.app.shows("text:/把“用户名”换成/")).toBe(false);
  expect(named.app.shows("text:/连不上时检查/")).toBe(true);

  const unnamed = await connectMac();
  await unnamed.app.press("role:button[SSH]");
  await unnamed.app.waitFor("text:/ 用户名@127.0.0.1/");
  expect(unnamed.ssh).toEqual([[mac.hostId]]);
  expect(unnamed.app.shows("text:/把“用户名”换成那台 Mac 的登录名。连不上时检查/")).toBe(true);
});
