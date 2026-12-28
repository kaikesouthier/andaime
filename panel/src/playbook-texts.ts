// The playbook texts the Playbooks page has asked for. A text never changes for its
// hash, so each is fetched once and kept; a failed fetch is remembered until Retry clears it, so a
// render does not ask again in a loop. Texts are read over the live socket's request RPC when it
// is available, falling back to the HTTP API otherwise.

import { UnauthorizedError } from './api.ts';
import type { Api } from './api.ts';
import { LiveRpcError } from './live.ts';
import { parsePlaybookText } from './schema.ts';

export type TextState =
  | { readonly kind: 'loading' }
  | { readonly kind: 'error'; readonly text: string }
  | { readonly kind: 'ok'; readonly text: string };

const LOADING: TextState = { kind: 'loading' };

/** Reads one value over the live socket (`Live.request`). */
export type LiveRequest = (op: string, args?: Readonly<Record<string, unknown>>) => Promise<unknown>;

export class PlaybookTexts {
  readonly #api: Pick<Api, 'playbookText'>;
  readonly #onChange: () => void;
  readonly #request: LiveRequest | null;
  readonly #texts = new Map<string, TextState>();
  #live = true;

  constructor(api: Pick<Api, 'playbookText'>, onChange: () => void, request: LiveRequest | null = null) {
    this.#api = api;
    this.#onChange = onChange;
    this.#request = request;
  }

  /** The text's state, fetching it the first time it is asked for. */
  get(name: string, hash: string): TextState {
    const key = `${name}/${hash}`;
    const known = this.#texts.get(key);
    if (known) return known;
    this.#texts.set(key, LOADING);
    const request = this.#request;
    const load =
      request === null
        ? this.#api.playbookText(name, hash)
        : request('playbook_text', { name, hash }).then(parsePlaybookText, (e: unknown) => {
            if (e instanceof LiveRpcError && e.unavailable) return this.#api.playbookText(name, hash);
            throw e;
          });
    load.then(
      (t) => {
        this.#settle(key, { kind: 'ok', text: t.text });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        this.#settle(key, { kind: 'error', text: `Could not load ${name} ${hash}: ${e instanceof Error ? e.message : String(e)}` });
      },
    );
    return LOADING;
  }

  /** Forgets the failed fetches, so they are asked for again. */
  retry(): void {
    for (const [key, s] of this.#texts) if (s.kind === 'error') this.#texts.delete(key);
    this.#onChange();
  }

  /** Stops telling the page: it is gone. */
  stop(): void {
    this.#live = false;
  }

  #settle(key: string, s: TextState): void {
    this.#texts.set(key, s);
    if (this.#live) this.#onChange();
  }
}
