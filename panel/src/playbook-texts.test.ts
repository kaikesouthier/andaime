import { describe, expect, it, vi } from 'vitest';
import { ApiError, UnauthorizedError } from './api.ts';
import { LiveRpcError } from './live.ts';
import { PlaybookTexts } from './playbook-texts.ts';
import type { LiveRequest } from './playbook-texts.ts';
import type { PlaybookText } from './types.ts';

const flush = (): Promise<void> => new Promise((r) => setTimeout(r, 0));

function setup(request: LiveRequest | null = null) {
  const playbookText = vi.fn((name: string, hash: string): Promise<PlaybookText> => Promise.resolve({ name, hash, text: `${name}@${hash}` }));
  const changed = vi.fn();
  return { playbookText, changed, texts: new PlaybookTexts({ playbookText }, changed, request) };
}

describe('PlaybookTexts', () => {
  it('fetches a text once and keeps it', async () => {
    const t = setup();
    expect(t.texts.get('build-web', 'aaaa0001')).toEqual({ kind: 'loading' });
    expect(t.texts.get('build-web', 'aaaa0001')).toEqual({ kind: 'loading' });
    await flush();
    expect(t.texts.get('build-web', 'aaaa0001')).toEqual({ kind: 'ok', text: 'build-web@aaaa0001' });
    expect(t.playbookText).toHaveBeenCalledTimes(1);
    expect(t.changed).toHaveBeenCalledTimes(1);
  });

  it('remembers a failure until Retry', async () => {
    const t = setup();
    t.playbookText.mockRejectedValueOnce(new ApiError('Not found', 404));
    t.texts.get('audit', 'bbbb0002');
    await flush();
    expect(t.texts.get('audit', 'bbbb0002')).toEqual({ kind: 'error', text: 'Could not load audit bbbb0002: Not found' });
    expect(t.playbookText).toHaveBeenCalledTimes(1);
    t.texts.retry();
    expect(t.changed).toHaveBeenCalledTimes(2);
    expect(t.texts.get('audit', 'bbbb0002')).toEqual({ kind: 'loading' });
    await flush();
    expect(t.texts.get('audit', 'bbbb0002').kind).toBe('ok');
  });

  it('stays quiet on a sign-out and once stopped', async () => {
    const t = setup();
    t.playbookText.mockRejectedValueOnce(new UnauthorizedError());
    t.texts.get('a', '1');
    await flush();
    expect(t.changed).not.toHaveBeenCalled();
    t.texts.stop();
    t.texts.get('b', '2');
    await flush();
    expect(t.changed).not.toHaveBeenCalled();
  });

  it('reads over the live socket request RPC when it is available, with no HTTP call', async () => {
    const request = vi.fn((op: string, args?: Readonly<Record<string, unknown>>): Promise<unknown> => {
      expect(op).toBe('playbook_text');
      return Promise.resolve({ name: args?.['name'], hash: args?.['hash'], text: 'from live' });
    });
    const t = setup(request);
    t.texts.get('build-web', 'aaaa0001');
    await flush();
    expect(request).toHaveBeenCalledWith('playbook_text', { name: 'build-web', hash: 'aaaa0001' });
    expect(t.texts.get('build-web', 'aaaa0001')).toEqual({ kind: 'ok', text: 'from live' });
    expect(t.playbookText).not.toHaveBeenCalled();
  });

  it('falls back to HTTP only when the live socket cannot carry the request', async () => {
    const offline = vi.fn<LiveRequest>(() => Promise.reject(new LiveRpcError('The live connection is not open.', 0, true)));
    const t = setup(offline);
    t.texts.get('build-web', 'aaaa0001');
    await flush();
    expect(t.playbookText).toHaveBeenCalledWith('build-web', 'aaaa0001');
    expect(t.texts.get('build-web', 'aaaa0001')).toEqual({ kind: 'ok', text: 'build-web@aaaa0001' });

    // A server error is shown as such, not retried over HTTP.
    const refused = vi.fn<LiveRequest>(() => Promise.reject(new LiveRpcError('No such playbook.', 404)));
    const r = setup(refused);
    r.texts.get('audit', 'bbbb0002');
    await flush();
    expect(r.playbookText).not.toHaveBeenCalled();
    expect(r.texts.get('audit', 'bbbb0002')).toEqual({ kind: 'error', text: 'Could not load audit bbbb0002: No such playbook.' });
  });
});
