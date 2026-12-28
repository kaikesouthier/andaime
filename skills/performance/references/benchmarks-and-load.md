# Benchmarks and load tests

## Compare two versions

1. Both built for release, same machine, same data, nothing else running. Say so if you share the machine.
2. Take turns: old, new, old, new. All old runs first and then all new ones also measures a machine that got warm or busy. `hyperfine` does just that: run it a second time with the two swapped.
3. Ten runs of each or more. If the ranges of the two overlap for the most part, the answer is "no difference found". Do not repeat until it looks good.
4. Data like the real data: sizes, share of hits and misses, already sorted or not.
5. Use the result (print it, add it up), or the compiler removes the work and you measure an empty loop.
6. A cold and a warm start are two measurements. Name which one it is.

| For | Command |
|---|---|
| whole programs | `hyperfine --shell=none --warmup 3 './old input' './new input'` |
| Python | `python -m timeit -s '<setup>' '<statement>'`: the lowest value counts, not the average |
| Go | `for b.Loop() { ... }` (1.24 and later), ten times in turn `go test -run='^$' -bench=. >> new.txt`, then `benchstat old.txt new.txt`; `~` means no difference found |
| Node, Java, .NET | let it run some thousand times before the clock starts: the first runs are not compiled yet |

A piece that got ten times faster and is 1% of the request changes nothing for anybody. Measure the whole request too before you report a gain.

## How many users does it carry?

Send load only to a copy that you started yourself or that the task names for it. Never to a live site or to somebody else's service; put stand-ins with a realistic delay for services outside.

**Send at a fixed rate, do not wait for the answers.** Most simple tools and every "N workers in a loop" wait for an answer before they send again. When the server stops, they stop too, and the bad seconds are missing. Measured on one small server that stood still once for two seconds: a loop with one worker reported a p99 of 18 ms, a fixed rate of 40 a second a p99 of 1,981 ms. The second number is what visitors felt.

With k6:

```js
import http from 'k6/http';
export const options = {
  scenarios: { steady: { executor: 'constant-arrival-rate', rate: 40, timeUnit: '1s',
    duration: '3m', preAllocatedVUs: 200 } },
  thresholds: { http_req_failed: ['rate<0.01'], http_req_duration: ['p(95)<300'] },
};
export default () => { http.get('http://127.0.0.1:3000/orders'); };
```

`preAllocatedVUs` is at least the rate times the slowest answer in seconds. The run ends with an error code when a threshold is missed. `dropped_iterations` in the result means that it did not send at the full rate: from the first second on, give it more VUs and run again; later in the run, the server had become too slow, and that is your finding.

Without any tool, Node 18 or later:

```js
// node load.mjs <url> <per second> <seconds>
const [url, rate, secs] = [process.argv[2], +process.argv[3], +process.argv[4]];
const ms = [], codes = {}, jobs = [], start = performance.now();
let late = 0;
for (let i = 0; i < rate * secs; i++) {
  const due = start + (i * 1000) / rate;
  const wait = due - performance.now();
  if (wait > 0) await new Promise(r => setTimeout(r, wait));
  late = Math.max(late, performance.now() - due);
  jobs.push(fetch(url, { signal: AbortSignal.timeout(30_000) })
    .then(async r => { await r.arrayBuffer(); return r.status; })
    .catch(e => e.cause?.code ?? e.name)
    .then(code => { codes[code] = (codes[code] ?? 0) + 1; ms.push(performance.now() - due); }));
}
await Promise.all(jobs);
ms.sort((a, b) => a - b);
const p = q => Math.round(ms[Math.ceil(q * ms.length) - 1]);
console.log({ sent: jobs.length, codes, p50: p(.5), p95: p(.95), p99: p(.99), max: p(1),
  latestStart: Math.round(late) });
```

`latestStart` far above 100 ms means that the sender itself was too slow: lower the rate or use a real tool.

**Read it like this**

- Status codes first. A server that answers 429 or 500 is very fast. If a request limit stops the test, that is the answer for one client: write it down. To go on, use more test accounts, or a higher limit in the settings of the test copy alone; the default in the code stays.
- Never the average alone. p95 is the time that 95 of 100 answers stay under. For p99 send 1,000 requests at least; of 100 requests it is one single answer.
- Change the ids and accounts from request to request. One address again and again only tests the cache.
- Raise the rate in steps (10, 20, 40, 80 a second), a minute or more each. The last step that meets the target is the answer; the step after it shows what gives way: processor, connections, memory or a lock. Name that part.
- For memory and slow growth let one step run 15 minutes and compare the memory of the first and the last minute.
- Sender and server on one machine take processor time from each other. Good enough to compare before and after, not for a promise about real users. Say so.

## Influence on others

Is the question what a heavy job (backup, import, report) does to visitors? Run the load at a calm fixed rate, start the job in the middle, and compare the answer times before, during and after.

## A guard that stays

Put counts into the test suite: queries, calls, bytes, the size of the built script. For growth compare n with 10n and allow plenty (under 30 times for work that should grow evenly). Times in milliseconds belong into a separate run on a quiet machine that is compared with its own earlier values.

Sources (read 2026): grafana.com/docs/k6/latest: open and closed models, constant-arrival-rate, thresholds, dropped iterations; github.com/sharkdp/hyperfine; pkg.go.dev/testing; pkg.go.dev/golang.org/x/perf/cmd/benchstat; docs.python.org/3/library/timeit.html.
