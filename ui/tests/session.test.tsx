import { expect, open, test } from "nsh/test";

const mac = {
  hostId: "mac-home", hostName: "书房 Mac mini", hostPubkeyB64: "TEST_PUBLIC_KEY",
  fingerprint: "AA-BB-CC", signalUrl: "wss://192.0.2.8:9443/ws", deviceId: "controller-1",
};
const studio = { ...mac, hostId: "mac-studio", hostName: "工作室 Mac", hostPubkeyB64: "STUDIO_KEY", fingerprint: "DD-EE-FF" };
const settings = { serverUrl: "https://192.0.2.8:9443", configured: true, hosts: [mac], sharing: false, online: false };
const picture = "label:远程画面";
const leave = "role:button[断开]";
const editor = { window_id: 7, pid: 70, app_name: "编辑器", title: "文稿", is_on_virtual_display: false };
const own = { window_id: 5, pid: 50, app_name: "OpenUU", title: "", is_on_virtual_display: false };
const devices = {
  ios: { width: 393, height: 852, scale: 3, safeArea: { top: 59, bottom: 34 } },
  ipad_os: { width: 1024, height: 768, scale: 2, safeArea: { top: 24, bottom: 20 } },
  android: { width: 412, height: 915, scale: 3, safeArea: { top: 24, bottom: 16 } },
};
type App = Awaited<ReturnType<typeof open>>;
type Finger = { type: "down" | "move" | "up" | "pause"; target?: string; position?: { x: number; y: number }; duration?: number };

/** From the home screen into a session with the paired Mac, as a person does: one tap. */
async function connect(platform: keyof typeof devices, options: { prefs?: unknown; clipboard?: string; ready?: boolean; pair?: () => unknown; sendControl?: (data: any) => unknown; macs?: (typeof mac)[] } = {}) {
  const { width, height, scale, safeArea } = devices[platform];
  const sent: any[] = [];
  const sessions: any[] = [];
  /** What reached a Mac or ended and began a session, in order. */
  const order: string[] = [];
  /** What the device was told about keeping its screen on. */
  const awake: boolean[] = [];
  const app = await open("../App.tsx", {
    width, height, safeArea, clock: {}, clipboard: options.clipboard,
    storage: options.prefs ? { "openuu.prefs": JSON.stringify(options.prefs) } : {},
    host: {
      params: { platform, widthPt: width, heightPt: height, scale },
      handlers: {
        "openuu.account.loadLocalState": { signedIn: false, state: null },
        "openuu.serviceSettings": { ...settings, hosts: options.macs ?? settings.hosts },
        "openuu.pairedHostStatus": "online",
        "openuu.attachSession": (data: any) => { sessions.push(data); order.push(`attach ${data.hostId}`); return { ok: true }; },
        "openuu.sendControl": options.sendControl ?? ((data: any) => {
          if (data.type === "mouse_button") order.push(`${data.button} ${data.action}`);
          sent.push(data);
          return { ok: true };
        }),
        "openuu.sendPointer": (data: any) => { sent.push(data); return { ok: true }; },
        "openuu.focusIme": (data: any) => { sent.push({ type: "keyboard", on: data.focused }); return { focused: data.focused }; },
        "openuu.placeIme": (data: any) => { sent.push({ type: "place", ...data }); },
        "openuu.openWindowPair": options.pair ?? { ok: true },
        "openuu.pairByCode": studio,
        "openuu.disconnectSession": () => { order.push("disconnect"); return { ok: true }; },
        "openuu.keepAwake": (data: any) => { awake.push(data.on); },
      },
    },
  });
  // Android has no service settings: its paired Macs come as an event.
  if (platform === "android") await app.host.send("hosts", [{ ...mac, online: true, lastLatencyMs: null }]);
  await app.waitFor(mac.hostName);
  await app.press(platform === "android" ? "连接桌面" : mac.hostName);
  await app.waitFor(leave);
  /** The native view shows its first picture of this size. */
  const show = (width: number, height: number) => app.host.send("videoSize", { streamId: sessions.at(-1).streamId, width, height });
  const phase = (phase: string, more: Record<string, unknown> = {}) => app.host.send("sessionStatus", { phase, path: "direct", rttMs: 8, fps: 60, ...more });
  if (options.ready ?? true) {
    await phase("connected");
    await app.host.send("windows", [editor]);
    await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }]);
    const room = app.layout(picture)!;
    await show(room.width * 2, room.height * 2);
    await app.waitFor("可以操作");
    sent.length = 0;
  }
  /** Moves the fingers and lets what they caused arrive. */
  const touch = async (fingers: Parameters<App["touch"]>[0]) => {
    await app.touch(fingers);
    await app.wait(32);
  };
  return { app, sent, sessions, order, awake, show, phase, touch };
}

/** Two taps: the name of the Mac on screen, then another one. */
async function switchTo(app: App, name: string) {
  await app.press("role:button[换一台 Mac]");
  await app.press(name);
}

const finger = (id: number, ...actions: Finger[]) => ({ id, actions: actions.map((a) => a.type === "down" ? { target: picture, ...a } : a) });
const tap = (x: number, y: number) => [finger(1, { type: "down", position: { x, y } }, { type: "up" })];
const buttons = (sent: any[]) => sent.filter((m) => m.type === "mouse_button").map((m) => `${m.button} ${m.action}`);
const lastPoint = (sent: any[]) => sent.filter((m) => m.type === "mouse_move" || m.type === "mouse_button").at(-1);
const near = (value: number, wanted: number) => expect(Math.abs(value - wanted)).toBeLessThan(0.01);

test("a session shows what it waits for and takes no input before the first picture", async () => {
  const { app, sent, sessions, show, phase, touch } = await connect("ios", { ready: false });
  expect(app.shows("role:button[取消]")).toBe(true);
  expect(app.count("正在连接…")).toBe(2);
  await phase("switching_relay");
  await app.waitFor("正在改走中转…");

  // The control channel is open, yet there is nothing to see or press.
  await phase("connected");
  await app.waitFor("正在等画面…");
  expect(app.shows("可以操作")).toBe(false);
  for (const label of ["窗口", "键盘"]) expect(app.enabled(`role:button[${label}]`)).toBe(false);
  await touch(tap(100, 100));
  expect(buttons(sent)).toEqual([]);

  // Only the picture of this session counts.
  await app.host.send("videoSize", { streamId: "stream-of-another-session", width: 100, height: 100 });
  expect(app.shows("正在等画面…")).toBe(true);
  expect(sessions.length).toBe(1);
  await show(786, 1422);
  await app.waitFor("可以操作");
  expect(app.shows("直连 8 ms")).toBe(true);
  expect(app.shows("role:button[取消]")).toBe(false);
  await touch(tap(100, 100));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
});

test("an Android phone waits for its first picture too", async () => {
  const { app, show, phase } = await connect("android", { ready: false });
  await phase("connected");
  await app.waitFor("正在等画面…");
  expect(app.shows("可以操作")).toBe(false);
  await show(1236, 2000);
  await app.waitFor("可以操作");
});

test("an ended session on an Android phone can be tried again", async () => {
  const { app, sessions, phase } = await connect("android");
  await phase("failed", { reason: "对方停止了屏幕共享" });
  await app.press("重新连接");
  await app.waitFor("role:button[取消]");
  expect(sessions.map((session) => session.resume)).toEqual([false, false]);
});

test("a lost network is waited for, and the session goes on when it is back", async () => {
  const { app, sent, phase, touch } = await connect("ios");
  await phase("reconnecting");
  await app.waitFor("网络中断，正在重连…");
  expect(app.shows("等网络恢复。一直恢复不了会提示重新连接。")).toBe(true);
  expect(app.shows("可以操作")).toBe(false);
  await touch(tap(100, 100));
  expect(buttons(sent)).toEqual([]);
  // What the Mac says about the picture may still arrive while the way back to it is broken.
  await app.host.send("remoteControl", { type: "path_report", relayed: false, rtt_ms: 9, fps: 60, bitrate_kbps: 900 });
  expect(app.shows("可以操作")).toBe(false);

  await phase("connected");
  await app.waitFor("可以操作");
  await touch(tap(100, 100));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
});

test("a locked Mac can only be watched, and works again once it is unlocked", async () => {
  const { app, sent, touch } = await connect("ipad_os");
  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await app.waitFor("只能看");
  expect(app.shows("text:/对方锁屏了，现在只能看/")).toBe(true);
  expect(app.enabled("role:button[键盘]")).toBe(false);
  await touch(tap(200, 200));
  await touch([finger(1, { type: "down", position: { x: 200, y: 200 } }, { type: "move", position: { x: 200, y: 300 } }, { type: "up" })]);
  await app.clock!.runFor(600);
  expect(sent).toEqual([]);

  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.waitFor("可以操作");
  await touch(tap(200, 200));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
});

test("each way a session ends says what to do next, and only offers a retry that can work", async () => {
  const { app, sessions, phase } = await connect("ios");
  const endings: Array<[reason: string, advice: string, retry: boolean]> = [
    ["请先在远端 Mac 上解锁，再重新连接", "text:/锁着屏.*解锁/", true],
    ["目标电脑已暂停远程共享", "text:/关掉了共享/", true],
    ["请在远端 Mac 开启屏幕录制和辅助功能", "text:/还没给够系统权限/", true],
    ["另一台已配对设备接管了会话", "text:/另一台设备正在控制那台 Mac/", true],
    ["对方停止了屏幕共享", "text:/屏幕共享停止了/", true],
    ["远端 Mac 已离线，请确认已开启共享", "text:/没有回应/", true],
    ["信令连接失败，请检查服务设置和网络", "text:/连不上服务器/", true],
    ["当前网络无法直连，服务器未配置中继", "text:/同一个 Wi-Fi/", true],
    ["控制通道已关闭，请重新连接", "text:/连接断了/", true],
    ["设备认证失败，请检查网络和设备授权", "text:/拒绝了连接.*重新添加/", true],
    ["设备授权已撤销，请重新授权", "text:/不再允许这台设备/", false],
    ["服务密钥无效，请重新配置", "text:/更改服务器/", false],
    ["目标电脑身份验证失败，请重新确认设备授权", "text:/为了安全没有连接/", false],
    ["服务、设备或 Mac 身份与配对记录不符，已停止连接", "text:/为了安全没有连接/", false],
    ["目标 Mac 当前未在线或已关闭共享", "text:/现在不在线/", true],
    ["这台设备上一次的连接还没结束，请稍后再试", "text:/过一会儿，再重新连接/", true],
  ];
  for (const [reason, advice, retry] of endings) {
    await phase("failed", { reason });
    await app.waitFor(advice);
    expect(app.shows(`和「${mac.hostName}」断开了`)).toBe(true);
    expect(app.shows("role:button[重新连接]")).toBe(retry);
    expect(app.shows("role:button[返回首页]")).toBe(true);
  }
  // A reason nobody has words for yet is shown as it came.
  await phase("failed", { reason: "一种新的原因" });
  await app.waitFor("一种新的原因");
  await app.press("重新连接");
  await app.waitFor("role:button[取消]");
  expect(sessions.length).toBe(2);
  await app.press("取消");
  await app.waitFor("可以控制的 Mac");
});

