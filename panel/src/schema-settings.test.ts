// The Network, Playbooks, Skills, All work and Settings pages' messages: the schemas match the types,
// the demo files pass and hold together, and anything off is refused with the path to it.

import { describe, expect, expectTypeOf, it } from 'vitest';
import {
  ProtocolError,
  parseAllPage,
  parseCreatedToken,
  parseImprovePage,
  parseLiveMessage,
  parseNetworkPage,
  parsePlaybookText,
  parseSettingsPage,
  parseSkillDetail,
  parseSkillsPage,
} from './schema.ts';
import type { ALL_CHANGES_SCHEMA, ALL_PAGE_SCHEMA, CREATED_TOKEN_SCHEMA, IMPROVE_PAGE_SCHEMA, Infer, NETWORK_PAGE_SCHEMA, PLAYBOOK_TEXT_SCHEMA, SETTINGS_PAGE_SCHEMA, SKILLS_PAGE_SCHEMA, SKILL_DETAIL_SCHEMA } from './schema.ts';
import { ALL, IMPROVE, NETWORK, SETTINGS, SKILLS, allFile, improveFile, networkFile, playbookText, settingsFile, skillDetail, skillsFile } from './test/demo-pages.ts';
import type { AllChanges, AllPage, CreatedEnrollToken, ImprovePage, NetworkPage, PlaybookText, SettingsPage, SkillDetail, SkillsPage } from './types.ts';

/** Playbook::version(): the first 8 hex digits of the text's FNV-1a 64 hash. */
function version(text: string): string {
  let h = 0xcbf29ce484222325n;
  for (const b of new TextEncoder().encode(text)) {
    h ^= BigInt(b);
    h = (h * 0x100000001b3n) & 0xffffffffffffffffn;
  }
  return (h >> 32n).toString(16).padStart(8, '0');
}

