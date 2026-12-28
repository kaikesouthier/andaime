// What the Network page says, apart from the DOM so it can be tested alone.

import { fmtCount, plural } from './format.ts';
import { clockSecs } from './moment.ts';
import type { BlockedRequest, NetworkPage, NetworkProfile, ProfileKind } from './types.ts';

/** The profile of a project that names the sites it may open itself. */
const OWN_SITES = 'own-sites';

export const KIND_LABEL: Readonly<Record<ProfileKind, string>> = {
  direct: 'Direct',
  allowlist: 'Allowlist',
  offline: 'Offline',
};

export const KIND_TEXT: Readonly<Record<ProfileKind, string>> = {
  direct: 'Agents reach any host. Each request is still logged with its agent, and the always-blocked list still applies.',
  allowlist: 'Agents reach only these hosts; any other request is refused and logged. A host without a port allows ports 443 and 80.',
  offline: 'Agents have loopback only: no host is reachable, so builds use what is already on the worker.',
};

/** Where a cluster's profile is set, on the page that only shows it. */
export const WHERE_SET = 'Change it with “Team and internet” in the project’s settings, or by a cluster’s network_profile in andaime.toml.';

/** The sentence under the page title. */
export function networkLead(page: NetworkPage): string {
  const start = 'Profiles decide what agents may reach; a cluster’s agents all use its profile.';
  return page.enforced
    ? `${start} The egress proxy on each worker enforces them: a request a profile does not allow is refused and logged.`
    : `${start} They are not enforced now, because sandboxes are off ([sandbox] in andaime.toml): agents reach the network as their worker does.`;
}

/** What a profile lets through, in a few words: "14 hosts", "any host", "loopback only". */
export function reach(p: NetworkProfile): string {
  if (p.kind === 'direct') return 'any host';
  if (p.kind === 'offline') return 'loopback only';
  return p.hosts.length === 0 ? 'no host yet' : plural(p.hosts.length, 'host');
}

/** "4 clusters · 74 agents", or "No cluster uses it". */
export function usage(p: NetworkProfile): string {
  if (p.clusters.length === 0) return 'No cluster uses it';
  return `${plural(p.clusters.length, 'cluster')} · ${plural(p.agents, 'agent')}`;
}

/** The badge on a profile's card: what it refused in the last hour. */
export function blockedBadge(p: NetworkProfile): { readonly text: string; readonly cls: string } {
  if (p.blocked_hour === null) return { text: 'Not enforced', cls: 'badge b-idle' };
  if (p.blocked_hour === 0) return { text: 'Nothing blocked', cls: 'badge b-thinking' };
  return { text: `${fmtCount(p.blocked_hour)} blocked`, cls: 'badge b-paused' };
}

/** "24 blocked in the last hour", "Not enforced". */
export function blockedLine(p: NetworkProfile): string {
  if (p.blocked_hour === null) return 'Not enforced: nothing is counted.';
  if (p.blocked_hour === 0) return 'Nothing blocked in the last hour.';
  return `${fmtCount(p.blocked_hour)} blocked in the last hour.`;
}

/** The profile to show: the one asked for if it exists, else the first. */
export function shownProfile(page: NetworkPage, wanted: string | null): NetworkProfile | null {
  return page.profiles.find((p) => p.name === wanted) ?? page.profiles[0] ?? null;
}

/** "api.stripe.com:443" */
export function target(b: BlockedRequest): string {
  return `${b.host}:${b.port}`;
}

/** A blocked request as one sentence, for screen readers. */
export function blockedSentence(b: BlockedRequest, utc: boolean): string {
  return `${clockSecs(b.at, utc)}: ${b.agent} to ${target(b)}, refused by ${b.profile}`;
}

/** What to do so that a refused request goes through. `kind`: its profile's, `null` when that profile is gone. */
export function howToAllow(b: BlockedRequest, kind: ProfileKind | null): string {
  switch (kind) {
    case null:
      return `${b.profile} is no longer among the profiles.`;
    case 'direct':
      return `${b.host} is on the always-blocked list, which no profile can open.`;
    case 'offline':
      return `${b.profile} lets no host through. To let ${b.agent} reach ${b.host}, give its cluster another profile.`;
    case 'allowlist': {
      // Ports 443 and 80 go without saying.
      const host = b.port === 443 || b.port === 80 ? b.host : target(b);
      return b.profile === OWN_SITES
        ? `To let ${b.agent} reach ${host}, add it to the sites of its project.`
        : `To let ${b.agent} reach ${host}, add it to the hosts of ${b.profile} in andaime.toml, then restart the controller.`;
    }
  }
}