test("a phone opens the window in front by itself, with larger text, and never OpenUU's own", async () => {
  const { app, sent, show, phase } = await connect("ios", { ready: false });
  await phase("connected");
  await show(786, 1422);
  await app.host.send("windows", [own, editor, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.waitFor("正在打开「编辑器」…");
  expect(sent.filter((m) => m.type === "switch_window")).toEqual([{ type: "switch_window", window_id: 7, font_delta: 2 }]);
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, own]);
  expect(app.shows("正在打开「编辑器」…")).toBe(false);
  // Later lists change nothing on their own.
  await app.host.send("windows", [{ ...editor, window_id: 9, app_name: "访达" }, { ...editor, is_on_virtual_display: true }]);
  expect(sent.filter((m) => m.type === "switch_window").length).toBe(1);

  // Coming back returns to that window. Its text is large already.
  await phase("failed", { reason: "连接已中断，请重新连接" });
  await app.press("重新连接");
  await phase("connected");
  await app.host.send("windows", [{ ...editor, window_id: 9, app_name: "访达" }, { ...editor, is_on_virtual_display: true }]);
  expect(sent.filter((m) => m.type === "switch_window").at(-1)).toEqual({ type: "switch_window", window_id: 7, font_delta: 0 });
});

test("the window this Mac showed last is remembered after the app itself has restarted", async () => {
  const first = await connect("ios", { ready: false, prefs: { macs: {}, keyBar: true } });
  await first.phase("connected");
  await first.show(786, 1422);
  await first.app.waitFor("可以操作");
  await first.app.host.send("windows", [editor, { ...editor, window_id: 8, app_name: "终端" }]);
  await first.app.press("role:button[窗口]");
  await first.app.waitFor("终端");
  await first.app.press("label:终端");
  await first.app.host.send("windows", [{ ...editor, window_id: 8, is_on_virtual_display: true }, editor]);
  const saved = JSON.parse(first.app.storage()["openuu.prefs"]);
  expect(saved.macs["mac-home"].window).toBe(8);
  expect(saved.keyBar).toBe(true);

  const reopened = await connect("ios", { ready: false, prefs: saved });
  await reopened.phase("connected");
  await reopened.app.host.send("windows", [editor, { ...editor, window_id: 8, app_name: "终端" }]);
  expect(reopened.sent.filter((m) => m.type === "switch_window")[0]).toEqual({ type: "switch_window", window_id: 8, font_delta: 2 });
});

test("without a window to open the whole desktop shows, and that choice is remembered", async () => {
  const whole = (sent: any[]) => sent.filter((m) => m.type === "restore_physical_display").length;
  const empty = await connect("ipad_os", { ready: false });
  await empty.phase("connected");
  await empty.app.host.send("windows", [own]);
  expect(whole(empty.sent)).toBe(1);
  expect(empty.sent.some((m) => m.type === "switch_window")).toBe(false);

  // The window never arrives: an empty screen would look broken.
  const stuck = await connect("ipad_os", { ready: false });
  await stuck.phase("connected");
  await stuck.show(1600, 1000);
  await stuck.app.host.send("windows", [editor]);
  expect(stuck.sent.filter((m) => m.type === "switch_window")).toEqual([{ type: "switch_window", window_id: 7, font_delta: 0 }]);
  await stuck.app.clock!.runFor(7_000);
  expect(whole(stuck.sent)).toBe(1);
  expect(stuck.app.shows("没能单独打开窗口，先显示整个桌面")).toBe(true);

  // Asked for once, the desktop is where the next session starts.
  await stuck.app.press("role:button[窗口]");
  await stuck.app.waitFor("label:整个桌面");
  await stuck.app.press("label:整个桌面");
  const prefs = JSON.parse(stuck.app.storage()["openuu.prefs"]);
  expect(prefs.macs["mac-home"].desktop).toBe(true);
  const again = await connect("ipad_os", { ready: false, prefs });
  // No virtual display is made only to be taken away again.
  const virtual = (session: any) => JSON.parse(session.viewportJson).virtual_display;
  expect(virtual(again.sessions[0])).toBe(false);
  expect(virtual(stuck.sessions[0])).toBe(true);
  await again.phase("connected");
  await again.app.host.send("windows", [editor]);
  expect(whole(again.sent)).toBe(0);
  expect(again.sent.some((m) => m.type === "switch_window")).toBe(false);

  // A window chosen from there still gets a display of its own.
  await again.show(1600, 1000);
  await again.app.press("role:button[窗口]");
  await again.app.waitFor("label:编辑器");
  await again.app.press("label:编辑器");
  expect(virtual(again.sessions.at(-1))).toBe(true);
  expect(again.sent.filter((m) => m.type === "switch_window").length).toBe(1);
});

test("on an iPad a finger points at the picture itself, also between black bars", async () => {
  const { app, sent, show, touch } = await connect("ipad_os");
  const room = app.layout(picture)!;
  // Twice as wide as the room is high: bars above and below.
  await show(room.width * 2, room.width);
  const top = (room.height - room.width / 2) / 2;
  await touch(tap(room.width / 4, top + room.width / 8));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
  near(lastPoint(sent).x, 0.25);
  near(lastPoint(sent).y, 0.25);
  await touch(tap(room.width / 2, 2));
  near(lastPoint(sent).y, 0);

  // Two quick taps land on the same spot, so the Mac sees a double click.
  await app.clock!.runFor(1_000);
  sent.length = 0;
  await touch(tap(300, 300));
  await touch(tap(310, 306));
  const downs = sent.filter((m) => m.type === "mouse_button" && m.action === "down");
  expect(downs.length).toBe(2);
  expect(downs[0].x).toBe(downs[1].x);
  expect(downs[0].y).toBe(downs[1].y);
});

test("on an iPad one finger scrolls, a hold is the right button, and a hold that moves drags", async () => {
  const { app, sent, touch } = await connect("ipad_os");
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "move", position: { x: 400, y: 420 } },
    { type: "move", position: { x: 400, y: 450 } }, { type: "pause", duration: 200 }, { type: "up" })]);
  expect(buttons(sent)).toEqual([]);
  const wheel = sent.filter((m) => m.type === "wheel");
  // The picture has two pixels per Mac point here, so the content follows the finger one to one, from 400 all the way to 450.
  near(wheel.reduce((sum, m) => sum + m.dy, 0), 50);
  await app.clock!.runFor(500);
  expect(sent.filter((m) => m.type === "wheel").length).toBe(wheel.length);

  sent.length = 0;
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 600 }, { type: "up" })]);
  expect(buttons(sent)).toEqual(["right down", "right up"]);

  sent.length = 0;
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 600 },
    { type: "move", position: { x: 440, y: 400 } }, { type: "move", position: { x: 500, y: 460 } }, { type: "up" })]);
  expect(buttons(sent)).toEqual(["left down", "left up"]);
  expect(sent.some((m) => m.type === "wheel")).toBe(false);

  // The session ends in the middle of a drag: the button must not stay down on the Mac.
  sent.length = 0;
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 600 }, { type: "move", position: { x: 440, y: 400 } })]);
  await app.press(leave);
  await app.waitFor("可以控制的 Mac");
  expect(buttons(sent)).toEqual(["left down", "left up"]);
});

test("a scroll says how far it is in widths of the picture, whatever size the picture comes in", async () => {
  const { app, sent, show, touch } = await connect("ipad_os");
  const room = app.layout(picture)!;
  // Two pixels a point, one, four, and a square picture between bars.
  for (const [width, height, shown] of [
    [room.width * 2, room.height * 2, room.width], [room.width, room.height, room.width],
    [room.width * 4, room.height * 4, room.width], [room.height * 2, room.height * 2, room.height],
  ]) {
    await show(width, height);
    sent.length = 0;
    await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "move", position: { x: 400, y: 420 } },
      { type: "move", position: { x: 400, y: 450 } }, { type: "pause", duration: 200 }, { type: "up" })]);
    const wheel = sent.filter((m) => m.type === "wheel");
    // The finger went 50 points over a picture that is `shown` points wide.
    near(wheel.reduce((sum, m) => sum + m.dy / m.across, 0) * shown, 50);
    // A Mac from before knows only the distance, and takes it for half pixels of the picture.
    near(wheel.reduce((sum, m) => sum + m.dy, 0), 50 * width / 2 / shown);
  }
});

test("a swipe that arrives in one move still scrolls on an iPad and moves the pointer on a phone", async () => {
  const ipad = await connect("ipad_os");
  await ipad.touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 40 }, { type: "move", position: { x: 400, y: 430 } }, { type: "up" })]);
  expect(ipad.sent.filter((m) => m.type === "wheel").length).toBeGreaterThan(0);

  const phone = await connect("ios");
  const before = phone.sent.length;
  await phone.touch([finger(1, { type: "down", position: { x: 100, y: 100 } }, { type: "pause", duration: 40 }, { type: "move", position: { x: 130, y: 100 } }, { type: "up" })]);
  const points = phone.sent.slice(before).filter((m) => m.type === "mouse_move");
  expect(points.length).toBeGreaterThan(0);
  // A 30 point move on a 393 point wide phone is 30 * 1.35 / roomWidth of the picture, never zero.
  expect(points.at(-1).x - 0.5).toBeGreaterThan(0.03);
});

