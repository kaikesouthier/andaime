// What the panel asks for over the live connection: watches, subscriptions and requests.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { watchMessage } from './live.ts';
import { setup } from './test/live.ts';

describe('watch', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const agents = (detail: string | null) => watchMessage({ page: 'agents', detail });

  it('is sent when the socket opens, and again whenever it changes', () => {
    const t = setup();
    t.live.watch({ page: 'agents', detail: null });
    t.live.start();
    expect(t.last().sent).toEqual([]);
    t.last().h.open();
    expect(t.last().sent).toEqual([agents(null)]);
    t.live.watch({ page: 'agents', detail: 'builder-17' });
    t.live.watch({ page: 'agents', detail: 'builder-17' });
    expect(t.last().sent).toEqual([agents(null), agents('builder-17')]);
    expect(JSON.parse(agents('builder-17'))).toEqual({ type: 'watch', page: 'agents', detail: 'builder-17' });
  });

  it('waits while the socket is closed, and goes out again on every new connection', async () => {
    const t = setup(['ok']);
    t.live.start();
    t.last().h.open();
    t.last().h.close();
    t.live.watch({ page: 'tasks', detail: 'T-188' });
    expect(t.sockets[0]?.sent).toEqual([]);
    await vi.advanceTimersByTimeAsync(1000);
    expect(t.sockets).toHaveLength(2);
    t.last().h.open();
    expect(t.last().sent).toEqual([watchMessage({ page: 'tasks', detail: 'T-188' })]);
  });

  it('survives a socket that throws on send', () => {
    const t = setup([], {
      socket: () => ({
        send: () => {
          throw new Error('closing');
        },
        close: vi.fn(),
      }),
    });
    t.live.watch({ page: 'overview', detail: null });
    expect(() => {
      t.live.start();
    }).not.toThrow();
  });
});

describe('subscriptions', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const agent = { type: 'subscribe', id: 'agent:builder-17', what: 'agent', agent: 'builder-17' } as const;
  const worker = { type: 'subscribe', id: 'worker:w-02', what: 'worker', worker: 'w-02' } as const;
  const text = (v: unknown): string => JSON.stringify(v);

  it('sends on open after the watch, ignores repeats, and unsubscribes', () => {
    const t = setup();
    t.live.watch({ page: 'agents', detail: 'builder-17' });
    t.live.subscribe(agent);
    t.live.start();
    expect(t.last().sent).toEqual([]);
    t.last().h.open();
    expect(t.last().sent).toEqual([watchMessage({ page: 'agents', detail: 'builder-17' }), text(agent)]);
    t.live.subscribe(agent);
    t.live.subscribe(worker);
    expect(t.last().sent).toEqual([watchMessage({ page: 'agents', detail: 'builder-17' }), text(agent), text(worker)]);
    t.live.unsubscribe('agent:builder-17');
    expect(t.last().sent.at(-1)).toBe(text({ type: 'unsubscribe', id: 'agent:builder-17' }));
  });

  it('remembers subscriptions across a reconnect and sends them again on open', async () => {
    const t = setup(['ok']);
    t.live.start();
    t.last().h.open();
    t.live.subscribe(agent);
    t.live.subscribe(worker);
    t.last().h.close();
    await vi.advanceTimersByTimeAsync(1000);
    expect(t.sockets).toHaveLength(2);
    expect(t.last().sent).toEqual([]);
    t.last().h.open();
    expect(t.last().sent).toEqual([text(agent), text(worker)]);

    // An unsubscribe while reconnecting is not sent, and is not re-sent after the reconnect.
    t.last().h.close();
    t.live.unsubscribe('agent:builder-17');
    await vi.advanceTimersByTimeAsync(2000);
    t.last().h.open();
    expect(t.last().sent).toEqual([text(worker)]);
  });

  it('re-sends the watch and subscriptions on refresh while open', () => {
    const t = setup();
    t.live.watch({ page: 'agents', detail: null });
    t.live.subscribe(agent);
    t.live.start();
    t.last().h.open();
    expect(t.last().sent).toEqual([watchMessage({ page: 'agents', detail: null }), text(agent)]);
    t.live.refresh();
    expect(t.last().sent).toEqual([
      watchMessage({ page: 'agents', detail: null }),
      text(agent),
      watchMessage({ page: 'agents', detail: null }),
      text(agent),
    ]);
    expect(t.sockets).toHaveLength(1);
  });

  it('forwards subscription errors to the event and the message stream', () => {
    const events: unknown[] = [];
    const t = setup([], { onSubscriptionError: (m) => events.push(m) });
    t.live.start();
    t.last().h.open();
    const err = { type: 'subscription_error', id: 'agent:x', error: 'Not found', status: 404 };
    t.last().h.message(JSON.stringify(err));
    expect(events).toEqual([err]);
    expect(t.messages).toEqual([err]);
  });
});

