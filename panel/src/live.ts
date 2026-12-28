// `/api/live`: one WebSocket that the controller pushes the overview to every couple of seconds,
// and the page and detail the panel watches (`agents`, `agent`, `tasks`, `task`) when they change.
// The panel says what it watches with a `watch` message, sent on every connect. When it drops, the
// panel waits with exponential backoff (with jitter), checks over HTTP that the controller is back
// and the session still valid, then reconnects. A message the panel cannot read is reported and
// skipped: a new connection would only bring it again.
//
// A panel nobody sees keeps its socket and says so (`visible`): the controller then sends little.
// Browsers run the timers of a hidden tab late, up to a minute, so silence is measured by the
// clock, and a silent socket is asked (`ping`) before it is taken for dead. That catches sleeping
// laptops and dead proxies, which never send a close. A panel that is looked at again does not wait
// for any timer (`wake`). A controller from before these two messages ignores them: it goes on
// sending everything, which answers the `ping` too.

import { ProtocolError, parseLiveMessage } from './schema.ts';
import type { LastOverview } from './schema.ts';
import type { LiveMessage, Subscribe, Watch } from './types.ts';

export type ConnectionState = 'connecting' | 'open' | 'reconnecting' | 'stopped';

/** A failed read RPC over the live socket. `unavailable` says the socket could not carry it. */
export class LiveRpcError extends Error {
  override name = 'LiveRpcError';
  readonly status: number;
  readonly unavailable: boolean;

  constructor(message: string, status: number, unavailable = false) {
    super(message);
    this.status = status;
    this.unavailable = unavailable;
  }
}

interface PendingRequest {
  readonly resolve: (value: unknown) => void;
  readonly reject: (error: LiveRpcError) => void;
  readonly timer: ReturnType<typeof setTimeout>;
  /** The project the request was sent for, so a response for another one is refused. */
  readonly project: string | null;
}

export interface SocketHandlers {
  open(): void;
  message(data: unknown): void;
  close(): void;
}

/** An open socket, as the panel uses it. */
export interface LiveSocket {
  /** Sends a text message; only called after `open`. */
  send(text: string): void;
  close(): void;
}

/** Opens a socket. Tests pass a fake. */
export type SocketFactory = (url: string, handlers: SocketHandlers) => LiveSocket;

/** The `watch` message: which page the panel shows, the agent or task in detail, and its project. */
export function watchMessage(w: Watch): string {
  const frame: Record<string, unknown> = { type: 'watch', page: w.page, detail: w.detail };
  if (w.project !== undefined) frame['project'] = w.project;
  return JSON.stringify(frame);
}

/** `ok`: reconnect now; `down`: try again later; `signed-out`: stop for good. */
export type ProbeResult = 'ok' | 'down' | 'signed-out';

export interface BackoffOptions {
  readonly initialMs: number;
  readonly maxMs: number;
  /** 0–1: how much of each delay is random. */
  readonly jitter: number;
}

export const DEFAULT_BACKOFF: BackoffOptions = { initialMs: 1000, maxMs: 30_000, jitter: 0.2 };

/** How long readable messages must come before the next drop waits as after the first one. */
const SETTLED_MS = 10_000;
/** How long a silent socket gets to answer a `ping`. */
const ANSWER_MS = 4000;
/** The same when somebody waits for it (`wake`), and after more than twice the silence allowed: a
 * socket that lives never gets there. */
const HASTY_ANSWER_MS = 1500;
/** What has arrived but stands in line behind a late timer gets this long to be handled. */
const TURN_MS = 100;
/** A message this recent says that the socket lives: `wake` need not ask. */
const FRESH_MS = 2500;
/** An attempt to connect younger than this is on its way: `wake` leaves it alone. */
const ATTEMPT_MS = 3000;

/** The wait before reconnect attempt `attempt` (0-based): doubling, capped, minus some jitter. */
export function backoffDelay(attempt: number, opts: BackoffOptions, random: () => number): number {
  const base = Math.min(opts.maxMs, opts.initialMs * 2 ** Math.max(0, attempt));
  return Math.round(base * (1 - opts.jitter * random()));
}

