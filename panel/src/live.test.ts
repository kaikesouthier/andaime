import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEFAULT_BACKOFF, backoffDelay, browserSocket, socketUrl } from './live.ts';
import { ProtocolError } from './schema.ts';
import { DEMO } from './test/fixtures.ts';
import { setup } from './test/live.ts';

describe('backoff', () => {
  it('doubles from 1 s up to 30 s', () => {
    const delays = [0, 1, 2, 3, 4, 5, 6, 10].map((a) => backoffDelay(a, DEFAULT_BACKOFF, () => 0));
    expect(delays).toEqual([1000, 2000, 4000, 8000, 16_000, 30_000, 30_000, 30_000]);
  });

  it('takes up to the jitter share off each delay', () => {
    expect(backoffDelay(0, DEFAULT_BACKOFF, () => 1)).toBe(800);
    expect(backoffDelay(3, { initialMs: 500, maxMs: 2000, jitter: 0.5 }, () => 0.5)).toBe(1500);
  });
});

describe('live connection', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('connects, reports its state and passes on messages', () => {
    const t = setup();
    t.live.start();
    expect(t.states).toEqual(['connecting']);
    expect(t.last().url).toBe('ws://panel/api/live');
    t.last().h.open();
    expect(t.states).toEqual(['connecting', 'open']);
    t.last().h.message(JSON.stringify({ type: 'overview', data: DEMO }));
    t.last().h.message(JSON.stringify({ type: 'watch_error', error: 'no such project', status: 404 }));
    t.last().h.message('not json');
    t.last().h.message(JSON.stringify({ type: 'something new' }));
    expect(t.messages.map((m) => m.type)).toEqual(['overview', 'watch_error']);
  });

  it('reports an unreadable message, skips it and keeps the connection', async () => {
    const errors: ProtocolError[] = [];
    const t = setup([], { onError: (e) => errors.push(e) });
    t.live.start();
    t.last().h.open();
    t.last().h.message(JSON.stringify({ type: 'overview', data: { demo: 'not a boolean' } }));
    expect(errors).toHaveLength(1);
    expect(errors[0]).toBeInstanceOf(ProtocolError);
    expect(errors[0]?.messageType).toBe('overview');
    t.last().h.message('not json');
    expect(errors.map((e) => e.messageType)).toEqual(['overview', null]);
    // Unknown types are still ignored silently.
    t.last().h.message(JSON.stringify({ type: 'something new' }));
    expect(errors).toHaveLength(2);
    expect(t.messages).toEqual([]);

    // The next readable message still arrives, on the same socket.
    t.last().h.message(JSON.stringify({ type: 'overview', data: DEMO }));
    expect(t.messages.map((m) => m.type)).toEqual(['overview']);
    await vi.advanceTimersByTimeAsync(5000);
    expect(t.states).toEqual(['connecting', 'open']);
    expect(t.sockets).toHaveLength(1);
    expect(t.sockets[0]?.closed).toBe(false);
  });

  it('reconnects with exponential backoff, checking the controller first', async () => {
    const t = setup(['down', 'down', 'ok']);
    t.live.start();
    t.last().h.open();
    t.last().h.close();
    expect(t.states).toEqual(['connecting', 'open', 'reconnecting']);

    await vi.advanceTimersByTimeAsync(999);
    expect(t.probe).toHaveBeenCalledTimes(0);
    await vi.advanceTimersByTimeAsync(1);
    expect(t.probe).toHaveBeenCalledTimes(1);
    expect(t.sockets).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(1999);
    expect(t.probe).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(t.probe).toHaveBeenCalledTimes(2);

    await vi.advanceTimersByTimeAsync(4000);
    expect(t.probe).toHaveBeenCalledTimes(3);
    expect(t.sockets).toHaveLength(2);
    t.last().h.open();
    expect(t.states).toEqual(['connecting', 'open', 'reconnecting', 'open']);

    // A connection that only opened did not prove itself: the next wait goes on doubling.
    t.last().h.close();
    await vi.advanceTimersByTimeAsync(7999);
    expect(t.probe).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(1);
    expect(t.probe).toHaveBeenCalledTimes(4);
  });

  it('starts the backoff over only after ten seconds of readable messages', async () => {
    const t = setup();
    const good = JSON.stringify({ type: 'something new' });
    const bad = JSON.stringify({ type: 'overview', data: {} });
    /** Drops the socket and returns how long the panel waited before it asked the controller. */
    const waited = async (): Promise<number> => {
      const before = t.probe.mock.calls.length;
      t.last().h.close();
      let ms = 0;
      while (t.probe.mock.calls.length === before) {
        await vi.advanceTimersByTimeAsync(1000);
        ms += 1000;
      }
      t.last().h.open();
      return ms;
    };
    t.live.start();
    t.last().h.open();
    expect(await waited()).toBe(1000);
    // Five good seconds, a bad message and nine more: not yet ten in a row.
    t.last().h.message(good);
    await vi.advanceTimersByTimeAsync(5000);
    t.last().h.message(bad);
    t.last().h.message(good);
    await vi.advanceTimersByTimeAsync(9000);
    t.last().h.message(good);
    expect(await waited()).toBe(2000);
    t.last().h.message(good);
    await vi.advanceTimersByTimeAsync(10_000);
    t.last().h.message(good);
    expect(await waited()).toBe(1000);
  });

  it('stops for good when the session has ended', async () => {
    const t = setup(['signed-out']);
    t.live.start();
    t.last().h.close();
    await vi.advanceTimersByTimeAsync(1000);
    expect(t.states).toEqual(['connecting', 'reconnecting', 'stopped']);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(t.sockets).toHaveLength(1);
  });

  it('ignores a late close from a socket it already replaced', async () => {
    const t = setup();
    t.live.start();
    const first = t.last();
    first.h.close();
    await vi.advanceTimersByTimeAsync(1000);
    expect(t.sockets).toHaveLength(2);
    t.last().h.open();
    first.h.close();
    first.h.message(JSON.stringify({ type: 'watch_error', error: 'old', status: 404 }));
    expect(t.states.at(-1)).toBe('open');
    expect(t.messages).toEqual([]);
  });

  it('skips the wait on reconnectNow, and stop() ends everything', async () => {
    const t = setup();
    t.live.start();
    t.last().h.close();
    t.live.reconnectNow();
    await vi.advanceTimersByTimeAsync(0);
    expect(t.probe).toHaveBeenCalledTimes(1);
    expect(t.sockets).toHaveLength(2);
    t.live.stop();
    expect(t.last().closed).toBe(true);
    expect(t.states.at(-1)).toBe('stopped');
    await vi.advanceTimersByTimeAsync(60_000);
    expect(t.sockets).toHaveLength(2);
  });

  it('keeps a single retry loop when Retry is pressed during a check', async () => {
    const t = setup(['down', 'down', 'down', 'down']);
    t.live.start();
    t.last().h.close();
    t.live.reconnectNow();
    t.live.reconnectNow();
    await vi.advanceTimersByTimeAsync(0);
    expect(t.probe).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(10_000);
    // One wait of 2 s (the second probe's), then 4 s, not two interleaved loops.
    expect(t.probe).toHaveBeenCalledTimes(4);
  });

  it('retries when opening the socket throws', async () => {
    let calls = 0;
    const t = setup([], {
      socket: () => {
        calls++;
        throw new Error('blocked');
      },
    });
    t.live.start();
    expect(t.states).toEqual(['connecting', 'reconnecting']);
    await vi.advanceTimersByTimeAsync(1000);
    expect(calls).toBe(2);
  });

  it('builds ws and wss URLs', () => {
    expect(socketUrl({ protocol: 'https:', host: 'ctl:7300' }, '/api/live')).toBe('wss://ctl:7300/api/live');
    expect(socketUrl({ protocol: 'http:', host: '127.0.0.1:7300' }, '/api/live?demo=1')).toBe('ws://127.0.0.1:7300/api/live?demo=1');
  });
});