describe('requests', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('sends a request and resolves its matching response without forwarding it', async () => {
    const t = setup();
    t.live.start();
    t.last().h.open();
    const p = t.live.request<{ text: string }>('playbook_text', { name: 'build-web', hash: 'aaaa0001' });
    expect(JSON.parse(t.last().sent[0] ?? '')).toEqual({
      type: 'request',
      id: 'r1',
      op: 'playbook_text',
      args: { name: 'build-web', hash: 'aaaa0001' },
    });
    t.last().h.message(JSON.stringify({ type: 'response', id: 'r1', ok: true, data: { text: 'hello' } }));
    await expect(p).resolves.toEqual({ text: 'hello' });
    expect(t.messages).toEqual([]);

    const failed = t.live.request('agent', { id: 'nope' });
    t.last().h.message(JSON.stringify({ type: 'response', id: 'r2', ok: false, error: 'No such agent.', status: 404 }));
    await expect(failed).rejects.toMatchObject({ name: 'LiveRpcError', message: 'No such agent.', status: 404, unavailable: false });
    // A response for nobody is ignored.
    t.last().h.message(JSON.stringify({ type: 'response', id: 'r99', ok: true, data: null }));
    expect(t.messages).toEqual([]);
  });

  it('rejects an unavailable socket, a timeout, and a dropped connection', async () => {
    const t = setup([], { requestTimeoutMs: 500 });
    await expect(t.live.request('overview')).rejects.toMatchObject({ name: 'LiveRpcError', status: 0, unavailable: true });
    t.live.start();
    t.last().h.open();
    const timed = t.live.request('status');
    const timedResult = expect(timed).rejects.toMatchObject({ message: 'The controller did not answer status in time.', unavailable: false });
    await vi.advanceTimersByTimeAsync(500);
    await timedResult;

    const dropped = t.live.request('status');
    const droppedResult = expect(dropped).rejects.toMatchObject({ message: 'The live connection dropped.', unavailable: true });
    t.last().h.close();
    await droppedResult;
  });

  it('carries the selected project in request frames and refuses a response for another project', async () => {
    const t = setup();
    t.live.start();
    t.last().h.open();
    t.live.setProject('hostforge');
    const p = t.live.request('agents', {});
    const frame = JSON.parse(t.last().sent[0] ?? '') as Record<string, unknown>;
    expect(frame).toMatchObject({ type: 'request', op: 'agents', project: 'hostforge' });

    // Switching projects while a request is in flight drops its late response.
    t.live.setProject('linkshort');
    t.last().h.message(JSON.stringify({ type: 'response', id: 'r1', project: 'hostforge', ok: true, data: { stale: true } }));
    await expect(p).rejects.toMatchObject({ message: 'The response belongs to another project.', unavailable: true });
  });
});

describe('project watches', () => {
  it('re-watches a new project on the same open socket without closing it', () => {
    const t = setup();
    t.live.watch({ page: 'agents', detail: null, project: 'hostforge' });
    t.live.start();
    t.last().h.open();
    expect(t.last().sent).toEqual([JSON.stringify({ type: 'watch', page: 'agents', detail: null, project: 'hostforge' })]);
    t.live.watch({ page: 'agents', detail: null, project: 'linkshort' });
    expect(t.sockets).toHaveLength(1);
    expect(t.sockets[0]?.closed).toBe(false);
    expect(t.last().sent[1]).toBe(JSON.stringify({ type: 'watch', page: 'agents', detail: null, project: 'linkshort' }));
    // Re-sending the same watch with the same project is a no-op.
    t.live.watch({ page: 'agents', detail: null, project: 'linkshort' });
    expect(t.last().sent).toHaveLength(2);
  });

  it('keeps subscriptions across a switch and includes the project in unsubscribe frames', () => {
    const t = setup();
    const sub = { type: 'subscribe', id: 'agent:hostforge:builder-01', what: 'agent', agent: 'builder-01', project: 'hostforge' } as const;
    t.live.subscribe(sub);
    t.live.setProject('hostforge');
    t.live.start();
    t.last().h.open();
    expect(t.last().sent).toContain(JSON.stringify(sub));
    t.live.setProject('linkshort');
    t.live.watch({ page: 'agents', detail: null, project: 'linkshort' });
    expect(t.last().sent.some((x) => x.includes('agent:hostforge:builder-01'))).toBe(true);
    t.live.unsubscribe(sub.id);
    expect(t.last().sent.at(-1)).toBe(JSON.stringify({ type: 'unsubscribe', id: sub.id, project: 'linkshort' }));
    expect(t.sockets[0]?.closed).toBe(false);
  });
});