test("two fingers scroll or press the right button, whatever one finger does", async () => {
  for (const platform of ["ios", "ipad_os"] as const) {
    const { app, sent, touch } = await connect(platform);
    await touch([
      finger(1, { type: "down", position: { x: 100, y: 200 } }, { type: "up" }),
      finger(2, { type: "down", position: { x: 160, y: 200 } }, { type: "up" }),
    ]);
    expect(buttons(sent)).toEqual(["right down", "right up"]);
    sent.length = 0;
    await touch([
      finger(1, { type: "down", position: { x: 100, y: 200 } }, { type: "move", position: { x: 100, y: 240 } }, { type: "move", position: { x: 100, y: 260 } }, { type: "pause", duration: 200 }, { type: "up" }),
      finger(2, { type: "down", position: { x: 160, y: 200 } }, { type: "move", position: { x: 160, y: 240 } }, { type: "move", position: { x: 160, y: 260 } }, { type: "pause", duration: 200 }, { type: "up" }),
    ]);
    expect(buttons(sent)).toEqual([]);
    expect(sent.filter((m) => m.type === "wheel").reduce((sum, m) => sum + m.dy, 0)).toBeGreaterThan(40);
  }
});

test("on a phone a finger moves the pointer like a trackpad, until pointing directly is chosen", async () => {
  const { app, sent, touch } = await connect("ios");
  const room = app.layout(picture)!;
  await touch([finger(1, { type: "down", position: { x: 50, y: 50 } }, { type: "move", position: { x: 70, y: 50 } }, { type: "move", position: { x: 90, y: 50 } }, { type: "up" })]);
  expect(buttons(sent)).toEqual([]);
  const moved = lastPoint(sent);
  expect(moved.x).toBeGreaterThan(0.5);
  near(moved.y, 0.5);
  expect(app.shows("id:local-pointer")).toBe(true);
  await app.clock!.runFor(1_500);
  expect(app.shows("id:local-pointer")).toBe(false);
  // A tap anywhere clicks where the pointer is.
  await touch(tap(20, 300));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
  expect(lastPoint(sent).x).toBe(moved.x);

  await app.press("role:button[更多]");
  await app.press("label:直接点");
  await app.clock!.runFor(600);
  await touch(tap(room.width / 4, room.height / 2));
  near(lastPoint(sent).x, 0.25);
  expect(JSON.parse(app.storage()["openuu.prefs"]).pointer).toBe("direct");
});

test("the gestures are explained once", async () => {
  const { app } = await connect("ipad_os");
  expect(app.shows("text:/轻点是点击，单指滑动是滚动/")).toBe(true);
  await app.press("知道了");
  expect(app.shows("text:/轻点是点击/")).toBe(false);
  const next = await connect("ipad_os", { prefs: JSON.parse(app.storage()["openuu.prefs"]) });
  expect(next.app.shows("text:/轻点是点击/")).toBe(false);
});

test("the clipboard goes to the Mac only when asked, and says so", async () => {
  const { app, sent } = await connect("ipad_os", { clipboard: "一段文字" });
  await app.press("role:button[更多]");
  await app.press("label:把剪贴板发给对方");
  await app.waitFor("已发到对方的剪贴板，在那边粘贴就行");
  expect(sent.filter((m) => m.text !== undefined).map((m) => m.text)).toEqual(["一段文字"]);
  await app.clock!.runFor(4_500);
  expect(app.shows("已发到对方的剪贴板，在那边粘贴就行")).toBe(false);

  const empty = await connect("ipad_os");
  await empty.app.press("role:button[更多]");
  await empty.app.press("label:把剪贴板发给对方");
  await empty.app.waitFor("text:/没有读到文字/");
  expect(empty.sent.some((m) => m.text !== undefined)).toBe(false);
});

test("the other Mac hears the sound choice each time the session connects", async () => {
  const { app, sent, phase, show } = await connect("ipad_os", { ready: false });
  const told = () => sent.filter((m) => m.type === "audio_control").map((m) => m.enabled);
  await phase("connected");
  await phase("connected", { rttMs: 9 });
  expect(told()).toEqual([true]);
  await show(1600, 1000);
  await app.waitFor("可以操作");
  await app.press("role:button[更多]");
  await app.press("label:播放对方的声音");
  expect(told()).toEqual([true, false]);
  await phase("failed", { reason: "连接已中断，请重新连接" });
  await app.press("重新连接");
  await phase("connected");
  expect(told()).toEqual([true, false, false]);
});

test("the picture mode chosen for a Mac is said again each time it connects, and auto goes without saying", async () => {
  const { app, sent, phase, show } = await connect("ios", { ready: false });
  const told = () => sent.filter((m) => m.type === "video_mode").map((m) => m.mode);
  await phase("connected");
  await show(1600, 1000);
  await app.waitFor("可以操作");
  expect(told()).toEqual([]);
  await app.press("role:button[更多]");
  await app.press("label:流畅");
  expect(told()).toEqual(["smooth"]);
  await phase("failed", { reason: "连接已中断，请重新连接" });
  await app.press("重新连接");
  await phase("connected");
  expect(told()).toEqual(["smooth", "smooth"]);
});

test("a session lost to the network is brought back by itself, waiting longer each time", async () => {
  const { app, sessions, phase, show } = await connect("ios");
  await phase("failed", { reason: "连接已断开，请检查网络后重试", network: true });
  await app.waitFor("网络中断，正在重连…");
  // A little over the wait each time: a busy machine may take the report in a frame late.
  await app.wait(100);
  expect(sessions.length).toBe(2);
  await phase("probing_direct");
  await app.waitFor("网络中断，正在重连…");
  // Still no way through.
  await phase("failed", { reason: "无法连接信令服务，请检查网络后重试", network: true });
  await app.wait(800);
  expect(sessions.length).toBe(2);
  await app.wait(300);
  expect(sessions.length).toBe(3);
  await phase("connected");
  await show(1600, 1000);
  await app.waitFor("可以操作");
  // Refused, not lost: no try of its own.
  await phase("failed", { reason: "设备授权已撤销，请重新授权" });
  await app.wait(60_000);
  expect(sessions.length).toBe(3);
  await app.waitFor("返回首页");
});

test("a lost session is tried again at once on a Mac behind another app, while a phone waits to be in front", async () => {
  const lost = { phase: "failed", path: "direct", reason: "连接已断开，请检查网络后重试", network: true };
  const phone = await connect("ios");
  await phone.app.setLifecycle("inactive");
  await phone.phase("failed", lost);
  await phone.app.wait(5_000);
  expect(phone.sessions.length).toBe(1);
  await phone.app.setLifecycle("active");
  await phone.app.waitUntil(() => phone.sessions.length === 2);

  const sessions: unknown[] = [];
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620, clock: {},
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify(settings),
      "OpenuuAuth.pairedHostStatus": "online",
    } },
    host: {
      params: { platform: "mac_os" },
      handlers: {
        "openuu.account.loadLocalState": { signedIn: false, state: null },
        "openuu.attachSession": (data: unknown) => { sessions.push(data); return { ok: true }; },
        "openuu.disconnectSession": { ok: true },
      },
    },
  });
  await app.waitFor(mac.hostName);
  await app.press(mac.hostName);
  await app.waitFor(leave);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct" });
  await app.setLifecycle("inactive");
  await app.host.send("sessionStatus", lost);
  await app.waitUntil(() => sessions.length === 2);
});

test("the screen is kept on while a session is up or on its way, and only then", async () => {
  const { app, awake, phase } = await connect("ios", { ready: false });
  expect(awake).toEqual([true]);
  await phase("connected");
  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await phase("reconnecting");
  // Between two tries of a session that dropped, too.
  await phase("failed", { reason: "连接已中断，请重新连接", network: true });
  expect(awake).toEqual([true]);
  await phase("failed", { reason: "连接已中断，请重新连接" });
  expect(awake).toEqual([true, false]);
  await app.press("重新连接");
  expect(awake).toEqual([true, false, true]);
  await app.press("取消");
  await app.waitFor("可以控制的 Mac");
  expect(awake).toEqual([true, false, true, false]);
});

test("a session that never got through, or that was left, is not tried again by itself", async () => {
  const first = await connect("ios", { ready: false });
  await first.phase("failed", { reason: "无法连接信令服务，请检查网络后重试", network: true });
  await first.app.wait(60_000);
  expect(first.sessions.length).toBe(1);

  const left = await connect("ipad_os");
  const lost = { reason: "连接已断开，请检查网络后重试", network: true };
  await left.phase("failed", lost);
  await left.app.waitUntil(() => left.sessions.length === 2);
  // Left while the next try waits.
  await left.phase("failed", lost);
  await left.app.press(leave);
  await left.app.wait(60_000);
  expect(left.sessions.length).toBe(2);
});

test("a Mac that locks just as the session starts hears the sound choice once it is unlocked", async () => {
  const { app, sent, phase } = await connect("ipad_os", { ready: false });
  const locked = (locked: boolean) => app.host.send("remoteControl", { type: "session_locked", locked });
  await locked(true);
  await phase("connected");
  expect(sent.filter((m) => m.type === "audio_control")).toEqual([]);
  await locked(false);
  expect(sent.filter((m) => m.type === "audio_control")).toEqual([{ type: "audio_control", enabled: true }]);
});

test("with a real keyboard attached typing just works, except where the text is not for the Mac", async () => {
  const { app, sent, phase, sessions, show } = await connect("ipad_os", { ready: false });
  const keyboard = () => sent.filter((m) => m.type === "keyboard").map((m) => m.on);
  await app.host.send("hardwareKeyboard", { attached: true });
  await phase("connected");
  await app.host.send("windows", [editor]);
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  expect(keyboard()).toEqual([]);
  await show(1600, 1000);
  await app.waitFor("可以操作");
  expect(keyboard()).toEqual([true]);

  // Looking for an app must not type its name into the Mac.
  await app.press("role:button[窗口]");
  await app.waitFor("label:搜索应用");
  expect(keyboard()).toEqual([true, false]);
  await app.press("label:关闭");
  await app.clock!.runFor(500);
  expect(keyboard()).toEqual([true, false, true]);

  // The menu leaves it alone: a real keyboard takes no room.
  await app.press("role:button[更多]");
  await app.waitFor("label:把剪贴板发给对方");
  expect(keyboard()).toEqual([true, false, true]);
  await app.press("label:播放对方的声音");
  await app.clock!.runFor(500);
  expect(keyboard()).toEqual([true, false, true]);

  // Two windows side by side have keyboards of their own.
  await app.press("role:button[窗口]");
  await app.press("label:并排打开 终端");
  await app.clock!.runFor(500);
  expect(keyboard()).toEqual([true, false, true, false]);
  await app.host.send("windowPairClosed");
  expect(keyboard()).toEqual([true, false, true, false, true]);

  // Turned off by hand it stays off, until something else brings the picture back.
  await app.press("role:button[键盘]");
  await app.clock!.runFor(500);
  expect(keyboard().at(-1)).toBe(false);
  await app.host.send("hardwareKeyboard", { attached: true });
  expect(keyboard().at(-1)).toBe(false);
  await app.setLifecycle("inactive");
  await app.host.send("imeDismissed", { focused: false });
  await app.setLifecycle("active");
  expect(keyboard().at(-1)).toBe(true);
  expect(sessions.length).toBe(1);
});

