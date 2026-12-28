import { describe, expect, it } from 'vitest';
import {
  previousVersion,
  shownPlaybook,
  shownVersion,
  usedBy,
  versionLabel,
} from './improve-model.ts';
import { IMPROVE } from './test/demo-pages.ts';
import type { PlaybookInfo } from './types.ts';

const buildWeb = (): PlaybookInfo => {
  const pb = IMPROVE.playbooks.find((b) => b.name === 'build-web');
  if (!pb) throw new Error('build-web');
  return pb;
};

describe('playbooks and versions', () => {
  it('show the playbook and version asked for, else the first and the live one', () => {
    expect(shownPlaybook(IMPROVE, 'audit')?.name).toBe('audit');
    expect(shownPlaybook(IMPROVE, 'nope')?.name).toBe('build-web');
    expect(shownPlaybook({ ...IMPROVE, playbooks: [] }, null)).toBeNull();
    const pb = buildWeb();
    const oldest = pb.versions.at(-1);
    expect(shownVersion(pb, oldest?.hash ?? null)).toBe(oldest);
    expect(shownVersion(pb, 'nope')?.hash).toBe(pb.live);
    expect(shownVersion({ ...pb, live: 'gone' }, null)).toBe(pb.versions[0]);
    expect(shownVersion({ ...pb, versions: [] }, null)).toBeNull();
  });

  it('number versions from the first and find the one before', () => {
    const pb = buildWeb();
    const [v4, v3] = pb.versions;
    expect(versionLabel(pb, v4?.hash ?? '')).toBe('v4');
    expect(versionLabel(pb, pb.versions.at(-1)?.hash ?? '')).toBe('v1');
    expect(versionLabel(pb, 'feedf00d')).toBe('feedf00d');
    expect(previousVersion(pb, v4?.hash ?? '')).toBe(v3);
    expect(previousVersion(pb, pb.versions.at(-1)?.hash ?? '')).toBeNull();
    expect(previousVersion(pb, 'nope')).toBeNull();
  });

  it('name the clusters that use a playbook', () => {
    expect(usedBy(buildWeb())).toBe('Used by Storefront, Control panel and Billing.');
    expect(usedBy({ ...buildWeb(), clusters: ['Audit'] })).toBe('Used by Audit.');
    expect(usedBy({ ...buildWeb(), clusters: [] })).toBe('No cluster uses it.');
  });
});
