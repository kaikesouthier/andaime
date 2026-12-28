import { describe, expect, it } from 'vitest';
import {
  blockedBadge,
  blockedLine,
  blockedSentence,
  howToAllow,
  networkLead,
  reach,
  shownProfile,
  target,
  usage,
} from './network-model.ts';
import { NETWORK } from './test/demo-pages.ts';
import type { BlockedRequest, NetworkProfile } from './types.ts';

const profile = (over: Partial<NetworkProfile> = {}): NetworkProfile => ({
  name: 'p',
  kind: 'allowlist',
  description: '',
  hosts: [],
  clusters: [],
  agents: 0,
  blocked_hour: 0,
  ...over,
});

const blocked: BlockedRequest = { id: 'b', at: Date.UTC(2026, 11, 18, 14, 21, 7), agent: 'builder-17', profile: 'builders-allowlist', host: 'api.stripe.com', port: 443 };

describe('profile texts', () => {
  it('say what a profile lets through and who uses it', () => {
    expect(reach(profile({ kind: 'direct' }))).toBe('any host');
    expect(reach(profile({ kind: 'offline' }))).toBe('loopback only');
    expect(reach(profile())).toBe('no host yet');
    expect(reach(profile({ hosts: ['a.com'] }))).toBe('1 host');
    expect(reach(profile({ hosts: ['a.com', 'b.com'] }))).toBe('2 hosts');
    expect(usage(profile())).toBe('No cluster uses it');
    expect(usage(profile({ clusters: ['store', 'panel'], agents: 50 }))).toBe('2 clusters · 50 agents');
  });

  it('count what was refused, or say nothing is counted', () => {
    expect(blockedBadge(profile({ blocked_hour: null }))).toEqual({ text: 'Not enforced', cls: 'badge b-idle' });
    expect(blockedBadge(profile({ blocked_hour: 0 })).text).toBe('Nothing blocked');
    expect(blockedBadge(profile({ blocked_hour: 1234 }))).toEqual({ text: '1,234 blocked', cls: 'badge b-paused' });
    expect(blockedLine(profile({ blocked_hour: null }))).toMatch(/Not enforced/);
    expect(blockedLine(profile({ blocked_hour: 0 }))).toBe('Nothing blocked in the last hour.');
    expect(blockedLine(profile({ blocked_hour: 7 }))).toBe('7 blocked in the last hour.');
  });

  it('say whether the profiles are enforced', () => {
    expect(networkLead(NETWORK)).toMatch(/enforces them/);
    expect(networkLead({ ...NETWORK, enforced: false })).toMatch(/They are not enforced now, because sandboxes are off \(\[sandbox\] in andaime\.toml\)/);
  });

  it('show the profile asked for, else the first, else none', () => {
    expect(shownProfile(NETWORK, 'offline')?.name).toBe('offline');
    expect(shownProfile(NETWORK, 'nope')?.name).toBe(NETWORK.profiles[0]?.name);
    expect(shownProfile(NETWORK, null)?.name).toBe('research-pool');
    expect(shownProfile({ ...NETWORK, profiles: [] }, null)).toBeNull();
  });

  it('write a blocked request, and how to let it through', () => {
    expect(target(blocked)).toBe('api.stripe.com:443');
    expect(blockedSentence(blocked, true)).toBe('14:21:07: builder-17 to api.stripe.com:443, refused by builders-allowlist');
    expect(howToAllow(blocked, 'allowlist')).toBe('To let builder-17 reach api.stripe.com, add it to the hosts of builders-allowlist in andaime.toml, then restart the controller.');
    expect(howToAllow({ ...blocked, port: 80 }, 'allowlist')).toContain('reach api.stripe.com, add');
    expect(howToAllow({ ...blocked, port: 22 }, 'allowlist')).toContain('reach api.stripe.com:22, add');
    expect(howToAllow({ ...blocked, profile: 'own-sites' }, 'allowlist')).toBe('To let builder-17 reach api.stripe.com, add it to the sites of its project.');
    expect(howToAllow({ ...blocked, profile: 'offline' }, 'offline')).toBe('offline lets no host through. To let builder-17 reach api.stripe.com, give its cluster another profile.');
    expect(howToAllow({ ...blocked, profile: 'direct' }, 'direct')).toBe('api.stripe.com is on the always-blocked list, which no profile can open.');
    expect(howToAllow({ ...blocked, profile: 'gone' }, null)).toBe('gone is no longer among the profiles.');
  });
});
