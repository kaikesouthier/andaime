// A line diff of two texts, for the versions of a playbook. Playbooks are
// short and their changes small: the common start and end are set aside, and the rest is compared
// line by line through a longest common subsequence. Past a size where that table would be large,
// the middle is shown as removed, then added.

export type DiffOp = 'same' | 'add' | 'del';

export interface DiffLine {
  readonly op: DiffOp;
  readonly text: string;
}

/** A diff line, or a run of unchanged lines left out. */
export type DiffRow = DiffLine | { readonly op: 'skip'; readonly n: number };

/** Lines compared one against another at most: 2000 × 2000. */
const MAX_CELLS = 4_000_000;

function splitLines(text: string): string[] {
  if (text === '') return [];
  const lines = text.split(/\r?\n/);
  if (lines.at(-1) === '') lines.pop();
  return lines;
}

/** The lines of `b` against those of `a`: unchanged, added or removed, in order. */
export function diffLines(a: string, b: string): DiffLine[] {
  const x = splitLines(a);
  const y = splitLines(b);
  let start = 0;
  while (start < x.length && start < y.length && x[start] === y[start]) start++;
  let endX = x.length;
  let endY = y.length;
  while (endX > start && endY > start && x[endX - 1] === y[endY - 1]) {
    endX--;
    endY--;
  }
  const out: DiffLine[] = x.slice(0, start).map((text) => ({ op: 'same', text }));
  const n = endX - start;
  const m = endY - start;
  if (n * m > MAX_CELLS) {
    for (let i = start; i < endX; i++) out.push({ op: 'del', text: x[i] ?? '' });
    for (let j = start; j < endY; j++) out.push({ op: 'add', text: y[j] ?? '' });
  } else {
    // lcs[i * (m + 1) + j]: the longest common subsequence of x[start + i ..] and y[start + j ..].
    const w = m + 1;
    const lcs = new Uint32Array((n + 1) * w);
    for (let i = n - 1; i >= 0; i--) {
      for (let j = m - 1; j >= 0; j--) {
        lcs[i * w + j] =
          x[start + i] === y[start + j] ? (lcs[(i + 1) * w + j + 1] ?? 0) + 1 : Math.max(lcs[(i + 1) * w + j] ?? 0, lcs[i * w + j + 1] ?? 0);
      }
    }
    let i = 0;
    let j = 0;
    while (i < n || j < m) {
      const xi = x[start + i] ?? '';
      const yj = y[start + j] ?? '';
      if (i < n && j < m && xi === yj) {
        out.push({ op: 'same', text: xi });
        i++;
        j++;
      } else if (i < n && (j >= m || (lcs[(i + 1) * w + j] ?? 0) >= (lcs[i * w + j + 1] ?? 0))) {
        // A removal before an addition, so a changed line reads old, then new.
        out.push({ op: 'del', text: xi });
        i++;
      } else {
        out.push({ op: 'add', text: yj });
        j++;
      }
    }
  }
  for (let i = endX; i < x.length; i++) out.push({ op: 'same', text: x[i] ?? '' });
  return out;
}

/**
 * The lines to show: every change with up to `context` unchanged lines around it; longer runs of
 * unchanged lines become one `skip`.
 */
export function withContext(lines: readonly DiffLine[], context = 3): DiffRow[] {
  const keep = lines.map(() => false);
  lines.forEach((l, i) => {
    if (l.op === 'same') return;
    for (let k = Math.max(0, i - context); k <= Math.min(lines.length - 1, i + context); k++) keep[k] = true;
  });
  const out: DiffRow[] = [];
  let skipped = 0;
  lines.forEach((l, i) => {
    if (keep[i]) {
      if (skipped > 0) out.push({ op: 'skip', n: skipped });
      skipped = 0;
      out.push(l);
    } else {
      skipped++;
    }
  });
  if (skipped > 0) out.push({ op: 'skip', n: skipped });
  return out;
}

/** Lines added and removed. */
export function diffStats(lines: readonly DiffLine[]): { readonly added: number; readonly removed: number } {
  let added = 0;
  let removed = 0;
  for (const l of lines) {
    if (l.op === 'add') added++;
    else if (l.op === 'del') removed++;
  }
  return { added, removed };
}
