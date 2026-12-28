import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DEFAULT_BACKOFF, Live, backoffDelay, browserSocket, socketUrl, watchMessage } from './live.ts';
import type { ConnectionState, LiveOptions, ProbeResult, SocketHandlers } from './live.ts';
import { ProtocolError } from './schema.ts';
import { DEMO } from './test/fixtures.ts';
import type { LiveMessage } from './types.ts';

interface FakeSocket {
  readonly url: string;
  readonly h: SocketHandlers;
  readonly sent: string[];
  closed: boolean;
}

function setup(probeResults: ProbeResult[] = [], over: Partial<LiveOptions> = {}) {
  const sockets: FakeSocket[] = [];
  const states: ConnectionState[] = [];
  const messages: LiveMessage[] = [];
  const probe = vi.fn(() => Promise.resolve(probeResults.shift() ?? 'ok'));
  const live = new Live({
    url: 'ws://panel/api/live',
    socket: (url, h) => {
      const s: FakeSocket = { url, h, sent: [], closed: false };
      sockets.push(s);
      return {
        send: (text) => {
          s.sent.push(text);
        },
        close: () => {
          s.closed = true;
        },
      };
    },
    probe,
    onMessage: (m) => messages.push(m),
    onState: (s) => states.push(s),
    random: () => 0,
    ...over,
  });
  const last = (): FakeSocket => {
    const s = sockets[sockets.length - 1];
    if (!s) throw new Error('no socket yet');
    return s;
  };
  return { live, sockets, states, messages, probe, last };
}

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

const PING = JSON.stringify({ type: 'ping' });
const NEWS = JSON.stringify({ type: 'something new' });

describe('a silent socket', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  /** An open panel whose socket has just said something. */
  const opened = (probeResults: ProbeResult[] = []) => {
    const t = setup(probeResults);
    t.live.watch({ page: 'tasks', detail: null });
    t.live.start();
    t.last().h.open();
    t.last().h.message(NEWS);
    t.last().sent.length = 0;
    return t;
  };
  /** The computer sleeps, or the browser froze the tab: the clock goes on, no timer runs. */
  const sleep = (ms: number): void => {
    vi.setSystemTime(Date.now() + ms);
  };

  it('is asked before it is taken for dead, and an answer clears it', async () => {
    const t = opened();
    await vi.advanceTimersByTimeAsync(14_999);
    expect(t.last().sent).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(t.last().sent).toEqual([PING]);
    await vi.advanceTimersByTimeAsync(3900);
    t.last().h.message(JSON.stringify({ type: 'pong' }));
    await vi.advanceTimersByTimeAsync(14_000);
    expect(t.last().sent).toEqual([PING]);
    expect(t.states).toEqual(['connecting', 'open']);
    expect(t.messages).toEqual([]);
  });

  it('is replaced at once when it does not answer, without a check over HTTP', async () => {
    const t = opened();
    await vi.advanceTimersByTimeAsync(15_000 + 4000 + 99);
    expect(t.states.at(-1)).toBe('open');
    await vi.advanceTimersByTimeAsync(1);
    expect(t.states.at(-1)).toBe('reconnecting');
    expect(t.sockets[0]?.closed).toBe(true);
    expect(t.sockets).toHaveLength(2);
    expect(t.probe).not.toHaveBeenCalled();
    t.last().h.open();
    expect(t.last().sent).toEqual([watchMessage({ page: 'tasks', detail: null })]);
  });

  it('is not taken for dead by a timer that comes an hour late', async () => {
    const t = opened();
    sleep(3_600_000);
    // The timer runs first, though the browser holds an hour of messages for the panel.
    await vi.advanceTimersByTimeAsync(15_000);
    expect(t.last().sent).toEqual([PING]);
    for (let i = 0; i < 120; i++) t.last().h.message(NEWS);
    await vi.advanceTimersByTimeAsync(14_000);
    expect(t.states).toEqual(['connecting', 'open']);
    expect(t.sockets).toHaveLength(1);
  });

  it('gets a last turn when even the wait for its answer ended late', async () => {
    const t = opened();
    await vi.advanceTimersByTimeAsync(15_000);
    sleep(60_000);
    await vi.advanceTimersByTimeAsync(4000);
    expect(t.states.at(-1)).toBe('open');
    t.last().h.message(JSON.stringify({ type: 'pong' }));
    await vi.advanceTimersByTimeAsync(1000);
    expect(t.states).toEqual(['connecting', 'open']);
  });

  it('is dropped when it never opens, and the next try waits', async () => {
    const t = setup(['down']);
    t.live.start();
    await vi.advanceTimersByTimeAsync(15_100);
    expect(t.states).toEqual(['connecting', 'reconnecting']);
    expect(t.sockets).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1000);
    expect(t.probe).toHaveBeenCalledTimes(1);
  });

  it('is left alone on wake when it was just heard, and asked when it was not', async () => {
    const t = opened();
    await vi.advanceTimersByTimeAsync(2000);
    t.live.wake();
    expect(t.last().sent).toEqual([]);
    await vi.advanceTimersByTimeAsync(6000);
    t.live.wake();
    t.live.wake();
    expect(t.last().sent).toEqual([PING]);
    t.last().h.message(NEWS);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(t.sockets).toHaveLength(1);
  });

  it.each([10_000, 3_600_000])('is replaced within two seconds of waking after %i ms of silence', async (ms) => {
    const t = opened();
    sleep(ms);
    t.live.wake();
    expect(t.last().sent).toEqual([PING]);
    await vi.advanceTimersByTimeAsync(1600);
    expect(t.sockets).toHaveLength(2);
    expect(t.probe).not.toHaveBeenCalled();
  });
});

