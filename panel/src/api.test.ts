import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError, UnauthorizedError, createApi, login } from './api.ts';
import type { FetchFn } from './api.ts';
import { ProtocolError } from './schema.ts';
import { AGENTS, FLEET, PROVIDERS, TASKS, agentDetail, taskDetail } from './test/demo.ts';
import { DEMO } from './test/fixtures.ts';

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
}

function fakeFetch(...responses: (Response | Error)[]) {
  return vi.fn<FetchFn>(() => {
    const r = responses.shift() ?? new Error('no more responses');
    return r instanceof Error ? Promise.reject(r) : Promise.resolve(r);
  });
}

describe('API client', () => {
  it('loads the overview, in demo mode from the demo endpoint', async () => {
    const fetch = fakeFetch(json(200, DEMO));
    const api = createApi({ fetch, demo: true, onUnauthorized: vi.fn() });
    await expect(api.overview()).resolves.toEqual(DEMO);
    const [url, init] = fetch.mock.calls[0] ?? [];
    expect(url).toBe('/api/overview?demo=1');
    expect(init).toMatchObject({ method: 'GET', credentials: 'same-origin' });
  });

  it('hands over to onUnauthorized on 401 and rejects with UnauthorizedError', async () => {
    const onUnauthorized = vi.fn();
    const api = createApi({ fetch: fakeFetch(json(401, { error: 'sign in first' })), demo: false, onUnauthorized });
    const err = await api.overview().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(UnauthorizedError);
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
  });

  it('also treats a 401 on a change as signed out', async () => {
    const onUnauthorized = vi.fn();
    const api = createApi({ fetch: fakeFetch(json(401, {})), demo: false, onUnauthorized });
    await expect(api.pause(true)).rejects.toBeInstanceOf(UnauthorizedError);
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
  });

  it('sends changes with the request header and a JSON body', async () => {
    const fetch = fakeFetch(json(200, { ok: true, paused: true }));
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    await api.pause(true);
    const [url, init] = fetch.mock.calls[0] ?? [];
    expect(url).toBe('/api/run/pause');
    expect(init?.method).toBe('POST');
    expect(init?.body).toBe('{"paused":true}');
    expect(init?.headers).toMatchObject({ 'X-Andaime-Request': '1', 'Content-Type': 'application/json' });
  });

  it('turns error bodies, other statuses and network failures into ApiError', async () => {
    const onUnauthorized = vi.fn();
    const api = createApi({
      fetch: fakeFetch(json(500, { error: 'database is locked' }), new Response('<html>', { status: 502 }), new TypeError('Failed to fetch')),
      demo: false,
      onUnauthorized,
    });
    await expect(api.pause(true)).rejects.toMatchObject({ message: 'database is locked', status: 500 });
    await expect(api.logout()).rejects.toMatchObject({ message: 'The controller answered 502.', status: 502 });
    const net = await api.overview().catch((e: unknown) => e);
    expect(net).toBeInstanceOf(ApiError);
    expect(net).toMatchObject({ message: 'Could not reach the controller.', status: 0 });
    expect(onUnauthorized).not.toHaveBeenCalled();
  });

  it('passes on a snapshot error and rejects a malformed overview', async () => {
    const api = createApi({
      fetch: fakeFetch(json(200, { error: 'no current run' }), json(200, { ...DEMO, clusters: 'nine' })),
      demo: false,
      onUnauthorized: vi.fn(),
    });
    await expect(api.overview()).resolves.toEqual({ error: 'no current run' });
    await expect(api.overview()).rejects.toBeInstanceOf(ProtocolError);
  });

  describe('timeouts', () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });
    afterEach(() => {
      vi.useRealTimers();
    });

    it('gives up on a controller that does not answer', async () => {
      const hang: FetchFn = (_url, init) =>
        new Promise((_resolve, reject) => {
          init.signal?.addEventListener('abort', () => {
            reject(new DOMException('aborted', 'AbortError'));
          });
        });
      const api = createApi({ fetch: hang, demo: false, onUnauthorized: vi.fn(), timeoutMs: 5000 });
      const result = api.overview().catch((e: unknown) => e);
      await vi.advanceTimersByTimeAsync(5000);
      expect(await result).toMatchObject({ message: 'The controller did not answer in time.', status: 0 });
    });
  });
});

describe('login', () => {
  it('posts the token and succeeds on 200', async () => {
    const fetch = fakeFetch(json(200, { ok: true }));
    await expect(login(fetch, 'abc')).resolves.toEqual({ ok: true });
    const [url, init] = fetch.mock.calls[0] ?? [];
    expect(url).toBe('/api/login');
    expect(init?.body).toBe('{"token":"abc"}');
  });

  it('reports the controller’s message on 401, and network failures', async () => {
    await expect(login(fakeFetch(json(401, { error: 'That is not the owner token.' })), 'x')).resolves.toEqual({
      ok: false,
      error: 'That is not the owner token.',
    });
    await expect(login(fakeFetch(new TypeError('offline')), 'x')).resolves.toEqual({
      ok: false,
      error: 'Could not reach the controller.',
    });
  });
});