export interface LiveOptions {
  readonly url: string;
  readonly socket: SocketFactory;
  readonly probe: () => Promise<ProbeResult>;
  readonly onMessage: (msg: LiveMessage) => void;
  readonly onState: (state: ConnectionState) => void;
  /** A subscription the controller refused; the message is also forwarded to `onMessage`. */
  readonly onSubscriptionError?: (msg: Extract<LiveMessage, { type: 'subscription_error' }>) => void;
  readonly backoff?: BackoffOptions;
  /** Ask the socket after this long without a message. The controller pushes about every 2 s, and
   * every 10 s to a hidden panel. */
  readonly staleAfterMs?: number;
  /** How long a read RPC waits for its response. */
  readonly requestTimeoutMs?: number;
  readonly random?: () => number;
  /** A message this panel cannot read (schema drift, a cut message). It is skipped. */
  readonly onError?: (error: ProtocolError) => void;
}

export class Live {
  readonly #opts: LiveOptions;
  readonly #backoff: BackoffOptions;
  readonly #staleAfterMs: number;
  readonly #requestTimeoutMs: number;
  #state: ConnectionState = 'stopped';
  #socket: LiveSocket | null = null;
  #watch: Watch | null = null;
  /** The project selected on the panel, attached to read RPCs and unsubscribes. */
  #project: string | null = null;
  /** The watch the open socket was last told, so an unchanged one is not sent again. */
  #sent: string | null = null;
  /** Subscriptions survive reconnects and are sent again on every open. */
  readonly #subscriptions = new Map<string, Subscribe>();
  /** Subscriptions already sent on the current open socket. */
  readonly #sentSubscriptions = new Set<string>();
  /** Read RPCs waiting for their `response`. */
  readonly #pending = new Map<string, PendingRequest>();
  #requestSeq = 0;
  /** Bumped for every socket and every stop, so late callbacks of an old one are ignored. */
  #generation = 0;
  #attempt = 0;
  /** Since when every message of this connection could be read; `null` before the first. */
  #goodSince: number | null = null;
  #hidden = false;
  /** This attempt skipped the check over HTTP: when it fails, that check says why. */
  #eager = false;
  /** When the last message came, or the attempt to connect began. */
  #heard = 0;
  /** How far the doubt about a silent socket went since then. */
  #doubt: 'none' | 'asked' | 'last turn' = 'none';
  #retryTimer: ReturnType<typeof setTimeout> | null = null;
  #silenceTimer: ReturnType<typeof setTimeout> | null = null;

  constructor(opts: LiveOptions) {
    this.#opts = opts;
    this.#backoff = opts.backoff ?? DEFAULT_BACKOFF;
    this.#staleAfterMs = opts.staleAfterMs ?? 15_000;
    this.#requestTimeoutMs = opts.requestTimeoutMs ?? 15_000;
  }

  get state(): ConnectionState {
    return this.#state;
  }

  /** Whether a message can be sent on the current socket right now. */
  get open(): boolean {
    return this.#state === 'open' && this.#socket !== null;
  }

