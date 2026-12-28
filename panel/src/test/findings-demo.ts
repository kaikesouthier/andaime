// What the controller answers for `GET /api/findings?demo=1`, made from `demo/findings.jsonl` for the
// preview and the tests. The controller has the real rules (`run/results/findings.rs`); the sample
// needs only those for lines that are right.

type Line = Readonly<Record<string, unknown>> & {
  readonly at: string;
  readonly seen?: { readonly count: number; readonly query: string };
};

function counted(lines: readonly Line[], key: string): readonly { readonly name: string; readonly count: number }[] {
  const by = new Map<string, number>();
  for (const l of lines) {
    const name = l[key];
    if (typeof name === 'string') by.set(name, (by.get(name) ?? 0) + 1);
  }
  return Array.from(by, ([name, count]) => ({ name, count })).sort((a, b) => b.count - a.count || a.name.localeCompare(b.name));
}

/** A page of the sample's findings, as `params` ask for it. `news`: how many of the newest are marked. */
export function demoFindings(text: string, params: URLSearchParams, news = 0): unknown {
  const all = text
    .split('\n')
    .filter((l) => l !== '')
    .map((l, i) => ({ how: [], links: [], ...(JSON.parse(l) as Line), file: 'docs/findings/checks.jsonl', line: i + 1 }))
    .sort((a, b) => Date.parse(b.at) - Date.parse(a.at) || b.line - a.line);
  const is = (l: Line, key: string): boolean => (params.get(key) ?? '') === '' || l[key] === params.get(key);
  const words = (params.get('q') ?? '').toLowerCase().split(/\s+/);
  const matching = all.filter(
    (l) =>
      is(l, 'state') &&
      is(l, 'group') &&
      is(l, 'result') &&
      (params.get('question') ?? l.seen?.query) === l.seen?.query &&
      words.every((w) => JSON.stringify(l).toLowerCase().includes(w)),
  );
  if (params.get('sort') === 'seen') matching.sort((a, b) => (b.seen?.count ?? -1) - (a.seen?.count ?? -1));
  const offset = Number(params.get('offset') ?? 0);
  const marked = new Set(all.slice(0, news));
  const states = { found: 0, confirmed: 0, disputed: 0, withdrawn: 0, ...Object.fromEntries(counted(all, 'state').map((c) => [c.name, c.count])) };
  return {
    commit: 'demo',
    total: all.length,
    states,
    groups: counted(all, 'group'),
    results: counted(all, 'result'),
    ...(news > 0 ? { news } : {}),
    matching: matching.length,
    offset,
    list: matching.slice(offset, offset + Number(params.get('limit') ?? 50)).map((l) => ({
      ...l,
      ...(marked.has(l) ? { news: 'new' } : {}),
      ...(l.seen ? { asked: all.filter((o) => o.seen?.query === l.seen?.query).length } : {}),
    })),
    faults: 0,
    told: [],
  };
}