describe('API client for the Agents and Tasks pages', () => {
  it('reads the lists and details, from the demo endpoints in demo mode', async () => {
    const fetch = fakeFetch(json(200, AGENTS), json(200, agentDetail('builder-17')), json(200, TASKS), json(200, taskDetail('T-188')));
    const api = createApi({ fetch, demo: true, onUnauthorized: vi.fn() });
    expect(await api.agents()).toEqual(AGENTS);
    expect((await api.agent('builder-17')).id).toBe('builder-17');
    expect(await api.tasks()).toEqual(TASKS);
    expect((await api.task('T-188')).id).toBe('T-188');
    expect(fetch.mock.calls.map(([url, init]) => `${init.method ?? ''} ${url}`)).toEqual([
      'GET /api/agents?demo=1',
      'GET /api/agents/builder-17?demo=1',
      'GET /api/tasks?demo=1',
      'GET /api/tasks/T-188?demo=1',
    ]);
  });

  it('refuses a detail that does not match the contract', async () => {
    const api = createApi({ fetch: fakeFetch(json(200, { id: 'x' })), demo: false, onUnauthorized: vi.fn() });
    await expect(api.agent('x')).rejects.toThrow(ProtocolError);
  });

  it('sends every change to its endpoint, with the request header and the id escaped', async () => {
    const fetch = vi.fn<FetchFn>((url) =>
      Promise.resolve(json(200, url === '/api/agents' ? { id: 'builder-99' } : url === '/api/tasks' ? { id: 'T-400' } : { ok: true })),
    );
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    await api.agentAction('a/b', 'pause');
    await api.agentAction('builder-17', 'restart');
    await api.messageAgent('builder-17', 'check the VAT rules');
    expect(await api.newAgent('store')).toBe('builder-99');
    await api.pauseCluster('store', true);
    expect(
      await api.addTask({ title: 'T', description: '', cluster: 'store', done_test: 'x.spec.ts', files: ['a/**'], deps: ['T-1'] }),
    ).toBe('T-400');
    await api.setPriority('T-188', 'path');
    await api.reassign('T-188', '');
    await api.split('T-188', 'by country');
    const sent = fetch.mock.calls.map(([url, init]) => `${init.method ?? ''} ${url} ${typeof init.body === 'string' ? init.body : ''}`);
    expect(sent).toEqual([
      'POST /api/agents/a%2Fb/pause ',
      'POST /api/agents/builder-17/restart ',
      'POST /api/agents/builder-17/message {"text":"check the VAT rules"}',
      'POST /api/agents {"cluster":"store"}',
      'POST /api/clusters/store/pause {"paused":true}',
      'POST /api/tasks {"title":"T","description":"","cluster":"store","done_test":"x.spec.ts","files":["a/**"],"deps":["T-1"]}',
      'POST /api/tasks/T-188/priority {"priority":"path"}',
      'POST /api/tasks/T-188/reassign {"agent":""}',
      'POST /api/tasks/T-188/split {"instructions":"by country"}',
    ]);
    for (const [, init] of fetch.mock.calls) expect(init.headers).toMatchObject({ 'X-Andaime-Request': '1' });
  });

  it('fails a creation whose answer names nothing', async () => {
    const api = createApi({ fetch: fakeFetch(json(200, { ok: true })), demo: false, onUnauthorized: vi.fn() });
    await expect(api.newAgent('store')).rejects.toThrow(ApiError);
  });
});

