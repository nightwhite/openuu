import { signal, Storage } from "nsh";

export type PointerMode = "trackpad" | "direct";

/** What this device remembers about a Mac it has connected to. */
export interface RecentMac {
  at: number;
  /** The route the last session used. */
  path?: "direct" | "relay";
  /** The person last looked at the whole desktop instead of one window. */
  desktop?: boolean;
}

/** Conveniences only: never a service key, a pairing code or a server address. */
export interface Prefs {
  macs: Record<string, RecentMac>;
  pointer?: PointerMode;
  /** Mouse buttons and shortcut keys stay on screen below the picture. */
  keyBar?: boolean;
  /** The gestures were explained once. */
  hinted?: boolean;
}

const KEY = "openuu.prefs";

export const prefs = signal<Prefs>({ macs: {} });

void Storage.getItem(KEY).then((text) => {
  const saved = JSON.parse(text ?? "null") as Partial<Prefs> | null;
  if (saved && typeof saved === "object") prefs.update((now) => ({ ...saved, ...now, macs: { ...saved.macs, ...now.macs } }));
}).catch(() => {});

export function savePrefs(change: Partial<Prefs>): void {
  prefs.update((now) => ({ ...now, ...change }));
  void Storage.setItem(KEY, JSON.stringify(prefs())).catch(() => {});
}

export function rememberMac(hostId: string, change: Partial<RecentMac>): void {
  const macs = prefs().macs;
  savePrefs({ macs: { ...macs, [hostId]: { ...(macs[hostId] ?? { at: Date.now() }), ...change } } });
}
