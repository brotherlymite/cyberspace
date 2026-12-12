// The launcher and task editor use the same laptop folders (SPEC 10.1).
import { invoke } from './bridge.ts';
import type { RepoScan } from './types.ts';
import { parseRepoFolders, parseRepoScan } from './wire.ts';
import { cleanLine } from './text.ts';

export type FolderChange = { kind: 'pick' } | { kind: 'remove'; path: string };

const SCAN_EVERY_MS = 5000;
let scan: { expires: number; result: Promise<RepoScan> } | null = null;

/** Only a saved change invalidates discovery, not cancelling the native picker. */
export async function repoFolders(action: FolderChange): Promise<string[] | null> {
  const folders = parseRepoFolders(await invoke('repo_folders', { action }));
  if (folders) scan = null;
  return folders;
}

/** Share an in-flight scan. Never return a list for folders since removed. */
export async function scanRepos(): Promise<RepoScan> {
  if (!scan || Date.now() >= scan.expires) {
    scan = { expires: Infinity, result: invoke('repos_scan').then(parseRepoScan) };
  }
  const pending = scan;
  try {
    const repos = await pending.result;
    if (scan !== pending) return scanRepos();
    if (pending.expires === Infinity) pending.expires = Date.now() + SCAN_EVERY_MS;
    return repos;
  } catch (e) {
    if (scan === pending) scan = null;
    throw e;
  }
}

/** A disconnected drive or a denied folder must not look like an empty repo list. */
export function folderNotice(paths: readonly string[]): string {
  if (!paths.length) return '';
  return `Could not read ${cleanLine(paths.join(', '), 240)}. Reconnect the drive or choose the folder again in Settings → Repo folders.`;
}
