import { expect, open, test } from "nsh/test";

test("iOS rotation sends the current viewport to the active session", async () => {
  const updates: any[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ios",
        widthPt: 393,
        heightPt: 852,
        scale: 3,
        initialScreen: "control",
        hostId: "mac-home",
      },
      handlers: {
        "openuu.serviceSettings": () => ({ configured: false, serverUrl: "", sharing: false, online: false, hosts: [] }),
        "openuu.attachSession": (payload: unknown) => {
          updates.push(payload);
          return { ok: true };
        },
      },
    },
  });

  await app.host.send("viewportChanged", {
    platform: "ios",
    widthPt: 852,
    heightPt: 393,
    scale: 3,
  });
  await app.wait(20);

  expect(updates.length).toBe(1);
  expect(updates[0].hostId).toBe("mac-home");
  expect(updates[0].streamId.startsWith("stream-")).toBe(true);
  expect(updates[0].signalUrl).toBe("");
  const viewport = JSON.parse(updates[0].viewportJson);
  expect(viewport.width).toBe(2556);
  // The toolbar has its own place, so the Mac makes a display for the rest.
  expect(viewport.height).toBe((393 - 48) * 3);
  expect(viewport.orientation).toBe("landscape");
  expect(viewport.virtual_display).toBe(true);

  await app.press("窗口");
  await app.waitFor("整个桌面");
  await app.press("整个桌面");
  await app.wait(500);
  await app.host.send("viewportChanged", {
    platform: "ios", widthPt: 393, heightPt: 852, scale: 3,
  });
  await app.wait(20);
  expect(updates.length).toBe(2);
  expect(updates[1].streamId).toBe(updates[0].streamId);
  expect(JSON.parse(updates[1].viewportJson).virtual_display).toBe(false);

  await app.press("断开");
  await app.waitFor("连接服务器");
  await app.press("用旧版账户或 6 位配对码");
  await app.host.send("hosts", [{
    hostId: "mac-home", hostName: "Mac Home", fingerprint: "abc12345",
    signalUrl: "wss://example.invalid", hostPubkeyB64: "public-key",
    online: true, lastLatencyMs: null,
  }]);
  await app.waitFor("连接桌面");
  await app.press("连接桌面");
  await app.wait(20);
  expect(updates.length).toBe(3);
  expect(updates[2].hostId).toBe("mac-home");
  expect(updates[2].streamId === updates[0].streamId).toBe(false);
});
