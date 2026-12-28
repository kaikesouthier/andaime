import { afterEach, describe, expect, it, vi } from 'vitest';
import { forgetKept, keep, takeKept } from './kept.ts';

describe('what a hidden tab keeps', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    sessionStorage.clear();
  });

  it('is there once, for the page it was shown on', () => {
    keep(sessionStorage, '/tasks', [{ type: 'overview', data: 1 }, { type: 'tasks', data: 2 }]);
    expect(takeKept(sessionStorage, '/tasks')).toEqual(['{"type":"overview","data":1}', '{"type":"tasks","data":2}']);
    expect(takeKept(sessionStorage, '/tasks')).toEqual([]);
    keep(sessionStorage, '/tasks', [{ type: 'overview' }]);
    expect(takeKept(sessionStorage, '/agents')).toEqual([]);
    expect(sessionStorage).toHaveLength(0);
  });

  it('is nothing when it was forgotten, cannot be read or did not fit', () => {
    keep(sessionStorage, '/', [{ type: 'overview' }]);
    forgetKept(sessionStorage);
    expect(takeKept(sessionStorage, '/')).toEqual([]);
    for (const bad of ['{', 'null', '[]', '{"url":"/"}', '{"url":"/","messages":"x"}']) {
      keep(sessionStorage, '/', []);
      sessionStorage.setItem(sessionStorage.key(0) ?? '', bad);
      expect(takeKept(sessionStorage, '/')).toEqual([]);
    }
    keep(sessionStorage, '/', [{ type: 'overview' }]);
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new DOMException('full', 'QuotaExceededError');
    });
    keep(sessionStorage, '/', [{ type: 'tasks' }]);
    expect(takeKept(sessionStorage, '/')).toEqual([]);
    expect(takeKept(null, '/')).toEqual([]);
  });
});
