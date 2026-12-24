import type { ServiceSettings } from "./bridge";

/** What the parts of the home screen share: the saved service, and one action at a time. */
export interface Service {
  /** This device is a Mac, so it can be controlled too. */
  readonly mac: boolean;
  settings(): ServiceSettings;
  /** The action under way, empty when idle. Everything else waits for it. */
  pending(): string;
  apply(next: ServiceSettings): void;
  run(action: string, task: () => Promise<void>): Promise<void>;
}

/** The Mac can take a new device right now. */
export function canIssueCode(local: ServiceSettings): boolean {
  return local.sharing && local.online && !local.screenLocked
    && local.screenRecording === true && local.accessibility === true;
}

export function hasLiveCode(local: ServiceSettings): boolean {
  return /^\d{8}$/.test(local.code ?? "") && Number.isSafeInteger(local.expiresAt)
    && (local.expiresAt ?? 0) * 1000 > Date.now();
}

export interface PairOutcome {
  error: string;
  /** Sending the same code again cannot help, so it is cleared for the next one. */
  spent?: boolean;
}