test("two windows that cannot open side by side leave the session as it was, and say why", async () => {
  const tooOld = "那台 Mac 上的 OpenUU 版本太旧，不能并排打开。更新后再试。";
  let asked = 0;
  const { app, sent } = await connect("ipad_os", { pair: () => { asked += 1; throw new Error(tooOld); } });
  const keyboard = () => sent.filter((m) => m.type === "keyboard").map((m) => m.on);
  await app.host.send("hardwareKeyboard", { attached: true });
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  for (const times of [1, 2]) {
    await app.press("role:button[窗口]");
    await app.press("label:并排打开 终端");
    await app.waitFor(tooOld);
    await app.clock!.runFor(500);
    expect(asked).toBe(times);
    expect(app.shows("label:搜索应用")).toBe(false);
    expect(app.shows("可以操作")).toBe(true);
    expect(keyboard().at(-1)).toBe(true);
  }
  await app.clock!.runFor(8_000);
  expect(app.shows(tooOld)).toBe(false);
});

test("a pair that does not open gives back the whole desktop the person had chosen", async () => {
  const failure = "那台 Mac 上的 OpenUU 版本太旧，不能并排打开。更新后再试。";
  const { app, sent } = await connect("ipad_os", { pair: () => { throw new Error(failure); } });
  const desktops = () => sent.filter((m) => m.type === "restore_physical_display").length;
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.press("role:button[窗口]");
  await app.waitFor("label:整个桌面");
  await app.press("label:整个桌面");
  await app.wait(50);
  expect(desktops()).toBe(1);

  await app.press("role:button[窗口]");
  await app.waitFor("label:并排打开 终端");
  await app.press("label:并排打开 终端");
  await app.waitFor(failure);
  expect(desktops()).toBe(2);
  await app.press("role:button[窗口]");
  await app.waitFor("label:整个桌面");
  expect(app.accessibility("label:整个桌面")?.selected).toBe(true);
  await app.press("label:关闭");
});

test("without a real keyboard the one on screen waits for its button and leaves for the window list", async () => {
  const { app, sent, touch } = await connect("ios");
  const keyboard = () => sent.filter((m) => m.type === "keyboard").map((m) => m.on);
  await app.host.send("hardwareKeyboard", { attached: false });
  expect(keyboard()).toEqual([]);
  await app.press("role:button[更多]");
  await app.press("label:直接点");
  await app.clock!.runFor(600);
  const room = app.layout(picture)!;
  await touch(tap(room.width / 4, 100));
  await app.press("role:button[键盘]");
  expect(keyboard()).toEqual([true]);
  // The input method shows what it composes next to the last click.
  const place = sent.filter((m) => m.type === "place").at(-1);
  expect(Math.abs(place.x - (room.x + room.width / 4))).toBeLessThan(1);
  expect(Math.abs(place.y - (room.y + 100))).toBeLessThan(1);
  await app.press("role:button[窗口]");
  await app.waitFor("label:搜索应用");
  expect(keyboard()).toEqual([true, false]);
  await app.press("label:关闭");
  await app.clock!.runFor(500);
  expect(keyboard()).toEqual([true, false]);

  // The menu needs the room too.
  await app.press("role:button[键盘]");
  expect(keyboard()).toEqual([true, false, true]);
  await app.press("role:button[更多]");
  await app.waitFor("label:把剪贴板发给对方");
  expect(keyboard()).toEqual([true, false, true, false]);
});

test("a mouse on an iPad is the Mac's mouse, though UIKit reports its buttons as fingers too", async () => {
  const { app, sent, touch } = await connect("ipad_os");
  const room = app.layout(picture)!;
  const mouse = async (x: number, y: number, button?: "left" | "right", down?: boolean) => {
    await app.host.send("pictureMouse", { x, y, ...(button && { button, down }) });
    await app.wait(32);
  };
  const wheel = () => sent.some((m) => m.type === "wheel");

  // It moves the Mac's pointer without a button. The system draws the one here.
  await mouse(room.width / 4, room.height / 2);
  near(lastPoint(sent).x, 0.25);
  near(lastPoint(sent).y, 0.5);
  expect(buttons(sent)).toEqual([]);
  expect(app.shows("id:local-pointer")).toBe(false);

  // Pressed and moved it drags. The same movement of a finger would scroll.
  await mouse(300, 300, "left", true);
  await touch([finger(1, { type: "down", position: { x: 300, y: 300 } }, { type: "move", position: { x: 340, y: 340 } }, { type: "move", position: { x: 400, y: 400 } }, { type: "up" })]);
  await mouse(400, 400);
  near(lastPoint(sent).x, 400 / room.width);
  expect(buttons(sent)).toEqual(["left down"]);
  await mouse(400, 400, "left", false);
  await app.clock!.runFor(600);
  expect(buttons(sent)).toEqual(["left down", "left up"]);

  // The finger may also be reported first. The other button never clicks with the left one.
  sent.length = 0;
  await touch([finger(1, { type: "down", position: { x: 300, y: 300 } })]);
  await mouse(300, 300, "right", true);
  await app.clock!.runFor(600);
  await mouse(300, 300, "right", false);
  await touch([{ id: 1, actions: [{ type: "up" }] }]);
  await app.clock!.runFor(600);
  expect(buttons(sent)).toEqual(["right down", "right up"]);
  expect(wheel()).toBe(false);

  // A finger works as before afterwards.
  sent.length = 0;
  await touch(tap(200, 200));
  expect(buttons(sent)).toEqual(["left down", "left up"]);

  // Locked in the middle of a press: the button still comes up, and then nothing gets through.
  sent.length = 0;
  await mouse(300, 300, "left", true);
  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await mouse(300, 300, "left", false);
  expect(buttons(sent)).toEqual(["left down", "left up"]);
  await mouse(300, 300, "left", true);
  await mouse(300, 300, "left", false);
  await mouse(500, 500);
  expect(buttons(sent)).toEqual(["left down", "left up"]);
  near(lastPoint(sent).x, 300 / room.width);
});

test("a trackpad or wheel over the picture scrolls it, and glides on when let go", async () => {
  const { app, sent } = await connect("ipad_os");
  const down = () => sent.filter((m) => m.type === "wheel").reduce((sum, m) => sum + m.dy, 0);
  await app.host.send("pictureScroll", { dx: 0, dy: 12 });
  await app.clock!.runFor(300);
  near(down(), 12);
  await app.host.send("pictureScroll", { dx: 0, dy: 4, vx: 0, vy: 1200 });
  await app.clock!.runFor(1_500);
  expect(down()).toBeGreaterThan(100);
  const settled = down();
  await app.clock!.runFor(1_000);
  expect(down()).toBe(settled);

  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await app.host.send("pictureScroll", { dx: 0, dy: 50 });
  await app.clock!.runFor(100);
  expect(down()).toBe(settled);
});

test("a mouse button press in the middle of a finger drag does not strand the Mac's left button", async () => {
  const { app, sent, touch } = await connect("ipad_os");
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 500 }, { type: "move", position: { x: 430, y: 400 } })]);
  expect(buttons(sent)).toEqual(["left down"]);
  await app.host.send("pictureMouse", { x: 430, y: 400, button: "right", down: true });
  await touch([finger(1, { type: "up" })]);
  await app.host.send("pictureMouse", { x: 430, y: 400, button: "right", down: false });
  expect(buttons(sent)).toEqual(["left down", "left up", "right down", "right up"]);
});

test("closing a pair opened from the whole desktop returns to that desktop once", async () => {
  const { app, sent } = await connect("ipad_os");
  const desktops = () => sent.filter((m) => m.type === "restore_physical_display").length;
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.press("role:button[窗口]");
  await app.waitFor("label:整个桌面");
  await app.press("label:整个桌面");
  await app.wait(50);
  await app.press("role:button[窗口]");
  await app.waitFor("label:并排打开 终端");
  await app.press("label:并排打开 终端");
  await app.wait(80);
  const beforeClose = desktops();

  await app.host.send("windowPairClosed", {});
  await app.wait(30);
  expect(desktops()).toBe(beforeClose + 1);
  await app.host.send("windowPairClosed", {});
  await app.wait(30);
  expect(desktops()).toBe(beforeClose + 1);
  await app.press("role:button[窗口]");
  await app.waitFor("label:整个桌面");
  expect(app.accessibility("label:整个桌面")?.selected).toBe(true);
  await app.press("label:关闭");
});

test("overlapping left and right mouse buttons each release cleanly in any order", async () => {
  const { app, sent } = await connect("ipad_os");
  await app.host.send("pictureMouse", { x: 400, y: 400, button: "left", down: true });
  await app.host.send("pictureMouse", { x: 400, y: 400, button: "right", down: true });
  await app.host.send("pictureMouse", { x: 400, y: 400, button: "left", down: false });
  await app.host.send("pictureMouse", { x: 400, y: 400, button: "right", down: false });
  expect(buttons(sent)).toEqual(["left down", "right down", "left up", "right up"]);
});

test("a clipboard send that the wire rejects says it did not arrive", async () => {
  const { app } = await connect("ipad_os", {
    clipboard: "一段文字",
    sendControl: (data: any) => {
      if (data.type === "clipboard_text") throw new Error("peer closed");
      return { ok: true };
    },
  });
  await app.press("role:button[更多]");
  await app.press("label:把剪贴板发给对方");
  await app.waitFor("没能发到对方的剪贴板，请确认连接正常后再试");
  expect(app.shows("已发到对方的剪贴板，在那边粘贴就行")).toBe(false);
});

test("a clipboard send finishing after the session changed never says it arrived", async () => {
  let current: App;
  let switched = false;
  const { app, sessions } = await connect("ipad_os", {
    clipboard: "一段文字",
    sendControl: async (data: any) => {
      if (data.type !== "clipboard_text" || switched) return { ok: true };
      switched = true;
      await current.press(leave);
      await current.waitFor(mac.hostName);
      await current.press(mac.hostName);
      await current.waitFor(leave);
      await current.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60 });
      await current.host.send("windows", [editor, { ...editor, is_on_virtual_display: true }]);
      const room = current.layout(picture)!;
      await current.host.send("videoSize", { streamId: sessions.at(-1).streamId, width: room.width * 2, height: room.height * 2 });
      await current.host.send("windows", [{ ...editor, is_on_virtual_display: true }]);
      await current.waitFor("可以操作");
      return { ok: true };
    },
  });
  current = app;
  await app.press("role:button[更多]");
  await app.press("label:把剪贴板发给对方");
  await app.waitFor("没能发到对方的剪贴板，请确认连接正常后再试");
  expect(app.shows("已发到对方的剪贴板，在那边粘贴就行")).toBe(false);
  expect(sessions.length).toBe(2);
});

