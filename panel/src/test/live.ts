// What the tests of the live connection share: the connection on sockets that only take notes.

import { vi } from 'vitest';
import type { Mock } from 'vitest';
import { Live } from '../live.ts';
import type { ConnectionState, LiveOptions, ProbeResult, SocketHandlers } from '../live.ts';
import type { LiveMessage } from '../types.ts';

export interface FakeSocket {
  readonly url: string;
  readonly h: SocketHandlers;
  readonly sent: string[];
  closed: boolean;
}

/** The live connection of a test, and what it did. */
export interface LiveSetup {
  readonly live: Live;
  readonly sockets: FakeSocket[];
  readonly states: ConnectionState[];
  readonly messages: LiveMessage[];
  readonly probe: Mock<() => Promise<ProbeResult>>;
  /** The socket opened last. */
  readonly last: () => FakeSocket;
}

export function setup(probeResults: ProbeResult[] = [], over: Partial<LiveOptions> = {}): LiveSetup {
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