describe('an Overview of which only the changes come', () => {
  const whole = JSON.stringify({ type: 'overview', project: 'one', data: DEMO });
  const changes = (project: string, data: unknown): string => JSON.stringify({ type: 'overview_changes', project, data });
  const connected = () => {
    const errors: ProtocolError[] = [];
    const t = setup([], { onError: (e) => errors.push(e) });
    t.live.start();
    t.last().h.open();
    return { ...t, errors };
  };

  it('is read as the whole one it makes', () => {
    const t = connected();
    t.last().h.message(whole);
    t.last().h.message(changes('one', { elapsed_ms: DEMO.elapsed_ms + 2000 }));
    t.last().h.message(changes('one', {}));
    expect(t.messages[0]).toEqual({ type: 'overview', project: 'one', data: DEMO });
    const later = { type: 'overview', project: 'one', data: { ...DEMO, elapsed_ms: DEMO.elapsed_ms + 2000 } };
    expect(t.messages.slice(1)).toEqual([later, later]);
    expect(t.errors).toEqual([]);
  });

  it('is refused without the one it changes: none came yet, or another project’s', () => {
    const t = connected();
    t.last().h.message(changes('one', {}));
    t.last().h.message(whole);
    t.last().h.message(changes('two', {}));
    expect(t.errors).toHaveLength(2);
    expect(t.messages).toHaveLength(1);
  });

  it('keeps the last good Overview when a delta cannot be read, so later deltas still arrive', () => {
    const t = connected();
    t.last().h.message(whole);
    t.last().h.message(changes('one', { elapsed_ms: 'soon' }));
    expect(t.errors).toHaveLength(1);
    expect(t.messages).toHaveLength(1);
    const gate = { ...DEMO.gate, waiting: 7 };
    t.last().h.message(changes('one', { gate }));
    expect(t.messages).toHaveLength(2);
    expect(t.messages[1]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, gate } });
    // The refused change left no trace: a later valid value of the same field is read anew.
    const elapsed_ms = DEMO.elapsed_ms + 5000;
    t.last().h.message(changes('one', { elapsed_ms }));
    expect(t.messages).toHaveLength(3);
    expect(t.messages[2]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, gate, elapsed_ms } });
    expect(t.errors).toHaveLength(1);
  });

  it('does not base changes on a whole Overview that could not be read', () => {
    const t = connected();
    const bad = JSON.stringify({ type: 'overview', project: 'one', data: { ...DEMO, demo: 'not a boolean' } });
    t.last().h.message(bad);
    t.last().h.message(changes('one', {}));
    expect(t.errors).toHaveLength(2);
    expect(t.messages).toEqual([]);
    t.last().h.message(whole);
    const elapsed_ms = DEMO.elapsed_ms + 2000;
    t.last().h.message(changes('one', { elapsed_ms }));
    expect(t.messages).toHaveLength(2);
    expect(t.messages[1]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, elapsed_ms } });
    // A refused whole does not replace a base that was good: later deltas still change it.
    t.last().h.message(bad);
    const gate = { ...DEMO.gate, waiting: 4 };
    t.last().h.message(changes('one', { gate }));
    expect(t.messages).toHaveLength(3);
    expect(t.messages[2]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, elapsed_ms, gate } });
    expect(t.errors).toHaveLength(3);
  });

  it('passes an error Overview on without making it the base later changes merge into', () => {
    const t = connected();
    t.last().h.message(whole);
    t.last().h.message(JSON.stringify({ type: 'overview', project: 'one', data: { error: 'locked' } }));
    expect(t.messages[1]).toEqual({ type: 'overview', project: 'one', data: { error: 'locked' } });
    const elapsed_ms = DEMO.elapsed_ms + 2000;
    t.last().h.message(changes('one', { elapsed_ms }));
    expect(t.messages).toHaveLength(3);
    expect(t.messages[2]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, elapsed_ms } });
    expect(t.errors).toEqual([]);
  });

  it('does not let an error Overview stand in for a missing base', () => {
    const t = connected();
    t.last().h.message(JSON.stringify({ type: 'overview', project: 'one', data: { error: 'locked' } }));
    t.last().h.message(changes('one', {}));
    expect(t.errors).toHaveLength(1);
    expect(t.messages).toHaveLength(1);
    t.last().h.message(whole);
    const elapsed_ms = DEMO.elapsed_ms + 3000;
    t.last().h.message(changes('one', { elapsed_ms }));
    expect(t.messages).toHaveLength(3);
    expect(t.messages[2]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, elapsed_ms } });
    expect(t.errors).toHaveLength(1);
  });

  it('keeps the last good Overview when changes would turn it into an error body', () => {
    const t = connected();
    t.last().h.message(whole);
    t.last().h.message(changes('one', { error: 'locked' }));
    expect(t.errors).toHaveLength(1);
    expect(t.messages).toHaveLength(1);
    const elapsed_ms = DEMO.elapsed_ms + 4000;
    t.last().h.message(changes('one', { elapsed_ms }));
    expect(t.messages).toHaveLength(2);
    expect(t.messages[1]).toEqual({ type: 'overview', project: 'one', data: { ...DEMO, elapsed_ms } });
  });
});

