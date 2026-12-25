import { cleanup, signal } from "nsh";
import type { ServiceSettings } from "./bridge";
import type { Service } from "./service";

export type HomeView = "home" | "add" | "settings" | "server";

const emptySettings: ServiceSettings = { serverUrl: "", configured: false, hosts: [], sharing: false, online: false };

export interface HomeService {
  service: Service;
  lastUpdate(): number;
  isDisposed(): boolean;
}

/** One shared settings snapshot and one-at-a-time action gate for the home screen. */
export function createHomeService(mac: boolean): HomeService {
  const settings = signal<ServiceSettings>(emptySettings);
  const pending = signal("");
  const state = { disposed: false, lastUpdate: 0 };
  cleanup(() => { state.disposed = true; });
  return {
    service: {
      mac,
      settings,
      pending,
      apply(next) {
        if (state.disposed) return;
        state.lastUpdate = Date.now();
        settings.set(next);
      },
      async run(action, task) {
        if (pending() || state.disposed) return;
        pending.set(action);
        try {
          await task();
        } finally {
          pending.set("");
        }
      },
    },
    lastUpdate: () => state.lastUpdate,
    isDisposed: () => state.disposed,
  };
}

/** Applies a finished server save only while the home screen that started it is still mounted. */
export function applyHomeServerSaved(hs: HomeService, next: ServiceSettings, onServer: () => boolean, goHome: () => void): void {
  if (hs.isDisposed()) return;
  hs.service.apply(next);
  if (onServer()) goHome();
}
