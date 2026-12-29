// The live connection after silence, sleep and hiding: when a socket is asked, replaced or left alone.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { watchMessage } from './live.ts';
import type { ProbeResult } from './live.ts';
import { setup } from './test/live.ts';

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