describe('the browser’s socket', () => {
  class FakeWebSocket extends EventTarget {
    static last: FakeWebSocket;
    binaryType = 'blob';
    readonly url: string;
    constructor(url: string) {
      super();
      this.url = url;
      FakeWebSocket.last = this;
    }
    says(data: unknown): void {
      this.dispatchEvent(new MessageEvent('message', { data }));
    }
  }
  const pack = async (text: string): Promise<ArrayBuffer> =>
    new Response(new Response(text).body?.pipeThrough(new CompressionStream('gzip'))).arrayBuffer();

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('unpacks what comes packed, and nothing overtakes it', async () => {
    vi.stubGlobal('WebSocket', FakeWebSocket);
    const got: unknown[] = [];
    browserSocket('wss://ctl/api/live?demo=1', { open: vi.fn(), message: (d) => got.push(d), close: vi.fn() });
    const ws = FakeWebSocket.last;
    expect(ws.url).toBe('wss://ctl/api/live?demo=1&small=1');
    expect(ws.binaryType).toBe('arraybuffer');
    const [long, longer] = [await pack('a'.repeat(9000)), await pack('b'.repeat(90_000))];
    ws.says('first');
    ws.says(longer);
    ws.says('second');
    ws.says(long);
    ws.says(new ArrayBuffer(5));
    ws.says('last');
    await vi.waitFor(() => {
      expect(got).toHaveLength(6);
    });
    expect(got).toEqual(['first', 'b'.repeat(90_000), 'second', 'a'.repeat(9000), '', 'last']);
  });

  it('asks for whole messages where the browser cannot unpack', () => {
    vi.stubGlobal('WebSocket', FakeWebSocket);
    vi.stubGlobal('DecompressionStream', undefined);
    browserSocket('wss://ctl/api/live', { open: vi.fn(), message: vi.fn(), close: vi.fn() });
    expect(FakeWebSocket.last.url).toBe('wss://ctl/api/live');
  });
});