test("the Mac's name in a session opens the other Macs, and a second tap switches without going home", async () => {
  for (const platform of ["ios", "ipad_os"] as const) {
    const prefs = { macs: { [studio.hostId]: { at: 1, desktop: true } } };
    const { app, order, sessions } = await connect(platform, { macs: [mac, studio], prefs });
    const current = () => app.accessibility("role:button[换一台 Mac]")?.value;
    expect(current()).toBe(mac.hostName);
    order.length = 0;

    // Looking, closing again, or pressing the Mac on screen leaves the session alone.
    for (const leaveBy of ["role:button[关闭]", mac.hostName]) {
      await app.press("role:button[换一台 Mac]");
      await app.waitFor(studio.hostName);
      await app.clock!.runFor(600);
      expect(app.shows("当前")).toBe(true);
      // A sheet from the bottom on a phone, a panel at the side on an iPad.
      const row = app.layout(`role:button[${studio.hostName}]`)!;
      if (platform === "ios") expect(row.y).toBeGreaterThan(devices.ios.height / 2);
      else expect(row.x).toBeGreaterThan(devices.ipad_os.width / 2);
      await app.press(leaveBy);
      await app.clock!.runFor(600);
      expect(app.shows(studio.hostName)).toBe(false);
    }
    expect(order).toEqual([]);
    expect(app.shows("可以操作")).toBe(true);

    await switchTo(app, studio.hostName);
    expect(order).toEqual(["disconnect", `attach ${studio.hostId}`]);
    const session = sessions.at(-1);
    expect(session.hostPubkeyB64).toBe(studio.hostPubkeyB64);
    expect(session.streamId).not.toBe(sessions[0].streamId);
    // Each Mac keeps its own choice of window or desktop.
    expect(JSON.parse(session.viewportJson).virtual_display).toBe(false);
    expect(current()).toBe(studio.hostName);
    expect(app.shows("role:button[取消]")).toBe(true);
    expect(app.shows("可以控制的 Mac")).toBe(false);

    await app.clock!.runFor(600);
    await switchTo(app, mac.hostName);
    expect(JSON.parse(sessions.at(-1).viewportJson).virtual_display).toBe(true);
  }
});

test("nothing held or still moving on one Mac reaches the next", async () => {
  const { app, order, sent, show, phase, touch } = await connect("ipad_os", { macs: [mac, studio], prefs: { macs: {}, keyBar: true } });
  const ready = async () => {
    await phase("connected");
    await show(1600, 1000);
    await app.waitFor("可以操作");
    sent.length = 0;
  };
  const next = async (target: typeof mac) => {
    order.length = 0;
    await switchTo(app, target.hostName);
  };
  const lift = () => touch([{ id: 1, actions: [{ type: "up" }] }]);

  // 「按住左键」, then a click of the other button: the left one is still down there.
  await app.press("role:button[按住左键]");
  await app.host.send("pictureMouse", { x: 300, y: 300, button: "right", down: true });
  await app.host.send("pictureMouse", { x: 300, y: 300, button: "right", down: false });
  await next(studio);
  expect(order).toEqual(["left up", "disconnect", `attach ${studio.hostId}`]);
  await ready();
  expect(app.shows("role:button[松开左键]")).toBe(false);

  // A drag under way: its button comes up on the Mac it was pressed on.
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 600 }, { type: "move", position: { x: 440, y: 400 } })]);
  expect(order.at(-1)).toBe("left down");
  await next(mac);
  expect(order).toEqual(["left up", "disconnect", `attach ${mac.hostId}`]);
  await ready();
  await lift();
  expect(sent).toEqual([]);

  // A finger held still would be a right click on lifting.
  await touch([finger(1, { type: "down", position: { x: 400, y: 400 } }, { type: "pause", duration: 600 })]);
  await next(studio);
  await ready();
  await lift();
  expect(sent).toEqual([]);

  // A flick still gliding.
  await app.host.send("pictureScroll", { dx: 0, dy: 4, vx: 0, vy: 1200 });
  await next(mac);
  await ready();
  await app.clock!.runFor(1_000);
  expect(sent).toEqual([]);

  // Fingers work as before on the Mac that is now on screen.
  await touch(tap(200, 200));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
});

test("what the last Mac still reports changes nothing on the next one", async () => {
  const { app, sent, sessions } = await connect("ios", { macs: [mac, studio] });
  await switchTo(app, studio.hostName);
  const [before, now] = sessions.map((session) => session.streamId);
  sent.length = 0;
  const status = (streamId: string, phase: string, more: Record<string, unknown> = {}) =>
    app.host.send("sessionStatus", { streamId, phase, path: "direct", ...more });
  const control = (streamId: string, message: Record<string, unknown>) => app.host.send("remoteControl", { streamId, ...message });

  await status(before, "connected", { rttMs: 99 });
  await control(before, { type: "session_locked", locked: true });
  await control(before, { type: "window_list", windows: [editor] });
  await status(before, "failed", { reason: "连接已中断，请重新连接" });
  expect(app.shows("只能看")).toBe(false);
  expect(app.shows(`和「${studio.hostName}」断开了`)).toBe(false);
  expect(app.count("正在连接…")).toBe(2);
  expect(sent).toEqual([]);

  await status(now, "connected", { rttMs: 8 });
  await control(now, { type: "window_list", windows: [editor] });
  expect(sent.filter((m) => m.type === "switch_window").length).toBe(1);
  await status(now, "failed", { reason: "连接已中断，请重新连接" });
  expect(app.shows(`和「${studio.hostName}」断开了`)).toBe(true);
});

test("the wait for one Mac is not counted against the next", async () => {
  const { app } = await connect("ios", { ready: false, macs: [mac, studio] });
  await app.clock!.runFor(9_000);
  await switchTo(app, studio.hostName);
  await app.clock!.runFor(2_000);
  expect(app.shows("text:/等得有点久/")).toBe(false);
  await app.clock!.runFor(9_000);
  expect(app.shows("text:/等得有点久/")).toBe(true);
});

test("choosing another Mac takes the keyboard off the one on screen", async () => {
  const { app, sent } = await connect("ipad_os", { macs: [mac, studio] });
  const keyboard = () => sent.filter((m) => m.type === "keyboard").map((m) => m.on);
  await app.host.send("hardwareKeyboard", { attached: true });
  expect(keyboard()).toEqual([true]);
  await app.press("role:button[换一台 Mac]");
  await app.waitFor(studio.hostName);
  expect(keyboard()).toEqual([true, false]);
  await app.press("role:button[关闭]");
  await app.clock!.runFor(600);
  expect(keyboard()).toEqual([true, false, true]);

  // Choosing one does not bring it back for the Mac being left.
  await switchTo(app, studio.hostName);
  await app.clock!.runFor(600);
  expect(keyboard()).toEqual([true, false, true, false]);
});

test("a Mac paired just now is offered along with the others, and one Mac alone offers none", async () => {
  const { app, sessions, order } = await connect("ios");
  expect(app.shows("role:button[换一台 Mac]")).toBe(false);
  await app.press(leave);
  await app.waitFor("添加 Mac");
  await app.press("添加 Mac");
  await app.paste("label:Mac 授权码", { text: "12345678" });
  await app.waitFor(leave);
  expect(sessions.at(-1).hostId).toBe(studio.hostId);
  order.length = 0;
  await switchTo(app, mac.hostName);
  expect(order).toEqual(["disconnect", `attach ${mac.hostId}`]);
});

const dropped = { reason: "连接已断开，请检查网络后重试", network: true };

/** A session on a computer, its phases reported as the Mac client reports them. */
async function connectMac(options: { prefs?: unknown } = {}) {
  const sessions: any[] = [];
  const sent: any[] = [];
  /** What the app said about syncing what is copied. */
  const clipboard: boolean[] = [];
  const app = await open("../App.tsx", {
    platform: "macos", width: 860, height: 620, clock: {},
    storage: options.prefs ? { "openuu.prefs": JSON.stringify(options.prefs) } : {},
    modules: { "openuu/native": {
      "RemoteApplication.currentTarget": null,
      "OpenuuAuth.serviceSettings": JSON.stringify(settings),
      "OpenuuAuth.pairedHostStatus": "online",
    } },
    host: {
      params: { platform: "mac_os" },
      handlers: {
        "openuu.account.loadLocalState": { signedIn: false, state: null },
        "openuu.attachSession": (data: unknown) => { sessions.push(data); return { ok: true }; },
        "openuu.sendControl": (data: unknown) => { sent.push(data); return { ok: true }; },
        "openuu.setClipboardSync": (data: any) => { clipboard.push(data.enabled); return { ok: true }; },
        "openuu.disconnectSession": { ok: true },
      },
    },
  });
  await app.waitFor(mac.hostName);
  await app.press(mac.hostName);
  await app.waitFor(leave);
  const phase = (phase: string, more: Record<string, unknown> = {}) => app.host.send("sessionStatus", { phase, path: "direct", ...more });
  const sync = async (state: string, more: Record<string, unknown> = {}) => {
    await app.host.send("clipboardSync", { state, ...more });
    await app.wait(30);
  };
  return { app, sessions, sent, phase, sync, clipboard };
}

const clipboardSwitch = "role:button[同步剪贴板]";

test("what is copied is shared with a Mac that syncs it, until switched off", async () => {
  const first = await connectMac();
  await first.phase("connected");
  // Only a Mac that says that it syncs gets the switch.
  expect(first.app.shows(clipboardSwitch)).toBe(false);
  await first.sync("available");
  expect(String(first.app.accessibility(clipboardSwitch)?.pressed)).toBe("true");
  expect(first.clipboard).toEqual([true]);
  await first.app.press(clipboardSwitch);
  expect(String(first.app.accessibility(clipboardSwitch)?.pressed)).toBe("false");
  expect(first.clipboard).toEqual([true, false]);

  // Remembered, for the next session too.
  const next = await connectMac({ prefs: JSON.parse(first.app.storage()["openuu.prefs"]) });
  await next.phase("connected");
  await next.sync("available");
  expect(next.clipboard).toEqual([false]);
});

