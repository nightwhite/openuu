import { expect, open, test } from "nsh/test";
import { createPrefsStore, type PrefsStorage } from "../src/state/prefsStore";

test("a preference saved before the first read finishes is merged and never written over saved fields", async () => {
  await open("../App.tsx", { platform: "ios", width: 390, height: 844 });
  let finishRead!: (text: string | null) => void;
  const writes: string[] = [];
  const fake: PrefsStorage = {
    getItem: () => new Promise<string | null>((resolve) => { finishRead = resolve; }),
    setItem: (_key, value) => { writes.push(value); return Promise.resolve(); },
  };
  const store = createPrefsStore(fake, "prefs.test.1");
  store.rememberMac("mac-1", { path: "relay" });
  expect(writes).toEqual([]);

  finishRead(JSON.stringify({
    macs: { "mac-1": { at: 10, window: 7, desktop: true, path: "direct" }, "mac-2": { at: 5, window: 3, desktop: true } },
    pointer: "trackpad", keyBar: true, hinted: true,
  }));
  await store.flushed();
  const last = JSON.parse(writes.at(-1) ?? "{}");
  expect(last.macs["mac-1"].path).toBe("relay");
  expect(last.macs["mac-1"].window).toBe(7);
  expect(last.macs["mac-1"].desktop).toBe(true);
  expect(last.macs["mac-2"].window).toBe(3);
  expect(last.pointer).toBe("trackpad");
  expect(last.keyBar).toBe(true);
  expect(last.hinted).toBe(true);
  expect(store.prefs().macs["mac-2"].window).toBe(3);
});

test("preference writes never overlap and always persist the newest merged state", async () => {
  await open("../App.tsx", { platform: "ios", width: 390, height: 844 });
  const pending: Array<{ text: string; resolve: () => void }> = [];
  const writtenTexts: string[] = [];
  let inFlight = 0;
  let maxInFlight = 0;
  const fake: PrefsStorage = {
    getItem: () => Promise.resolve(JSON.stringify({ keyBar: true })),
    setItem: (_key, value) => {
      writtenTexts.push(value);
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      return new Promise<void>((resolve) => {
        pending.push({ text: value, resolve: () => { inFlight -= 1; resolve(); } });
      });
    },
  };
  const store = createPrefsStore(fake, "prefs.test.2");
  const turn = async (times: number) => { for (let i = 0; i < times; i++) await Promise.resolve(); };
  await turn(8);

  store.savePrefs({ pointer: "direct" });
  store.rememberMac("m1", { window: 11 });
  store.savePrefs({ keyBar: false });
  await turn(8);
  expect(pending.length).toBe(1);
  const first = JSON.parse(pending[0].text);
  expect(first.pointer).toBe("direct");
  expect(first.macs.m1.window).toBe(11);
  expect(first.keyBar).toBe(false);

  store.savePrefs({ hinted: true });
  await turn(6);
  expect(pending.length).toBe(1);
  pending[0].resolve();
  await turn(10);
  expect(pending.length).toBe(2);
  pending[1].resolve();
  await store.flushed();
  expect(maxInFlight).toBe(1);
  const last = JSON.parse(writtenTexts.at(-1) ?? "{}");
  expect(last.hinted).toBe(true);
  expect(last.pointer).toBe("direct");
  expect(last.macs.m1.window).toBe(11);
});

test("broken saved JSON never blocks a later preference write", async () => {
  await open("../App.tsx", { platform: "ios", width: 390, height: 844 });
  const written: string[] = [];
  const store = createPrefsStore({
    getItem: () => Promise.resolve("{not json"),
    setItem: (_key, value) => { written.push(value); return Promise.resolve(); },
  }, "prefs.test.3");
  store.savePrefs({ hinted: true });
  await store.flushed();
  expect(JSON.parse(written.at(-1) ?? "{}")).toMatchObject({ hinted: true });
});