describe('waking without a socket', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('connects at once, however long the wait had become, and only once', async () => {
    const t = setup(['down', 'down', 'down', 'down', 'down', 'down']);
    t.live.start();
    t.last().h.close();
    await vi.advanceTimersByTimeAsync(40_000);
    const probes = t.probe.mock.calls.length;
    expect(t.sockets).toHaveLength(1);
    // Showing a tab fires several events in a row.
    t.live.wake();
    t.live.wake();
    expect(t.sockets).toHaveLength(2);
    expect(t.probe).toHaveBeenCalledTimes(probes);
    t.last().h.open();
    expect(t.states.at(-1)).toBe('open');
  });

  it('gives up an attempt that hangs since before', async () => {
    const t = setup();
    t.live.start();
    await vi.advanceTimersByTimeAsync(3000);
    t.live.wake();
    expect(t.sockets).toHaveLength(2);
    expect(t.sockets[0]?.closed).toBe(true);
  });

  it('asks over HTTP at once when the socket is refused: the session may have ended', async () => {
    const t = setup(['signed-out']);
    t.live.start();
    t.last().h.open();
    t.last().h.close();
    t.live.wake();
    t.last().h.close();
    await vi.advanceTimersByTimeAsync(0);
    expect(t.probe).toHaveBeenCalledTimes(1);
    expect(t.states.at(-1)).toBe('stopped');
    t.live.wake();
    expect(t.sockets).toHaveLength(2);
  });

  it('goes back to waiting when the controller is still away', async () => {
    const t = setup(['down', 'ok']);
    t.live.start();
    t.last().h.close();
    t.live.wake();
    t.last().h.close();
    await vi.advanceTimersByTimeAsync(999);
    expect(t.probe).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(t.probe).toHaveBeenCalledTimes(2);
    expect(t.sockets).toHaveLength(3);
  });
});

describe('a hidden panel', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const visible = (on: boolean): string => JSON.stringify({ type: 'visible', on });

  it('says so, and keeps its socket for as long as it is told that it lives', async () => {
    const t = setup();
    t.live.start();
    t.last().h.open();
    t.live.setHidden(false);
    t.live.setHidden(true);
    t.live.setHidden(true);
    expect(t.last().sent).toEqual([visible(false)]);
    for (let s = 0; s < 3600; s += 10) {
      await vi.advanceTimersByTimeAsync(10_000);
      t.last().h.message(JSON.stringify({ type: 'alive' }));
    }
    t.live.setHidden(false);
    expect(t.last().sent).toEqual([visible(false), visible(true)]);
    expect(t.sockets).toHaveLength(1);
    expect(t.states).toEqual(['connecting', 'open']);
  });

  it('says so again on a new socket, before what it watches', async () => {
    const t = setup();
    t.live.watch({ page: 'tasks', detail: null });
    t.live.start();
    t.last().h.open();
    t.last().h.close();
    t.live.setHidden(true);
    await vi.advanceTimersByTimeAsync(1000);
    t.last().h.open();
    expect(t.last().sent).toEqual([visible(false), watchMessage({ page: 'tasks', detail: null })]);
  });
});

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