test("a large copy says how far it is, and one too large says why it did not arrive", async () => {
  const { app, phase, sync } = await connectMac();
  await phase("connected");
  await sync("available");
  await sync("receiving", { done: 100, total: 400 });
  expect(app.shows("接收剪贴板")).toBe(false);
  await sync("receiving", { done: 50_000_000, total: 100_000_000 });
  expect(app.shows("接收剪贴板")).toBe(true);
  expect(app.shows("text:/50\\.0 MB \\/ 100\\.0 MB · 50%/")).toBe(true);
  await sync("sending", { done: 10_000_000, total: 40_000_000 });
  expect(app.shows("发送剪贴板")).toBe(true);
  expect(app.shows("接收剪贴板")).toBe(false);
  await sync("idle");
  expect(app.shows("发送剪贴板")).toBe(false);
  await sync("too_big");
  expect(app.shows("复制的内容太大，没有同步：文件最多 500 MB，文字和图片最多 64 MB")).toBe(true);
});

test("a copy too small to matter shows nothing, and one still under way after half a second gets its card", async () => {
  const { app, phase, sync } = await connectMac();
  await phase("connected");
  await sync("available");
  await sync("receiving", { done: 100_000, total: 500_000 });
  // The helper waits 30 ms after each event itself.
  await app.clock!.runFor(469);
  expect(app.shows("接收剪贴板")).toBe(false);
  await app.clock!.runFor(1);
  expect(app.shows("接收剪贴板")).toBe(true);
  await sync("idle");
  expect(app.shows("接收剪贴板")).toBe(false);
  // Over before the half second: nothing is said, not even that it arrived.
  await sync("receiving", { done: 100_000, total: 500_000 });
  await sync("done", { sending: false });
  await sync("idle");
  await app.clock!.runFor(1_000);
  expect(app.shows("可以粘贴了")).toBe(false);
});

test("a copy that arrives says so with the card, which fades away by itself", async () => {
  const { app, phase, sync } = await connectMac();
  await phase("connected");
  await sync("available");
  await sync("receiving", { done: 99_500_000, total: 100_000_000 });
  await sync("done", { sending: false });
  await sync("idle");
  expect(app.shows("可以粘贴了")).toBe(true);
  expect(app.shows("在这台电脑上粘贴就行。")).toBe(true);
  await app.clock!.runFor(2_500);
  await app.clock!.runFor(300);
  expect(app.shows("可以粘贴了")).toBe(false);
  await sync("sending", { done: 1_000_000, total: 100_000_000 });
  await sync("done", { sending: true });
  await sync("idle");
  expect(app.shows("在那台 Mac 上粘贴就行。")).toBe(true);
});

test("a copy that ends without having arrived promises nothing, however far it got", async () => {
  const { app, phase, sync } = await connectMac();
  await phase("connected");
  await sync("available");
  // Something newer was copied on the other computer, which keeps that.
  await sync("sending", { done: 100_000_000, total: 100_000_000 });
  expect(app.shows("发送剪贴板")).toBe(true);
  await sync("idle");
  expect(app.shows("可以粘贴了")).toBe(false);
  expect(app.shows("发送剪贴板")).toBe(false);
});

test("a copy that begins while the last one's card is still up keeps its own card", async () => {
  const { app, phase, sync } = await connectMac();
  await phase("connected");
  await sync("available");
  await sync("receiving", { done: 99_500_000, total: 100_000_000 });
  await sync("done", { sending: false });
  await sync("idle");
  expect(app.shows("可以粘贴了")).toBe(true);
  await app.clock!.runFor(1_000);
  await sync("sending", { done: 10_000_000, total: 40_000_000 });
  // The first card would have faded and gone by now.
  await app.clock!.runFor(2_000);
  expect(app.shows("发送剪贴板")).toBe(true);
  expect(app.shows("可以粘贴了")).toBe(false);
});

test("a copy the other Mac is asked to allow is said so, and its refusal named", async () => {
  const { app, phase, sync } = await connectMac();
  await phase("connected");
  await sync("available");
  await sync("failed");
  expect(app.shows("复制的内容没有同步过去")).toBe(true);
  await sync("idle");
  await sync("waiting");
  expect(app.shows("等待对方允许粘贴")).toBe(true);
  await sync("failed");
  expect(app.shows("等待对方允许粘贴")).toBe(false);
  expect(app.shows("对方没有允许粘贴，复制的内容没有同步过去")).toBe(true);
  // Once the wait is over, a failure is the plain one again.
  await sync("idle");
  await sync("failed");
  expect(app.shows("复制的内容没有同步过去")).toBe(true);
});

test("what the status has no room for is left out whole, never cut off", async () => {
  const parts = ["可以操作", "直连 42 ms", "· 60 fps · 8.0 Mbps"];
  /** How wide each part is with all the room there could be. */
  const full: Record<string, number> = {};
  for (const width of [1600, 500, 640, 760, 960, 980]) {
    const { app, phase, sync } = await connectMac();
    // The app sizes its window itself, so it is resized as a person does.
    await app.setViewport(width, 620);
    await phase("connected", { rttMs: 42, fps: 60, bitrateKbps: 8000 });
    await sync("available");
    const shown: string[] = [];
    for (const text of parts) {
      const at = app.layout(text);
      if (!at || at.clipped) continue;
      full[text] ??= at.width;
      shown.push(text);
      expect([width, text, at.width]).toEqual([width, text, full[text]]);
    }
    // In the order they matter.
    expect([width, shown]).toEqual([width, parts.slice(0, shown.length)]);
    expect([width, shown.length >= (width >= 640 ? 2 : 1)]).toEqual([width, true]);
    if (width === 1600) expect(shown).toEqual(parts);
    for (const button of [leave, "role:button[窗口]", clipboardSwitch, "role:button[快捷键发给对方]"]) {
      const at = app.layout(button)!;
      expect([width, button, at.x >= 0 && at.x + at.width <= width]).toEqual([width, button, true]);
    }
  }
});

test("a status word with no room for all of it is shortened, not cut through", async () => {
  const { app, phase } = await connectMac();
  await app.setViewport(270, 240);
  await phase("reconnecting");
  // The status bar's words come before those of the notice over the picture.
  const words = app.layout("text:网络中断，正在重连… >> nth=0")!;
  expect([words.clipped, words.x + words.width <= 270]).toEqual([false, true]);
});

test("a small window on a Mac keeps the switches it has no room for in one menu", async () => {
  const { app, phase, sync, clipboard } = await connectMac();
  await app.setViewport(320, 240);
  await phase("connected");
  await sync("available");
  for (const button of [leave, "role:button[窗口]", "role:button[画面和声音]", "role:button[快捷键发给对方]"]) {
    const at = app.layout(button)!;
    expect([button, at.x >= 0 && at.x + at.width <= 320]).toEqual([button, true]);
  }
  expect(app.layout("可以操作")!.clipped).toBe(false);
  await app.press("role:button[画面和声音]");
  await app.waitFor("label:同步剪贴板");
  await app.press("label:同步剪贴板");
  expect(clipboard).toEqual([true, false]);
});

test("only between two Macs is what is copied shared", async () => {
  for (const hostPlatform of ["windows", "mac_os"]) {
    const asked: unknown[] = [];
    const app = await open("../App.tsx", {
      width: 860, height: 620,
      host: {
        params: { platform: "macos", formFactor: "desktop", initialScreen: "control", hostPlatform },
        handlers: { "openuu.sendControl": () => ({ ok: true }), "openuu.setClipboardSync": (data: unknown) => { asked.push(data); return { ok: true }; } },
      },
    });
    await app.waitFor(leave);
    await app.host.send("clipboardSync", { state: "available" });
    await app.wait(30);
    expect(app.shows(clipboardSwitch)).toBe(hostPlatform === "mac_os");
  }
});

test("only a try the app makes by itself says that it resumes", async () => {
  const { app, sessions, phase } = await connect("ios");
  await phase("failed", dropped);
  await app.wait(1_100);
  await phase("failed", { reason: "另一台已配对设备接管了会话" });
  await app.press("重新连接");
  expect(sessions.map((session) => session.resume)).toEqual([false, true, false]);
});

test("a lost link is tried again at once, and then every two seconds at the most", async () => {
  const { app, sessions, phase } = await connectMac();
  await phase("connected");
  const waits: number[] = [];
  for (let tries = 1; tries <= 5; tries++) {
    await phase("failed", dropped);
    let waited = 0;
    while (sessions.length === tries) {
      await app.clock!.runFor(100);
      waited += 100;
    }
    waits.push(waited);
  }
  expect(waits).toEqual([0, 1_000, 2_000, 2_000, 2_000]);
});

test("a computer that slept past the window does not take the Mac back by itself", async () => {
  // A short nap is within it.
  const napped = await connectMac();
  await napped.phase("connected");
  await napped.app.clock!.fastForward(60_000);
  await napped.phase("failed", dropped);
  await napped.app.wait(1_100);
  expect(napped.sessions.length).toBe(2);

  // Asleep while the next try waits.
  const waiting = await connectMac();
  await waiting.phase("connected");
  await waiting.phase("failed", dropped);
  await waiting.app.wait(100);
  await waiting.phase("failed", dropped);
  await waiting.app.clock!.fastForward(3_600_000);
  await waiting.app.wait(60_000);
  expect(waiting.sessions.length).toBe(2);
  expect(waiting.app.shows("role:button[重新连接]")).toBe(true);

  // Asleep while connected: what is heard on waking opens no window.
  const asleep = await connectMac();
  await asleep.phase("connected");
  await asleep.app.clock!.fastForward(3_600_000);
  // The client may still report what was so before it slept.
  await asleep.phase("connected");
  await asleep.phase("failed", dropped);
  await asleep.app.wait(60_000);
  expect(asleep.sessions.length).toBe(1);
  expect(asleep.app.shows("role:button[重新连接]")).toBe(true);
});

test("time a phone spends away does not count, also with a try on its way", async () => {
  const { app, sessions, phase } = await connect("ios");
  await phase("failed", dropped);
  await app.wait(1_100);
  expect(sessions.length).toBe(2);
  // Away longer than the window, and the try is heard to fail once the app is back.
  await app.setLifecycle("background");
  await app.clock!.fastForward(180_000);
  await app.setLifecycle("active");
  await phase("failed", dropped);
  await app.wait(2_100);
  expect(sessions.length).toBe(3);
  // Or before the app is in front again.
  await app.setLifecycle("background");
  await app.clock!.fastForward(180_000);
  await phase("failed", dropped);
  await app.setLifecycle("active");
  await app.wait(4_100);
  expect(sessions.length).toBe(4);
});

