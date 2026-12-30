import { invoke } from '@tauri-apps/api/core';

/**
 * Lightweight in-app update check. Asks the Rust `check_self_update` command (which
 * queries GitHub) whether a newer release exists, and — if so — surfaces a dismissible
 * notice that links to the GitHub release page. It never downloads or installs anything.
 *
 * Reusable across the Tauri apps: this file + `UpdateNotice.svelte` are app-agnostic;
 * the repo to check lives in the Rust `updates.rs` (`OWNER`/`REPO`).
 */
export interface UpdateInfo {
  version: string;
  url: string;
  notes: string | null;
}

const SKIP_KEY = 'updateChecker.skippedVersion';
const LAST_CHECK_KEY = 'updateChecker.lastCheck';
/** Holds `off` once the user turned the check at the start off. */
const AUTOMATIC_KEY = 'shrinkpub.checkForUpdates';
const ONE_DAY_MS = 24 * 60 * 60 * 1000;

/** Whether the window looks for a newer version when it opens. It does until the
 *  user turns that off in Settings. */
export function automaticCheckEnabled(): boolean {
  try {
    return localStorage.getItem(AUTOMATIC_KEY) !== 'off';
  } catch {
    return true;
  }
}

/** Remembers the choice for the next start. Turning the check back on also makes
 *  the next start look at once instead of after a day. */
export function setAutomaticCheck(enabled: boolean): void {
  try {
    if (enabled) {
      localStorage.removeItem(AUTOMATIC_KEY);
      localStorage.removeItem(LAST_CHECK_KEY);
    } else {
      localStorage.setItem(AUTOMATIC_KEY, 'off');
    }
  } catch {
    // Not fatal — the choice just won't survive a restart.
  }
}

/**
 * Returns an update to show, or `null`. Skipped when the user turned the check off,
 * throttled to once a day, and silenced for a version the user chose to skip.
 * Network/availability failures resolve to `null` (the notice simply doesn't
 * appear). Pass `{ force: true }` for a manual "check now" that ignores the
 * setting, the throttle and the skip list.
 */
export async function checkForUpdate({ force = false } = {}): Promise<UpdateInfo | null> {
  if (!force) {
    if (!automaticCheckEnabled()) return null;
    const last = Number(localStorage.getItem(LAST_CHECK_KEY) ?? '0');
    if (Number.isFinite(last) && Date.now() - last < ONE_DAY_MS) return null;
  }

  let info: UpdateInfo | null;
  try {
    info = await invoke<UpdateInfo | null>('check_self_update');
  } catch (error) {
    console.warn('Update check failed:', error);
    return null; // leave lastCheck untouched so the next launch retries
  }
  localStorage.setItem(LAST_CHECK_KEY, String(Date.now()));

  if (!info) return null;
  if (!force && localStorage.getItem(SKIP_KEY) === info.version) return null;
  return info;
}

/** Don't surface this version again (the notice's "Skip" action). */
export function skipVersion(version: string): void {
  localStorage.setItem(SKIP_KEY, version);
}

/** Open the release page in the user's default browser (via the bundled Rust command). */
export async function openReleasePage(url: string): Promise<void> {
  try {
    await invoke('open_release_url', { url });
  } catch (error) {
    console.warn('Failed to open release page:', error);
  }
}
