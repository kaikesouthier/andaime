// One request to the controller, and what goes wrong with it.

import { isErrorBody } from '../schema.ts';

export class ApiError extends Error {
  override name = 'ApiError';
  /** HTTP status, or 0 when the controller could not be reached. */
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

export class UnauthorizedError extends ApiError {
  override name = 'UnauthorizedError';

  constructor() {
    super('Signed out.', 401);
  }
}

export type FetchFn = (input: string, init: RequestInit) => Promise<Response>;

const DEFAULT_TIMEOUT_MS = 15_000;

async function readJson(res: Response): Promise<unknown> {
  try {
    return (await res.json()) as unknown;
  } catch {
    return null;
  }
}

/** One JSON request, with a timeout; network failures and timeouts become `ApiError(…, 0)`. */
export async function requestJson(
  fetchFn: FetchFn,
  method: 'GET' | 'POST' | 'PATCH' | 'DELETE',
  url: string,
  opts: { readonly body?: unknown; readonly change?: boolean; readonly timeoutMs?: number; readonly headers?: Readonly<Record<string, string>> } = {},
): Promise<{ readonly status: number; readonly body: unknown }> {
  const headers: Record<string, string> = { Accept: 'application/json' };
  if (opts.headers !== undefined) Object.assign(headers, opts.headers);
  if (opts.change === true) headers['X-Andaime-Request'] = '1';
  const init: RequestInit = { method, headers, credentials: 'same-origin', cache: 'no-store' };
  if (opts.body !== undefined) {
    headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(opts.body);
  }
  const ctrl = new AbortController();
  init.signal = ctrl.signal;
  const timer = setTimeout(() => {
    ctrl.abort();
  }, opts.timeoutMs ?? DEFAULT_TIMEOUT_MS);
  try {
    const res = await fetchFn(url, init);
    return { status: res.status, body: await readJson(res) };
  } catch {
    throw new ApiError(
      ctrl.signal.aborted ? 'The controller did not answer in time.' : 'Could not reach the controller.',
      0,
    );
  } finally {
    clearTimeout(timer);
  }
}

export function failure(status: number, body: unknown): ApiError {
  const msg = isErrorBody(body) ? body.error : `The controller answered ${status}.`;
  return new ApiError(msg, status);
}