test("a computer comes back to the window it was showing once its picture is there", async () => {
  const { app, sessions, sent, phase } = await connectMac();
  const terminal = { ...editor, window_id: 8, app_name: "终端" };
  const switches = () => sent.filter((m) => m.type === "switch_window");
  await phase("connected");
  await app.host.send("windows", [editor, terminal]);
  await app.press("role:button[窗口]");
  await app.press("label:终端");
  await app.host.send("windows", [{ ...terminal, is_on_virtual_display: true }, editor]);
  await phase("failed", dropped);
  await app.wait(1_100);
  // The first try fails as well.
  await phase("failed", dropped);
  await app.wait(2_100);
  expect(sessions.length).toBe(3);
  sent.length = 0;
  // The list may come before the picture, and the Mac client drops a switch sent then.
  await app.host.send("windows", [editor, terminal]);
  expect(switches()).toEqual([]);
  await phase("connected");
  expect(switches()).toEqual([{ type: "switch_window", window_id: 8, font_delta: 0 }]);
});

test("a Face ID prompt during a try does not start the reconnect window over", async () => {
  const { app, phase } = await connect("ios");
  await phase("failed", dropped);
  let tries = 0;
  while (!app.shows("role:button[重新连接]") && tries < 30) {
    tries += 1;
    await app.wait(8_100);
    // The prompt of the try has the app inactive for a moment.
    await app.setLifecycle("inactive");
    await app.setLifecycle("active");
    await phase("failed", dropped);
  }
  expect(tries).toBeLessThan(30);
});

test("the Macs listed over a session stay in their places when that session connects", async () => {
  const office = { ...mac, hostId: "mac-office", hostName: "办公室 Mac", hostPubkeyB64: "OFFICE_KEY", fingerprint: "11-22-33" };
  const prefs = { macs: { [studio.hostId]: { at: 2 }, [office.hostId]: { at: 1 } } };
  const { app, phase } = await connect("ios", { ready: false, macs: [mac, studio, office], prefs });
  const top = (name: string) => app.layout(`role:button[${name}]`)!.y;
  const order = () => [mac, studio, office].map((m) => m.hostName).sort((a, b) => top(a) - top(b));
  await app.press("role:button[换一台 Mac]");
  await app.waitFor(studio.hostName);
  await app.clock!.runFor(600);
  expect(order()).toEqual([studio.hostName, office.hostName, mac.hostName]);
  await phase("connected");
  expect(order()).toEqual([studio.hostName, office.hostName, mac.hostName]);
  // Opened again, the one in use comes first.
  await app.press("role:button[关闭]");
  await app.clock!.runFor(600);
  await app.press("role:button[换一台 Mac]");
  await app.waitFor(studio.hostName);
  await app.clock!.runFor(600);
  expect(order()).toEqual([mac.hostName, studio.hostName, office.hostName]);
});

test("a locked Mac that takes input stays usable, shows a short banner, and still cannot switch windows", async () => {
  const { app, sent, touch } = await connect("ipad_os", { prefs: { macs: {}, keyBar: true } });
  const banner = "那台 Mac 已锁屏，输入它的登录密码即可解锁";
  await app.host.send("remoteControl", { type: "session_locked", locked: true, controllable: true });
  await app.waitFor(`text:/${banner}/`);
  expect(app.shows("只能看")).toBe(false);
  expect(app.shows("可以操作")).toBe(true);
  expect(app.enabled("role:button[键盘]")).toBe(true);
  expect(app.enabled("role:button[窗口]")).toBe(false);

  // Pointer and keyboard still go to the Mac.
  await touch(tap(200, 200));
  expect(buttons(sent)).toEqual(["left down", "left up"]);
  await app.press("role:button[回车键]");
  expect(sent.filter((m) => m.type === "key_event").map((m) => m.action)).toEqual(["down", "up"]);

  // A later report from the Mac keeps saying its lock screen takes input.
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60, lockScreen: true });
  await app.waitFor(`text:/${banner}/`);
  expect(app.shows("可以操作")).toBe(true);

  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.wait(30);
  expect(app.shows(banner)).toBe(false);
  expect(app.enabled("role:button[窗口]")).toBe(true);
});

test("while the lock screen is up no window opens or display switches, and the first window opens after unlock", async () => {
  const { app, sent, phase, show } = await connect("ios", { ready: false });
  await phase("connected");
  await show(786, 1422);
  await app.waitFor("可以操作");
  await app.host.send("remoteControl", { type: "session_locked", locked: true, controllable: true });
  await app.waitFor("text:/那台 Mac 已锁屏/");
  expect(app.enabled("role:button[窗口]")).toBe(false);
  await app.host.send("windows", [editor, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.wait(50);
  expect(sent.filter((m) => m.type === "switch_window")).toEqual([]);
  expect(sent.some((m) => m.type === "restore_physical_display")).toBe(false);

  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.waitFor("正在打开「编辑器」…");
  expect(sent.filter((m) => m.type === "switch_window")).toEqual([{ type: "switch_window", window_id: 7, font_delta: 2 }]);
  expect(app.enabled("role:button[窗口]")).toBe(true);
});

test("a switch asked for just before the lock is made once unlocked, not while locked", async () => {
  const { app, sent } = await connect("ipad_os");
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.press("role:button[窗口]");
  await app.waitFor("label:终端");
  await app.press("label:终端");
  await app.press("label:关闭");
  const switches = () => sent.filter((m) => m.type === "switch_window");
  expect(switches()).toEqual([{ type: "switch_window", window_id: 8, font_delta: 0 }]);

  await app.host.send("remoteControl", { type: "session_locked", locked: true, controllable: true });
  await app.waitFor("text:/那台 Mac 已锁屏/");
  const beforeLock = sent.length;
  await app.clock!.runFor(1_100);
  expect(sent.slice(beforeLock).some((m) => m.type === "switch_window" || m.type === "request_windows")).toBe(false);

  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.wait(30);
  expect(switches()).toEqual([
    { type: "switch_window", window_id: 8, font_delta: 0 },
    { type: "switch_window", window_id: 8, font_delta: 0 },
  ]);
});

test("the clipboard cannot be sent while the Mac is locked", async () => {
  const { app } = await connect("ipad_os");
  await app.host.send("remoteControl", { type: "session_locked", locked: true, controllable: true });
  await app.waitFor("text:/那台 Mac 已锁屏/");
  await app.press("role:button[更多]");
  await app.waitFor("label:把剪贴板发给对方");
  expect(app.accessibility("label:把剪贴板发给对方")?.disabled).toBe(true);
});

test("a switch held back by the lock is made once the picture is there again after unlocking", async () => {
  const { app, sent } = await connect("ipad_os");
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.press("role:button[窗口]");
  await app.waitFor("label:终端");
  await app.press("label:终端");
  await app.press("label:关闭");
  await app.host.send("remoteControl", { type: "session_locked", locked: true, controllable: true });
  await app.waitFor("text:/那台 Mac 已锁屏/");
  // Longer locked than a switch may take.
  await app.clock!.runFor(25_000);
  // The capture starts over on unlocking, so the lock is gone before the picture is back.
  await app.host.send("sessionStatus", { phase: "waiting_video", path: "direct", rttMs: 8, fps: 0, lockScreen: false });
  await app.clock!.runFor(1_000);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60 });
  await app.wait(30);
  expect(sent.filter((m) => m.type === "switch_window").map((m) => m.window_id)).toEqual([8, 8]);
});

test("the windows are asked for anew after unlocking, as the locked Mac named none", async () => {
  const { app, sent } = await connect("ipad_os", { prefs: { macs: { [mac.hostId]: { at: 1, desktop: true } } } });
  await app.host.send("remoteControl", { type: "session_locked", locked: true, controllable: true });
  await app.host.send("windows", []);
  await app.waitFor("text:/那台 Mac 已锁屏/");
  const beforeUnlock = sent.length;
  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.wait(30);
  expect(sent.slice(beforeUnlock).filter((m) => m.type === "request_windows")).toHaveLength(1);
});

const savedPrivacy = (app: App): unknown =>
  JSON.parse(app.storage()["openuu.prefs"] ?? "{}").macs?.[mac.hostId]?.privacyScreen;

test("the desktop toolbar switches the privacy screen on only once the Mac confirms", async () => {
  const { app, sent, phase } = await connectMac();
  await phase("connected");
  await app.waitFor("role:button[防窥屏]");
  expect(app.accessibility("role:button[防窥屏]")?.description).toBe("那台 Mac 的屏幕变黑，只有这里看得到画面");
  await app.press("role:button[防窥屏]");
  expect(sent.filter((m) => m.type === "privacy_screen")).toEqual([{ type: "privacy_screen", enabled: true }]);
  await app.wait(10);
  expect(savedPrivacy(app)).not.toBe(true);
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(savedPrivacy(app)).toBe(true);
  await app.press("role:button[防窥屏]");
  expect(sent.filter((m) => m.type === "privacy_screen")).toEqual([
    { type: "privacy_screen", enabled: true },
    { type: "privacy_screen", enabled: false },
  ]);
});

test("the privacy switch shows on only once the Mac confirms, and remembers the choice for that Mac", async () => {
  const { app, sent, phase, show } = await connect("ipad_os", { ready: false });
  await phase("connected");
  await show(1600, 1000);
  await app.waitFor("可以操作");
  const privacy = () => sent.filter((m) => m.type === "privacy_screen").map((m) => m.enabled);

  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.shows("text:/那台 Mac 的屏幕变黑，只有这里看得到画面/")).toBe(true);
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
  await app.press("label:防窥屏");
  expect(privacy()).toEqual([true]);
  await app.wait(10);
  expect(savedPrivacy(app)).not.toBe(true);

  // The switch stays off until the Mac confirms what holds.
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(app.accessibility("label:防窥屏")?.checked).toBe("true");
  expect(savedPrivacy(app)).toBe(true);
  await app.press("label:防窥屏");
  expect(privacy()).toEqual([true, false]);
  await app.wait(10);
  expect(savedPrivacy(app)).toBe(false);
  // A Mac that could not light its screens again still has them black: the choice stays off.
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(savedPrivacy(app)).toBe(false);

  // Turning it off waits for the Mac too: it still shows on until the Mac says so.
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.checked).toBe("true");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false });
  await app.wait(30);
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
});

