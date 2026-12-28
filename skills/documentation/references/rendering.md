# Diagrams, reStructuredText, and where the page is shown

A page is right when it looks right in the place where people read it. Find out which place that is: the repository site,
a package index, a site built from `docs/`. Then look at it there or in its build.

## Mermaid

Drawn from a code block with the word `mermaid` by GitHub, GitLab and some site generators, there often only after a
setting. Elsewhere the reader sees the source, so the text beside it must carry the point alone.

Choose by the question: who talks to whom in which order: `sequenceDiagram`. Which states and what moves between them:
`stateDiagram-v2`. Which tables belong together: `erDiagram`. What depends on what, or a decision: `flowchart`.

These break the drawing (tried with versions 11 and 13):

```
A[call(x)]  A[/servers/{id}]  A[/etc/app]     brackets, braces or a slash in front: write A["call(x)"]
A -->|GET (json)| B                           the same on an arrow: write A -->|"GET (json)"| B
start --> end                                 "end" is a word of the language: write start --> done["end"]
A---oB  A---xB                                draws a circle or a cross at B: leave a space, A --- oB
A->>B: one; two                               a semicolon ends the line: write #59; or a comma
USER ||--o{ ORDER : has many                  two words on a relation: write : "has many"
```

So put every label in double quotes from the start. For people who cannot see the picture add below the first line:

```
    accTitle: Order of a payment
    accDescr: The shop asks the provider, the provider answers later by webhook.
```

Look at it before you hand in. Save this as `/tmp/show/index.html`, copy the page there, and serve the folder
(`python3 -m http.server 8099 --bind 127.0.0.1 -d /tmp/show`). Open `http://127.0.0.1:8099/?file=README.md`, take a
picture, stop the server. It needs access to the web for the library.

```html
<!doctype html><meta charset="utf-8"><body><script type="module">
import mermaid from "https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs";
mermaid.initialize({ startOnLoad: false });
const text = await (await fetch(new URLSearchParams(location.search).get("file"))).text();
let n = 0;
for (const [, code] of text.matchAll(/^ *```mermaid\r?\n([\s\S]*?)^ *```/gm)) {
  const box = document.body.appendChild(document.createElement("div"));
  try { box.innerHTML = `<h2>${++n}: good</h2>` + (await mermaid.render("d" + n, code)).svg; }
  catch (e) { box.innerText = `${n}: ${e.message}`; }
}
document.title = n + " diagrams";
</script>
```

In the picture: can each label be read at normal width? Do lines cross more than twice? Then draw less, or two pictures.
Compare each name with the code, and each arrow with a call that exists.

## A picture file

Keep its source beside it, or nobody can change it. The alternative text says what the reader should take from it, not
"diagram". A screenshot ages with every change of the screen: take one only when words do not do it, and never of text
that could be copied.

## Where it is shown

- **GitHub.** With several READMEs it shows the one in `.github`, then the root, then `docs`. Paths in links are relative
  to the file; `/docs/x.md` starts at the root of the repository. The text of a link must not break over two lines.
  Notes such as `> [!WARNING]` stand alone, not inside a list. Other places may show them as plain quotes.
- **PyPI.** Relative pictures do not load; use the full https address of the raw file. A README in reStructuredText with an
  error or with Sphinx roles (`:ref:`) is shown as raw text. Check: build, then `twine check dist/*`.
- **npm.** The page shows the README of the last published version. A correction appears with the next one.
- **Docusaurus 3.** `.md` files are read as MDX: a bare `<5`, `Array<T>`, `{id}` or `<https://…>` in the text breaks the
  build. Put code in backticks, or write `\<` and `\{`. Comments are `{/* … */}`. The build stops at dead links, but only
  warns about dead anchors.
- **MkDocs.** Lists inside lists need four spaces, not two, or they fall flat. `mkdocs build --strict` stops at dead links;
  dead anchors are only a note until `validation: {links: {anchors: warn}}` is set (from 1.6 on). A page missing in `nav`
  is only a note too.
- **Sphinx.** `sphinx-build -W -n docs /tmp/out` turns warnings into errors and reports references without a target.
  `-b linkcheck` tries the web links.

## reStructuredText is not Markdown

- Code in the text has two backticks: ``` ``name`` ```. One backtick makes a title in italics and gives no error.
- A link is `` `text <https://example.org>`__ ``, with a space before `<`. `[text](address)` stays as it is written.
- The line under a heading is at least as long as the heading. Take the sign for each level from a neighbour file.
- A block of code: a paragraph that ends with `::`, an empty line, then the indented code. Or `.. code-block:: sh`.
- An empty line before and after a list, also before a list inside a list.

Sources (read 2026): docs.github.com (about READMEs; basic writing and formatting syntax), mermaid.js.org/syntax,
packaging.python.org/en/latest/guides/making-a-pypi-friendly-readme, docs.npmjs.com/about-package-readme-files,
docusaurus.io/docs/migration/v3, mkdocs.org/user-guide/configuration, python-markdown.github.io,
sphinx-doc.org/en/master (man/sphinx-build, usage/restructuredtext/basics)
