// What the Playbooks page says, apart from the DOM so it can be tested alone.

import type { ImprovePage, PlaybookInfo, PlaybookVersion } from './types.ts';

/** The playbook to show: the one asked for if it exists, else the first. */
export function shownPlaybook(page: ImprovePage, wanted: string | null): PlaybookInfo | null {
  return page.playbooks.find((b) => b.name === wanted) ?? page.playbooks[0] ?? null;
}

/** The version to show: the one asked for if the playbook has it, else the live one. */
export function shownVersion(pb: PlaybookInfo, wanted: string | null): PlaybookVersion | null {
  return pb.versions.find((v) => v.hash === wanted) ?? pb.versions.find((v) => v.hash === pb.live) ?? pb.versions[0] ?? null;
}

/** The version before `hash` (versions are newest first), or `null` for the first one. */
export function previousVersion(pb: PlaybookInfo, hash: string): PlaybookVersion | null {
  const i = pb.versions.findIndex((v) => v.hash === hash);
  return i < 0 ? null : (pb.versions[i + 1] ?? null);
}

/** The version's number, counted from the first: "v4". */
export function versionLabel(pb: PlaybookInfo, hash: string): string {
  const i = pb.versions.findIndex((v) => v.hash === hash);
  return i < 0 ? hash : `v${pb.versions.length - i}`;
}

/** "Used by Storefront, Control panel and Billing", or "No cluster uses it". */
export function usedBy(pb: PlaybookInfo): string {
  const c = pb.clusters;
  if (c.length === 0) return 'No cluster uses it.';
  const list = c.length === 1 ? (c[0] ?? '') : `${c.slice(0, -1).join(', ')} and ${c.at(-1) ?? ''}`;
  return `Used by ${list}.`;
}