describe('API client for the Fleet and Providers pages', () => {
  it('reads the workers and tokens together, and the providers, from the demo endpoints in demo mode', async () => {
    const fetch = vi.fn<FetchFn>((url) =>
      Promise.resolve(
        json(
          200,
          url.startsWith('/api/workers') ? FLEET.workers : url.startsWith('/api/tokens') ? FLEET.tokens : url.startsWith('/api/updates') ? FLEET.updates : PROVIDERS,
        ),
      ),
    );
    const api = createApi({ fetch, demo: true, onUnauthorized: vi.fn() });
    expect(await api.fleet()).toEqual(FLEET);
    expect(await api.providers()).toEqual(PROVIDERS);
    expect(fetch.mock.calls.map(([url, init]) => `${init.method ?? ''} ${url}`)).toEqual([
      'GET /api/workers?demo=1',
      'GET /api/tokens?demo=1',
      'GET /api/updates?demo=1',
      'GET /api/providers?demo=1',
    ]);
  });

  it('fails the fleet when any part of it does not load', async () => {
    const api = createApi({ fetch: fakeFetch(json(200, FLEET.workers), json(500, { error: 'database is locked' }), json(200, FLEET.updates)), demo: false, onUnauthorized: vi.fn() });
    await expect(api.fleet()).rejects.toThrow('database is locked');
    const bad = createApi({ fetch: fakeFetch(json(200, { enrolled: [] }), json(200, FLEET.tokens), json(200, FLEET.updates)), demo: false, onUnauthorized: vi.fn() });
    await expect(bad.fleet()).rejects.toThrow(ProtocolError);
  });

  it('drains, ends a drain and revokes, with the id escaped', async () => {
    const fetch = vi.fn<FetchFn>(() => Promise.resolve(json(200, { ok: true, connected: true })));
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    await api.drainWorker('w-02', true);
    await api.drainWorker('w/3', false);
    await api.revokeWorker('w-04');
    await api.updateWorkers('w-02');
    await api.updateWorkers(null);
    await api.stopUpdate();
    const sent = fetch.mock.calls.map(([url, init]) => `${init.method ?? ''} ${url} ${typeof init.body === 'string' ? init.body : ''}`);
    expect(sent).toEqual([
      'POST /api/workers/w-02/drain {"on":true}',
      'POST /api/workers/w%2F3/drain {"on":false}',
      'POST /api/workers/w-04/revoke ',
      'POST /api/updates {"worker":"w-02"}',
      'POST /api/updates {}',
      'POST /api/updates/stop ',
    ]);
    for (const [, init] of fetch.mock.calls) expect(init.headers).toMatchObject({ 'X-Andaime-Request': '1' });
  });

  it('has a worker check its workspace, and gives what is wrong with it', async () => {
    const fetch = fakeFetch(
      json(200, { ok: true, report: { workspace: true, ok: false, problem_count: 1, problems: ['agents/builder-17/T-188: no usable git directory'], free_disk_mb: 1000 } }),
      json(200, { ok: true, report: {} }),
    );
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    expect(await api.checkWorker('w/3')).toEqual(['agents/builder-17/T-188: no usable git directory']);
    expect(fetch.mock.calls[0]?.[0]).toBe('/api/workers/w%2F3/doctor');
    expect(fetch.mock.calls[0]?.[1].method).toBe('POST');
    await expect(api.checkWorker('w-02')).rejects.toThrow(ProtocolError);
  });

  it('reads and saves the brief of a project, and a project without one has an empty one', async () => {
    const fetch = fakeFetch(
      json(200, { text: 'A shop for tea.\n', version: 2, outside: false, show_first: false, looking: null }),
      json(404, { error: 'this project has no brief' }),
      json(500, { error: 'the store failed' }),
      json(200, { ok: true, version: 3, outside: false }),
    );
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    expect(await api.brief('tea')).toBe('A shop for tea.\n');
    expect(await api.brief('new')).toBe('');
    await expect(api.brief('tea')).rejects.toThrow('the store failed');
    await api.saveBrief('tea', 'A shop for tea and cups.');
    expect(fetch.mock.calls.map(([url]) => url)).toEqual(['/api/projects/tea/brief', '/api/projects/new/brief', '/api/projects/tea/brief', '/api/projects/tea/brief']);
    expect(fetch.mock.calls[3]?.[1]).toMatchObject({ method: 'POST', body: '{"text":"A shop for tea and cups."}' });
  });

  it('reads and changes a project’s team, and tells when it counts', async () => {
    const team = { clusters: { build: 6, plan: 1 }, max_agents: 8, network: null, sites: [] };
    const fetch = fakeFetch(
      json(200, { id: 'tea', team: { ...team, agents: 7, weight: 1 } }),
      json(200, { id: 'tea', team: null }),
      json(200, { id: 'tea', takes_effect: 'now' }),
      json(200, { id: 'tea', takes_effect: 'at_the_next_start' }),
      json(400, { error: 'at least one agent has to build' }),
    );
    const api = createApi({ fetch, demo: false, onUnauthorized: vi.fn() });
    expect(await api.team('tea')).toMatchObject(team);
    await expect(api.team('tea')).rejects.toThrow(ProtocolError);
    expect(await api.saveTeam('tea', { max_agents: 9 })).toBe('now');
    expect(await api.saveTeam('tea', { sites: ['pypi.org'] })).toBe('at_the_next_start');
    await expect(api.saveTeam('tea', { team: { build: 0 } })).rejects.toThrow('has to build');
    expect(fetch.mock.calls[2]?.[1]).toMatchObject({ method: 'PATCH', body: '{"max_agents":9}' });
  });
});