  start(): void {
    if (this.#state !== 'stopped') return;
    this.#attempt = 0;
    this.#setState('connecting');
    this.#connect();
  }

  stop(): void {
    this.#generation++;
    this.#clearTimers();
    this.#closeSocket();
    this.#failPending('The live connection stopped.', true);
    this.#setState('stopped');
  }

  /** Whether nobody sees the panel. The controller sends a hidden one little, and what changed as
   * soon as it is seen again. */
  setHidden(hidden: boolean): void {
    if (this.#hidden === hidden) return;
    this.#hidden = hidden;
    if (this.#state === 'open') this.#say({ type: 'visible', on: !hidden });
  }

  /**
   * The panel is looked at again, or the network is back: nothing waits for a timer now. An open
   * socket that was not heard just now is asked whether it is there; without one, a new one opens.
   */
  wake(): void {
    if (this.#state === 'stopped') return;
    const silent = Date.now() - this.#heard;
    if (this.#state === 'open') {
      if (this.#doubt === 'none' && silent > FRESH_MS) this.#ask(HASTY_ANSWER_MS);
    } else if (this.#socket === null || silent >= ATTEMPT_MS) this.#connectNow();
  }

  /** Tells the controller what the panel watches: now if the socket is open, and on every connect. */
  watch(w: Watch): void {
    this.#watch = w;
    if (this.#state === 'open') this.#sendWatch();
  }

  /** Sets the selected project carried by read RPCs and unsubscribes (the watch carries its own). */
  setProject(project: string | null): void {
    this.#project = project;
  }

  get project(): string | null {
    return this.#project;
  }

  /** Subscribes to an agent's transcript or a worker's window; re-sent on every reconnect. */
  subscribe(sub: Subscribe): void {
    const text = JSON.stringify(sub);
    const known = this.#subscriptions.get(sub.id);
    const same = known !== undefined && JSON.stringify(known) === text;
    this.#subscriptions.set(sub.id, sub);
    if (this.#state === 'open' && !(same && this.#sentSubscriptions.has(sub.id))) this.#sendSubscription(sub);
  }

  /** Ends a subscription; the server drops it with the socket too, so it is only sent while open. */
  unsubscribe(id: string): void {
    this.#subscriptions.delete(id);
    this.#sentSubscriptions.delete(id);
    if (this.#state === 'open') {
      const frame: Record<string, unknown> = { type: 'unsubscribe', id };
      if (this.#project !== null) frame['project'] = this.#project;
      this.#say(frame);
    }
  }

  /** A read RPC over the live socket: `request` out, matching `response` back. */
  request<T = unknown>(op: string, args: Readonly<Record<string, unknown>> = {}, timeoutMs?: number): Promise<T> {
    if (!this.open || this.#socket === null) {
      return Promise.reject(new LiveRpcError('The live connection is not open.', 0, true));
    }
    const id = `r${String(++this.#requestSeq)}`;
    const socket = this.#socket;
    const project = this.#project;
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new LiveRpcError(`The controller did not answer ${op} in time.`, 0));
      }, timeoutMs ?? this.#requestTimeoutMs);
      this.#pending.set(id, {
        resolve: (value) => {
          resolve(value as T);
        },
        reject,
        timer,
        project,
      });
      try {
        const frame: Record<string, unknown> = { type: 'request', id, op, args };
        if (project !== null) frame['project'] = project;
        socket.send(JSON.stringify(frame));
      } catch {
        clearTimeout(timer);
        this.#pending.delete(id);
        reject(new LiveRpcError('Could not send the request on the live connection.', 0, true));
      }
    });
  }

  /** Skips the wait, on Retry. */
  reconnectNow(): void {
    if (this.#state !== 'reconnecting') return;
    this.#attempt = 0;
    this.#clearTimers();
    void this.#retry();
  }

  /** Retry / refresh: re-sends the watch and subscriptions on an open socket, or reconnects now. */
  refresh(): void {
    if (this.#state === 'reconnecting') {
      this.reconnectNow();
      return;
    }
    if (this.#state !== 'open') return;
    this.#sent = null;
    this.#sendWatch();
    this.#sentSubscriptions.clear();
    for (const sub of this.#subscriptions.values()) this.#sendSubscription(sub);
  }

  #setState(state: ConnectionState): void {
    if (this.#state === state) return;
    this.#state = state;
    this.#opts.onState(state);
  }

  #connect(): void {
    this.#closeSocket();
    this.#clearTimers();
    const gen = ++this.#generation;
    const current = (): boolean => gen === this.#generation;
    const last: LastOverview = { project: undefined, data: null };
    this.#hear();
    try {
      this.#socket = this.#opts.socket(this.#opts.url, {
        open: () => {
          if (!current()) return;
          this.#hear();
          this.#eager = false;
          this.#goodSince = null;
          this.#sent = null;
          this.#sentSubscriptions.clear();
          this.#setState('open');
          if (this.#hidden) this.#say({ type: 'visible', on: false });
          this.#sendWatch();
          for (const sub of this.#subscriptions.values()) this.#sendSubscription(sub);
        },
        message: (data) => {
          if (!current()) return;
          this.#hear();
          if (typeof data !== 'string') return;
          let msg: LiveMessage | null;
          try {
            msg = parseLiveMessage(data, last);
          } catch (e) {
            // An unknown message type is `null` above; a ProtocolError means the controller and
            // this panel disagree, which must show: the page would look healthy and stand still.
            this.#goodSince = null;
            this.#opts.onError?.(e instanceof ProtocolError ? e : new ProtocolError(e instanceof Error ? e.message : String(e)));
            return;
          }
          this.#goodSince ??= Date.now();
          if (Date.now() - this.#goodSince >= SETTLED_MS) this.#attempt = 0;
          if (!msg) return;
          if (msg.type === 'response') {
            this.#settleResponse(msg);
            return;
          }
          if (msg.type === 'subscription_error') this.#opts.onSubscriptionError?.(msg);
          this.#opts.onMessage(msg);
        },
        close: () => {
          if (current()) this.#dropped();
        },
      });
    } catch {
      this.#dropped();
      return;
    }
    // A connection attempt that never opens counts as dropped too.
    this.#checkSilenceIn(this.#staleAfterMs);
  }

  /** Connects without a wait and without the check over HTTP. */
  #connectNow(): void {
    this.#attempt = 0;
    this.#eager = true;
    this.#connect();
  }

  #dropped(): void {
    const eager = this.#eager;
    this.#eager = false;
    this.#disconnect('The live connection dropped.');
    if (eager) void this.#retry();
    else this.#schedule();
  }

  #disconnect(why: string): void {
    this.#generation++;
    this.#closeSocket();
    this.#clearTimers();
    this.#sentSubscriptions.clear();
    this.#failPending(why, true);
    this.#setState('reconnecting');
  }

  #schedule(): void {
    const delay = backoffDelay(this.#attempt, this.#backoff, this.#opts.random ?? Math.random);
    this.#attempt++;
    // Two probes can be in flight (a Retry during a probe); only one wait may follow them.
    if (this.#retryTimer !== null) clearTimeout(this.#retryTimer);
    this.#retryTimer = setTimeout(() => {
      this.#retryTimer = null;
      void this.#retry();
    }, delay);
  }

  async #retry(): Promise<void> {
    const gen = this.#generation;
    let result: ProbeResult;
    try {
      result = await this.#opts.probe();
    } catch {
      result = 'down';
    }
    if (gen !== this.#generation || this.#state !== 'reconnecting') return;
    if (result === 'signed-out') this.stop();
    else if (result === 'ok') this.#connect();
    else this.#schedule();
  }

  #sendWatch(): void {
    if (!this.#watch || !this.#socket) return;
    const text = watchMessage(this.#watch);
    if (text !== this.#sent && this.#send(text)) this.#sent = text;
  }

  #sendSubscription(sub: Subscribe): void {
    if (this.#say(sub)) this.#sentSubscriptions.add(sub.id);
  }

  #say(frame: Readonly<Record<string, unknown>> | Subscribe): boolean {
    return this.#send(JSON.stringify(frame));
  }

  /** Whether it went out. A socket that is closing throws: its close handler connects again, and
   * everything the controller must know goes out anew. */
  #send(text: string): boolean {
    if (!this.#socket) return false;
    try {
      this.#socket.send(text);
      return true;
    } catch {
      return false;
    }
  }

  #settleResponse(msg: Extract<LiveMessage, { type: 'response' }>): void {
    const pending = this.#pending.get(msg.id);
    if (!pending) return;
    this.#pending.delete(msg.id);
    clearTimeout(pending.timer);
    if (
      msg.project !== undefined &&
      ((pending.project !== null && msg.project !== pending.project) || (this.#project !== null && msg.project !== this.#project))
    ) {
      pending.reject(new LiveRpcError('The response belongs to another project.', 0, true));
      return;
    }
    if (msg.ok) pending.resolve(msg.data);
    else pending.reject(new LiveRpcError(msg.error, msg.status));
  }

  #failPending(message: string, unavailable: boolean): void {
    for (const [id, pending] of this.#pending) {
      this.#pending.delete(id);
      clearTimeout(pending.timer);
      pending.reject(new LiveRpcError(message, 0, unavailable));
    }
  }

  #hear(): void {
    this.#heard = Date.now();
    this.#doubt = 'none';
  }

  #checkSilenceIn(ms: number): void {
    if (this.#silenceTimer !== null) clearTimeout(this.#silenceTimer);
    this.#silenceTimer = setTimeout(() => {
      this.#silenceTimer = null;
      this.#checkSilence();
    }, ms);
  }

