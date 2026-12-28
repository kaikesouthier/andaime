import { describe, expect, it } from 'vitest';
import { h } from './dom.ts';
import { markdown, plain, titled } from './markdown.ts';

function draw(text: string, file: (path: string) => HTMLElement | null = () => null): HTMLElement {
  const el = document.createElement('div');
  el.append(markdown(text, { down: 1, file }));
  return el;
}
const html = (text: string): string => draw(text).innerHTML;

describe('markdown', () => {
  it('draws headings one level down, and paragraphs from their lines', () => {
    expect(html('# Backend\n\nWork is done\nwhen it runs.\n## Before\nLook.')).toBe('<h2>Backend</h2><p>Work is done when it runs.</p><h3>Before</h3><p>Look.</p>');
    expect(html('###### Deep')).toBe('<h6>Deep</h6>');
  });

  it('draws lists, with further lines, lists and code in an item', () => {
    expect(html('- one\n  goes on\n- two\n  1. first\n  2. second\n\n- three')).toBe(
      '<ul><li>one goes on</li><li>two<ol><li>first</li><li>second</li></ol></li><li>three</li></ul>',
    );
    expect(html('3. c\n4. d')).toBe('<ol start="3"><li>c</li><li>d</li></ol>');
    expect(html('1. run\n\n   ```sh\n   npm test\n     --all\n   ```\n2. look')).toBe(
      '<ol><li>run<pre class="mono"><code>npm test\n  --all</code></pre></li><li>look</li></ol>',
    );
    expect(html('Text\n- a\n- b\n\nAfter')).toBe('<p>Text</p><ul><li>a</li><li>b</li></ul><p>After</p>');
    expect(html('- a\nlazy\n# Next')).toBe('<ul><li>a lazy</li></ul><h2>Next</h2>');
  });

  it('draws code as it is written, also when its end is missing', () => {
    expect(html('```sql\nSELECT **1**;\n\n# no heading\n```\nx')).toBe('<pre class="mono"><code>SELECT **1**;\n\n# no heading</code></pre><p>x</p>');
    expect(html('```\nopen')).toBe('<pre class="mono"><code>open</code></pre>');
  });

  it('draws tables with the names of their columns, quotes and rules', () => {
    const t = draw('| Change | Who `waits` |\n| --- | :-: |\n| a \\| b | nobody |\n| only |');
    expect(Array.from(t.querySelectorAll('th'), (x) => x.textContent)).toEqual(['Change', 'Who waits']);
    expect(Array.from(t.querySelectorAll('td'), (x) => x.textContent)).toEqual(['a | b', 'nobody', 'only', '']);
    expect(t.querySelectorAll('td')[1]?.getAttribute('data-k')).toBe('Who waits');
    expect(html('| no table')).toBe('<p>| no table</p>');
    expect(html('> Say it.\n> - so\n\n---')).toBe('<blockquote><p>Say it.</p><ul><li>so</li></ul></blockquote><hr>');
  });

  it('marks up within a line, and leaves names and sums alone', () => {
    expect(html('**Run** it *now*, _then_ `a*b*c`.')).toBe('<p><strong>Run</strong> it <em>now</em>, <em>then</em> <code class="mono">a*b*c</code>.</p>');
    expect(html('snake_case_name and 2 * 3 * 4 and \\*this\\*')).toBe('<p>snake_case_name and 2 * 3 * 4 and *this*</p>');
    expect(html('**say `x` twice**')).toBe('<p><strong>say <code class="mono">x</code> twice</strong></p>');
    expect(html('``a ` b``')).toBe('<p><code class="mono">a ` b</code></p>');
  });

  it('never makes an element, an address or a picture out of the text', () => {
    const el = draw(
      '<img src=x onerror=alert(1)> <script>alert(1)</script>\n\n[go](javascript:alert(1)) [mail](mailto:a@b.c) [plain](http://a.b) [near](../x)\n\n![p](https://a.b/p.png)\n\n`<b>`',
    );
    expect(el.querySelectorAll('img, script, b')).toHaveLength(0);
    expect(Array.from(el.querySelectorAll('a'), (a) => a.getAttribute('href'))).toEqual(['https://a.b/p.png']);
    expect(el.textContent).toContain('<img src=x onerror=alert(1)> <script>alert(1)</script>');
    const a = draw('[docs](https://a.b/c_(d))').querySelector('a');
    expect([a?.getAttribute('href'), a?.getAttribute('rel'), a?.textContent]).toEqual(['https://a.b/c_(d)', 'noopener noreferrer', 'docs']);
  });

  it('asks for what stands for a file', () => {
    const file = (path: string): HTMLElement | null => (path === 'references/locks.md' ? h('button', null, 'Locks') : null);
    expect(draw('- `references/locks.md`: who waits', file).innerHTML).toBe('<ul><li><button>Locks</button>: who waits</li></ul>');
    expect(draw('[see](references/locks.md) or `src/a.ts`', file).innerHTML).toBe('<p><button>Locks</button> or <code class="mono">src/a.ts</code></p>');
  });

  it('ends for a text made to be slow or deep', () => {
    const start = performance.now();
    draw('>'.repeat(5000));
    draw(Array.from({ length: 400 }, (_, i) => `${' '.repeat(i)}- x`).join('\n'));
    draw('*a **b '.repeat(2000));
    draw('['.repeat(8000));
    draw('`'.repeat(8000));
    expect(performance.now() - start).toBeLessThan(3000);
  });

  it('takes the title off a text, and the marks off a line', () => {
    expect(titled('# Databases\n\nText')).toEqual({ title: 'Databases', rest: 'Text' });
    expect(titled('Text\n# Later')).toEqual({ title: null, rest: 'Text\n# Later' });
    expect(titled('## Not one')).toEqual({ title: null, rest: '## Not one' });
    expect(plain('Who **waits** for [it](https://a.b) `now`')).toBe('Who waits for it now');
  });
});
