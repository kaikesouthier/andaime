# Caches

## Do you need one?

First repair the slow thing: query, index, size. Then a cache is worth it when the same answer is read many times between two changes. Count it: requests for the same key per minute against changes per minute. If most keys are asked for once, a cache only costs memory.

## Five questions, answered in the code

A pure function (same input, same output for ever) needs only question 4.

1. **Key: what does the answer depend on?** Account or tenant, rights, language, currency, time zone, page and filters, version of the format. What is missing in the key shows one person the data of another.
   See it: ask for the same address with account A, then B, then without signing in, then in a second language. Each gets its own answer.
2. **End: how long may it be old?** Take it from the task. If nobody said it, choose a short time and write it into the report. Every entry has an end, also when changes delete it.
3. **Change: who removes the entry?** Every way that writes: form, API, import, job, admin page. Remove it after the transaction is committed, not before, or another request puts the old value back.
   See it: change the value in each of these ways and read it at once.
4. **Size:** an upper number of entries, or a memory limit with a rule for what goes first.
5. **Not there, or down:** what happens when the cache is empty or cannot be reached? The program works, only slower. An answer from a failure is never stored.

## Where they lie

- **All at once.** A popular entry ends and 200 requests compute it together. Let one compute and the others wait for it. Spread the ends by some percent, so that entries made together do not end together.
  See it: empty the cache, send 50 requests at the same moment, count the computations: 1 (per process, if each has its own cache).
- **Failures kept.** In JavaScript a stored promise that failed stays failed: remove it in its `catch`. "Not found" gets a much shorter end than a found value, or a new record stays invisible.
- **The same object handed out.** A cache in the process returns the object itself. One caller sorts or changes it and all others get the changed one. Return a copy or something that cannot be changed.
- **Several processes.** Each has its own memory. After a change one shows the new value and the other the old, turn by turn. Use a shared cache or a short end.
- **After a release.** Old entries have the old form. Put a version number into the key.
- **While testing.** A second run is fast because of the first. Measure once with an empty and once with a full cache, and report both and the share of hits.
- **Python:** `functools.cache` never throws anything out; `lru_cache` keeps 128 entries unless told otherwise. Neither stops two threads from computing the same value at once. On a method both keep `self` alive. On an `async def` they store the coroutine, and the second call fails with "cannot reuse already awaited coroutine". `cache_info()` shows hits and misses.

Read fresh, never from a cache, when it decides something: rights, a signed-out session, balances, the last piece in stock, a price at the moment of paying.

## Headers for HTTP

| Answer | `Cache-Control` |
|---|---|
| file with a hash of its content in the name | `public, max-age=31536000, immutable` |
| HTML that is the same for all | `no-cache` (may be stored, is checked each time; needs an `ETag` or `Last-Modified` to save anything) |
| page or data of one person | `private, no-cache` |
| secrets, data that must not lie on the disk | `no-store` |
| public data that may be a little old | `public, max-age=60, stale-while-revalidate=300` |

- `no-cache` does not mean "do not store". That is `no-store`.
- A year on a file whose name does not change with its content cannot be taken back: browsers keep the old one. Only names with a hash.
- Without the header, caches may guess a time, often a tenth of the age since `Last-Modified`. So set it on every answer.
- If the answer changes with a request header, name it: `Vary: Accept-Language`. A shared cache ignores cookies in its key unless told otherwise, so an answer that depends on a cookie is `private`. A `Set-Cookie` does not make it private by itself.
- `public` or `s-maxage` on an answer to a request with `Authorization` allows shared caches to hand it to others. Without these two and `must-revalidate` they must not.
- `s-maxage` is only for shared caches and wins there over `max-age`.
- A cache of the framework or of the server in front may sit before your code. Find out which one answered: `curl -sI <url>` twice and compare `Age`, `ETag` and the cache's own header, such as `X-Cache`.

Do not loosen a header that is there for safety (`no-store` on account pages) to win speed.

## A test for each cache

For a cache with a key and an end, one test each: second read does not compute; change is seen; two accounts do not mix; failure is not kept; 50 at once compute once. The last one starts them truly together, not one after the other.

Sources (read 2026): RFC 9111 (HTTP caching), RFC 5861 (stale-while-revalidate); developer.mozilla.org, HTTP caching guide; docs.python.org/3/library/functools.html.