describe('page schemas', () => {
  it('describe the types exactly', () => {
    expectTypeOf<Infer<typeof ALL_PAGE_SCHEMA>>().toEqualTypeOf<AllPage>();
    expectTypeOf<Infer<typeof ALL_CHANGES_SCHEMA>>().toEqualTypeOf<AllChanges>();
    expectTypeOf<Infer<typeof NETWORK_PAGE_SCHEMA>>().toEqualTypeOf<NetworkPage>();
    expectTypeOf<Infer<typeof IMPROVE_PAGE_SCHEMA>>().toEqualTypeOf<ImprovePage>();
    expectTypeOf<Infer<typeof PLAYBOOK_TEXT_SCHEMA>>().toEqualTypeOf<PlaybookText>();
    expectTypeOf<Infer<typeof SETTINGS_PAGE_SCHEMA>>().toEqualTypeOf<SettingsPage>();
    expectTypeOf<Infer<typeof SKILLS_PAGE_SCHEMA>>().toEqualTypeOf<SkillsPage>();
    expectTypeOf<Infer<typeof SKILL_DETAIL_SCHEMA>>().toEqualTypeOf<SkillDetail>();
    expectTypeOf<Infer<typeof CREATED_TOKEN_SCHEMA>>().toEqualTypeOf<CreatedEnrollToken>();
  });

  it('pass the demo’s All work, whose numbers are its agents’', () => {
    for (const p of ALL.projects) {
      const atWork = p.agents.filter((a) => a.task !== null && a.state !== 'paused' && a.state !== 'stopped');
      expect([p.id, p.agents.length, atWork.length]).toEqual([p.id, p.head.total, p.head.working]);
    }
    expect(() => parseAllPage({ ...(allFile.page as object), workers: [{ id: 'w-01' }] })).toThrow(ProtocolError);
  });

  it('pass the demo’s Network page, whose counts add up', () => {
    expect(NETWORK.profiles.map((p) => p.name)).toEqual(['research-pool', 'builders-allowlist', 'wg-staging', 'offline', 'direct']);
    for (const p of NETWORK.profiles) {
      const users = NETWORK.clusters.filter((c) => c.profile === p.name);
      expect(p.clusters).toEqual(users.map((c) => c.id));
      expect(p.agents).toBe(users.reduce((n, c) => n + c.agents, 0));
      expect(p.blocked_hour).toBe(NETWORK.blocked.filter((b) => b.profile === p.name).length);
      if (p.kind !== 'allowlist') expect(p.hosts).toEqual([]);
    }
    for (const c of NETWORK.clusters) expect(NETWORK.profiles.some((p) => p.name === c.profile)).toBe(true);
    const at = NETWORK.blocked.map((b) => b.at);
    expect([...at].sort((a, b) => b - a)).toEqual(at);
    expect(new Set(NETWORK.blocked.map((b) => b.id)).size).toBe(NETWORK.blocked.length);
  });

  it('pass the demo’s Playbooks page, whose hashes are the texts’ and whose texts are all there', () => {
    expect(IMPROVE.playbooks.length).toBeGreaterThan(3);
    for (const pb of IMPROVE.playbooks) {
      expect(pb.versions[0]?.hash).toBe(pb.live);
      for (const v of pb.versions) expect(version(playbookText(pb.name, v.hash).text)).toBe(v.hash);
    }
    for (const key of Object.keys(improveFile.texts)) {
      const t = parsePlaybookText(improveFile.texts[key]);
      expect(`${t.name}/${t.hash}`).toBe(key);
    }
    expect(() => playbookText('build-web', 'feedf00d')).toThrow(/no demo text/);
  });

  it('pass the demo’s skills, each of which opens and whose numbers add up', () => {
    expect(SKILLS.skills.map((s) => s.name)).toEqual(Object.keys(skillsFile.details));
    for (const s of SKILLS.skills) {
      const d = skillDetail(s.name);
      expect(d.skill).toEqual(s);
      expect(d.parts.map((p) => p.name)).toEqual(s.parts);
      expect(d.versions[0]?.version).toBe(s.version);
      for (const k of ['tasks', 'opened', 'landed', 'sent_back'] as const) {
        expect(d.versions.reduce((n, v) => n + v.went[k], 0), `${s.name} ${k}`).toBe(s.went[k]);
      }
      expect(s.went.sent_back <= s.went.landed && s.went.landed <= s.went.tasks && s.went.opened <= s.went.tasks).toBe(true);
    }
    expect(() => parseSkillsPage({ ...SKILLS, projects: '1' })).toThrow(ProtocolError);
    expect(() => parseSkillDetail({ ...skillDetail('money'), text: null })).toThrow(ProtocolError);
  });

  it('pass the demo’s Settings page', () => {
    expect(SETTINGS.run.project).toBe('hostforge');
    expect(SETTINGS.roles.map((r) => r.role)).toEqual(['overseer', 'master', 'watchdog', 'worker']);
  });

  it('refuse a wrong field, naming where it is', () => {
    const net = structuredClone(networkFile.page) as { profiles: { kind: string }[] };
    const first = net.profiles[0];
    if (first) first.kind = 'vpn';
    expect(() => parseNetworkPage(net)).toThrow(/\$\.profiles\[0\]\.kind/);
    expect(() => parseImprovePage({ playbooks: [{ name: 'build-web' }] })).toThrow(/playbooks\[0\]/);
    expect(() => parseSettingsPage({ ...(settingsFile.page as object), budget: [{ provider: 'x' }] })).toThrow(/budget\[0\]/);
    expect(() => parseSettingsPage({ ...(settingsFile.page as object), roles: [{ role: 'boss', main: null, fallback: null, rescue: null }] })).toThrow(/role/);
    expect(() => parseCreatedToken({ token: 7 })).toThrow(ProtocolError);
  });

  it('read a created token', () => {
    const row = SETTINGS.tokens[0];
    expect(parseCreatedToken({ token: 'andaime-enroll.x', row })).toEqual({ token: 'andaime-enroll.x', row });
  });
});

describe('live messages of these pages', () => {
  it('parse network, improve and settings', () => {
    const msg = (type: string, data: unknown): string => JSON.stringify({ type, data });
    expect(parseLiveMessage(msg('network', networkFile.page))).toEqual({ type: 'network', data: NETWORK });
    expect(parseLiveMessage(msg('improve', improveFile.page))).toEqual({ type: 'improve', data: IMPROVE });
    expect(parseLiveMessage(msg('settings', settingsFile.page))).toEqual({ type: 'settings', data: SETTINGS });
    expect(() => parseLiveMessage(msg('settings', {}))).toThrow(ProtocolError);
  });
});