  /** The timer may be late, and the message it did not see may be next in line: only the clock says
   * how long it was silent, and a silent socket is asked, then given a last turn. */
  #checkSilence(): void {
    const silent = Math.max(0, Date.now() - this.#heard);
    if (this.#doubt === 'last turn') {
      if (this.#state !== 'open') {
        this.#dropped();
        return;
      }
      this.#disconnect('The live connection went silent.');
      this.#connectNow();
    } else if (this.#doubt === 'none' && silent < this.#staleAfterMs) {
      this.#checkSilenceIn(this.#staleAfterMs - silent);
    } else if (this.#doubt === 'none' && this.#state === 'open') {
      this.#ask(silent > 2 * this.#staleAfterMs ? HASTY_ANSWER_MS : ANSWER_MS);
    } else {
      this.#doubt = 'last turn';
      this.#checkSilenceIn(TURN_MS);
    }
  }

  #ask(answerMs: number): void {
    this.#doubt = 'asked';
    this.#say({ type: 'ping' });
    this.#checkSilenceIn(answerMs);
  }

  #clearTimers(): void {
    if (this.#retryTimer !== null) clearTimeout(this.#retryTimer);
    if (this.#silenceTimer !== null) clearTimeout(this.#silenceTimer);
    this.#retryTimer = null;
    this.#silenceTimer = null;
  }

  #closeSocket(): void {
    const s = this.#socket;
    this.#socket = null;
    try {
      s?.close();
    } catch {
      // Already closed.
    }
  }
}

