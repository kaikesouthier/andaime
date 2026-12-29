// The socket under the live connection: what it is asked to do, and the browser's own.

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
