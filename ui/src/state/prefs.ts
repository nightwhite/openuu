import { Storage } from "nsh";
import { createPrefsStore, type Prefs, type RecentMac } from "./prefsStore";

export type { Prefs, RecentMac, PointerMode, VideoMode } from "./prefsStore";

const store = createPrefsStore(Storage, "openuu.prefs");

export const prefs = store.prefs;

export function savePrefs(change: Partial<Prefs>): void {
  store.savePrefs(change);
}

export function rememberMac(hostId: string, change: Partial<RecentMac>): void {
  store.rememberMac(hostId, change);
}
