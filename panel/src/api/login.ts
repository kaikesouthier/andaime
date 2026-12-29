// Signing in: with the owner token, or with an account.

import { ApiError, failure, requestJson } from './request.ts';
import type { FetchFn } from './request.ts';

export type LoginResult = { readonly ok: true } | { readonly ok: false; readonly error: string };

/** Exchanges the owner token for a session cookie. */
export async function login(fetchFn: FetchFn, token: string): Promise<LoginResult> {
  return loginRequest(fetchFn, { token });
}

/** Signs in with a local account's username and password. */
export async function loginWithPassword(fetchFn: FetchFn, username: string, password: string): Promise<LoginResult> {
  return loginRequest(fetchFn, { username, password });
}

async function loginRequest(fetchFn: FetchFn, body: { readonly token?: string; readonly username?: string; readonly password?: string }): Promise<LoginResult> {
  let res: { readonly status: number; readonly body: unknown };
  try {
    res = await requestJson(fetchFn, 'POST', '/api/login', { body });
  } catch (e) {
    return { ok: false, error: e instanceof ApiError ? e.message : 'Sign-in failed.' };
  }
  if (res.status >= 200 && res.status < 300) return { ok: true };
  return { ok: false, error: failure(res.status, res.body).message };
}