test("a Mac that cannot black out its screens says so, as does one that lights them again by itself", async () => {
  const { app, phase } = await connectMac();
  await phase("connected");
  await app.waitFor("role:button[防窥屏]");
  await app.press("role:button[防窥屏]");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false });
  await app.waitFor("text:/开不了防窥屏/");

  await app.press("role:button[防窥屏]");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false });
  await app.waitFor("text:/防窥屏关掉了/");
  // Someone there lit the screens: the next connection asks for black ones again.
  expect(savedPrivacy(app)).toBe(true);
});

test("a Mac that does not answer the privacy request is called too old for it", async () => {
  const { app } = await connect("ios");
  await app.press("role:button[更多]");
  await app.press("label:防窥屏");
  // A Mac still starting its capture answers late.
  await app.clock!.runFor(8_000);
  expect(app.shows("text:/版本太旧/")).toBe(false);
  await app.clock!.runFor(2_500);
  await app.waitFor("text:/OpenUU 版本太旧.*防窥屏/");
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
});

test("a privacy screen the Mac refuses or leaves unanswered is not asked for on the next connection", async () => {
  for (const answer of [false, undefined]) {
    const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: true } } };
    const { app, sent, phase } = await connect("ios", { ready: false, prefs });
    await phase("connected");
    await app.host.send("windows", [editor]);
    expect(sent.filter((m) => m.type === "privacy_screen")).toHaveLength(1);
    if (answer === false) await app.host.send("remoteControl", { type: "privacy_screen", enabled: false });
    else await app.clock!.runFor(10_500);
    await app.wait(10);
    expect(savedPrivacy(app)).toBe(false);
  }
});

test("a privacy request cut off by a lost link is asked again once it is back", async () => {
  const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: true } } };
  const { app, sent, phase } = await connect("ios", { ready: false, prefs });
  const privacy = () => sent.filter((m) => m.type === "privacy_screen").map((m) => m.enabled);
  await phase("connected");
  await app.host.send("windows", [editor]);
  expect(privacy()).toEqual([true]);
  // Longer out of reach than the Mac has to answer: it has refused nothing.
  await phase("reconnecting");
  await app.clock!.runFor(12_000);
  expect(app.shows("text:/版本太旧/")).toBe(false);
  await phase("connected");
  expect(privacy()).toEqual([true, true]);
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(10);
  expect(savedPrivacy(app)).toBe(true);
});

test("a privacy screen the Mac only reports is not remembered as the person's choice", async () => {
  const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: false } } };
  const { app } = await connect("ios", { prefs });
  // Said on a new connection, as after a request to turn it off that never arrived.
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(savedPrivacy(app)).toBe(false);
});

/** A session whose chosen privacy screen is on, until the link fails and is tried again by itself. */
async function privacyThroughALostLink(beforeItFails: (app: App) => Promise<void> = async () => {}) {
  const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: true } } };
  const connected = await connect("ios", { prefs });
  const { app, sent, phase } = connected;
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  await beforeItFails(app);
  const mark = sent.length;
  await phase("failed", { reason: "连接已断开，请检查网络后重试", network: true });
  await app.clock!.runFor(1_500);
  await phase("connected");
  const asked = () => sent.slice(mark).filter((m) => m.type === "privacy_screen").map((m) => m.enabled);
  return { ...connected, asked };
}

test("screens lit at the Mac while the link was down are not blacked out again", async () => {
  const { app, sessions, show, asked } = await privacyThroughALostLink();
  expect(sessions.length).toBe(2);
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false, at_the_mac: true });
  await app.host.send("windows", [editor]);
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }]);
  await show(786, 1422);
  await app.waitFor("text:/防窥屏关掉了/");
  expect(asked()).toEqual([]);
  // The person still wants one, the next time.
  expect(savedPrivacy(app)).toBe(true);
});

test("screens the Mac could not keep black for a returning controller are asked for again", async () => {
  const { app, show, asked } = await privacyThroughALostLink();
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false });
  await app.host.send("windows", [editor]);
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }]);
  await show(786, 1422);
  await app.wait(30);
  // Nobody at the Mac did anything, so nothing says so.
  expect(app.count("那台 Mac 的防窥屏关掉了，那边又能看到屏幕了")).toBe(0);
  expect(asked()).toEqual([true]);
});

test("someone lighting the screens at the Mac does not answer a request still on its way", async () => {
  const { app } = await connect("ios");
  await app.press("role:button[更多]");
  await app.press("label:防窥屏");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false, at_the_mac: true });
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(savedPrivacy(app)).toBe(true);
});

test("a privacy screen turned off as the link failed is turned off once it is back", async () => {
  const { app, asked } = await privacyThroughALostLink(async (app) => {
    await app.press("role:button[更多]");
    await app.press("label:防窥屏");
  });
  // The Mac kept the screens black for the controller it had lost.
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.host.send("windows", [editor]);
  await app.wait(30);
  expect(asked()).toEqual([false]);
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: false });
  await app.wait(10);
  expect(savedPrivacy(app)).toBe(false);
});

test("an answer that comes after the Mac was given up on still counts", async () => {
  const { app } = await connect("ios");
  await app.press("role:button[更多]");
  await app.press("label:防窥屏");
  await app.clock!.runFor(10_500);
  await app.waitFor("text:/版本太旧/");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(savedPrivacy(app)).toBe(true);
});

test("unlocking a Mac that could only be watched asks for nothing again", async () => {
  const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: true } } };
  const { app, sent } = await connect("ios", { prefs });
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  const before = sent.filter((m) => m.type === "privacy_screen").length;
  await app.host.send("remoteControl", { type: "session_locked", locked: true });
  await app.host.send("remoteControl", { type: "session_locked", locked: false });
  await app.wait(30);
  expect(sent.filter((m) => m.type === "privacy_screen")).toHaveLength(before);
});

test("the privacy choice is asked again on connect, and leaving forgets what the Mac confirmed", async () => {
  const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: true } } };
  const { app, sent, sessions, phase, show } = await connect("ios", { ready: false, prefs });
  const privacy = () => sent.filter((m) => m.type === "privacy_screen").map((m) => m.enabled);
  await phase("connected");
  // Not before the Mac has answered: it may say first that someone there lit its screens.
  expect(privacy()).toEqual([]);
  await app.host.send("windows", [editor]);
  expect(privacy()).toEqual([true]);
  await show(786, 1422);
  await app.waitFor("可以操作");
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);
  expect(app.accessibility("label:防窥屏")?.checked).toBe("true");

  await app.press("label:显示鼠标按钮和快捷键");
  await app.clock!.runFor(600);
  await app.press(leave);
  await app.waitFor("可以控制的 Mac");
  await app.press(mac.hostName);
  await app.waitFor(leave);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60 });
  await app.host.send("windows", [editor, { ...editor, is_on_virtual_display: true }]);
  expect(privacy()).toEqual([true, true]);
  const room = app.layout(picture)!;
  await app.host.send("videoSize", { streamId: sessions.at(-1).streamId, width: room.width * 2, height: room.height * 2 });
  await app.waitFor("可以操作");
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
});

test("opening another Mac forgets the confirmed privacy screen, and only a Mac that chose it is asked", async () => {
  const prefs = { macs: { [mac.hostId]: { at: 1, privacyScreen: true }, [studio.hostId]: { at: 2, desktop: true } } };
  const { app, sent, sessions } = await connect("ipad_os", { ready: false, prefs, macs: [mac, studio] });
  const privacy = () => sent.filter((m) => m.type === "privacy_screen").map((m) => m.enabled);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60 });
  await app.host.send("windows", [editor, { ...editor, is_on_virtual_display: true }]);
  const room = app.layout(picture)!;
  await app.host.send("videoSize", { streamId: sessions.at(-1).streamId, width: room.width * 2, height: room.height * 2 });
  await app.waitFor("可以操作");
  await app.host.send("remoteControl", { type: "privacy_screen", enabled: true });
  await app.wait(30);

  await switchTo(app, studio.hostName);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60 });
  expect(privacy()).toEqual([true]);
  await app.host.send("windows", [editor, { ...editor, is_on_virtual_display: true }]);
  const room2 = app.layout(picture)!;
  await app.host.send("videoSize", { streamId: sessions.at(-1).streamId, width: room2.width * 2, height: room2.height * 2 });
  await app.waitFor("可以操作");
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.checked).toBe("false");
  await app.press("label:显示鼠标按钮和快捷键");
  await app.clock!.runFor(600);

  await switchTo(app, mac.hostName);
  await app.host.send("sessionStatus", { phase: "connected", path: "direct", rttMs: 8, fps: 60 });
  await app.host.send("windows", [editor]);
  expect(privacy()).toEqual([true, true]);
});

test("the privacy switch is off while two windows are open side by side", async () => {
  const { app, sent } = await connect("ipad_os");
  await app.host.send("windows", [{ ...editor, is_on_virtual_display: true }, { ...editor, window_id: 8, app_name: "终端" }]);
  await app.press("role:button[窗口]");
  await app.waitFor("label:并排打开 终端");
  await app.press("label:并排打开 终端");
  await app.wait(80);
  await app.press("role:button[更多]");
  await app.waitFor("label:防窥屏");
  expect(app.accessibility("label:防窥屏")?.disabled).toBe(true);
  await app.host.send("windowPairClosed");
  await app.wait(30);
  expect(app.accessibility("label:防窥屏")?.disabled).toBe(false);
  await app.press("label:防窥屏");
  expect(sent.filter((m) => m.type === "privacy_screen")).toEqual([{ type: "privacy_screen", enabled: true }]);
});

test("only a Mac is offered the privacy screen", async () => {
  for (const [hostPlatform, offered] of [["mac_os", true], ["windows", false]] as const) {
    const phone = await open("../App.tsx", {
      host: {
        params: { formFactor: "phone", initialScreen: "control", hostPlatform },
        handlers: {
          "openuu.attachSession": () => ({ ok: true }),
          "openuu.sendControl": () => ({ ok: true }),
          "openuu.disconnectSession": () => ({ ok: true }),
        },
      },
    });
    await phone.press("role:button[更多]");
    await phone.waitFor("label:把剪贴板发给对方");
    expect(phone.shows("label:防窥屏")).toBe(offered);

    const desktop = await open("../App.tsx", {
      width: 860, height: 620,
      host: {
        params: { formFactor: "desktop", initialScreen: "control", hostPlatform },
        handlers: { "openuu.sendControl": () => ({ ok: true }) },
      },
    });
    await desktop.waitFor("role:button[断开]");
    expect(desktop.shows("role:button[防窥屏]")).toBe(offered);
  }
});