/** The text of a packed message; `''`, which is no message, when it cannot be unpacked. */
async function unpacked(data: ArrayBuffer): Promise<string> {
  try {
    const packed = new Response(data).body;
    return packed === null ? '' : await new Response(packed.pipeThrough(new DecompressionStream('gzip'))).text();
  } catch {
    return '';
  }
}

/**
 * The browser's WebSocket behind the `SocketFactory` interface. A browser that can unpack says so
 * (`small`): long messages then come packed, as binary ones, and an Overview as what changed in it.
 */
export const browserSocket: SocketFactory = (url, handlers) => {
  const small = typeof DecompressionStream === 'function';
  const ws = new WebSocket(small ? `${url}${url.includes('?') ? '&' : '?'}small=1` : url);
  ws.binaryType = 'arraybuffer';
  // Unpacking takes a turn or two: what came after waits for it, so nothing overtakes.
  let line: Promise<void> | null = null;
  ws.addEventListener('open', () => {
    handlers.open();
  });
  ws.addEventListener('message', (ev: MessageEvent<unknown>) => {
    const data = ev.data;
    if (line === null && !(data instanceof ArrayBuffer)) {
      handlers.message(data);
      return;
    }
    const text = data instanceof ArrayBuffer ? unpacked(data) : Promise.resolve(data);
    const mine: Promise<void> = Promise.all([text, line]).then(([t]) => {
      if (line === mine) line = null;
      handlers.message(t);
    });
    line = mine;
  });
  ws.addEventListener('close', () => {
    handlers.close();
  });
  return {
    send: (text) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(text);
    },
    close: () => {
      ws.close();
    },
  };
};

/** `ws://` or `wss://` URL of a path on this origin. */
export function socketUrl(loc: Pick<Location, 'protocol' | 'host'>, path: string): string {
  return `${loc.protocol === 'https:' ? 'wss:' : 'ws:'}//${loc.host}${path}`;
}
