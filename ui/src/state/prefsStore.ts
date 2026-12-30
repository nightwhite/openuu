import { signal, type Signal } from "nsh";

export type PointerMode = "trackpad" | "direct";

/** What gives way when the network to a Mac is slow. */
export type VideoMode = "auto" | "sharp" | "standard" | "smooth";

/** What this device remembers about a Mac it has connected to. */
export interface RecentMac {
  at: number;
  /** The route the last session used. */
  path?: "direct" | "relay";
  /** The person last looked at the whole desktop instead of one window. */
  desktop?: boolean;
  /** The window this Mac last showed, remembered across launches while that window stays open. */
  window?: number;
  video?: VideoMode;
  /** The screens of this Mac stay black while looking at it. */
  privacyScreen?: boolean;
  /** The login name there, for the SSH command. */
  username?: string;
  /** Off: its lock screen is left alone, also with its password in the Keychain. On unless switched off. */
  autoUnlock?: boolean;
  /** How often the saved password was typed on its lock screen and did not unlock it. */
  unlockTries?: number;
}

/** Conveniences only: never a service key, a pairing code, a server address or a login password, which only the Keychain keeps. */
export interface Prefs {
  macs: Record<string, RecentMac>;
  pointer?: PointerMode;
  /** Mouse buttons and shortcut keys stay on screen below the picture. */
  keyBar?: boolean;
  /** The gestures were explained once. */
  hinted?: boolean;
  /** Off: what is copied on a Mac stays there. On unless switched off. */
  clipboardSync?: boolean;
}

export interface PrefsStorage {
  getItem(key: string): Promise<string | null>;
  setItem(key: string, value: string): Promise<unknown>;
}

export interface PrefsStore {
  prefs: Signal<Prefs>;
  savePrefs(change: Partial<Prefs>): void;
  rememberMac(hostId: string, change: Partial<RecentMac>): void;
  /** Settles once every write queued so far has finished. */
  flushed(): Promise<void>;
}

function parseSaved(text: string | null): Partial<Prefs> | null {
  if (!text) return null;
  try {
    const value = JSON.parse(text) as Partial<Prefs> | null;
    return value && typeof value === "object" && !Array.isArray(value) ? value : null;
  } catch {
    return null;
  }
}

function mergePrefs(saved: Partial<Prefs>, now: Prefs): Prefs {
  const macs: Record<string, RecentMac> = { ...(saved.macs ?? {}) };
  for (const [id, entry] of Object.entries(now.macs ?? {})) macs[id] = { ...macs[id], ...entry };
  return {
    ...saved,
    ...now,
    macs,
    pointer: now.pointer ?? saved.pointer,
    keyBar: now.keyBar ?? saved.keyBar,
    hinted: now.hinted ?? saved.hinted,
    clipboardSync: now.clipboardSync ?? saved.clipboardSync,
  };
}

/** Ordered preference persistence: never writes before the saved copy is merged, and one write at a time. */
export function createPrefsStore(storage: PrefsStorage, key = "openuu.prefs"): PrefsStore {
  const prefs = signal<Prefs>({ macs: {} });
  let revision = 0;
  let savedRevision = 0;
  let tail: Promise<void> = Promise.resolve();

  // Writing before this read resolves would persist a partial snapshot over fields and Macs only on disk.
  const ready = storage.getItem(key)
    .then((text) => {
      const saved = parseSaved(text);
      if (saved) prefs.update((now) => mergePrefs(saved, now));
    })
    .catch(() => {});

  async function drain(): Promise<void> {
    await ready;
    while (savedRevision < revision) {
      const at = revision;
      try {
        await storage.setItem(key, JSON.stringify(prefs()));
      } catch {
        return;
      }
      savedRevision = Math.max(savedRevision, at);
    }
  }

  function persist(): void {
    tail = tail.then(drain, drain);
  }

  function updatePrefs(change: Partial<Prefs> | ((now: Prefs) => Partial<Prefs>)): void {
    prefs.update((now) => ({ ...now, ...(typeof change === "function" ? change(now) : change) }));
    revision += 1;
    persist();
  }

  return {
    prefs,
    savePrefs: (change) => updatePrefs(change),
    rememberMac: (hostId, change) => updatePrefs((now) => ({
      macs: { ...now.macs, [hostId]: { ...(now.macs[hostId] ?? { at: Date.now() }), ...change } },
    })),
    flushed: () => tail,
  };
}
