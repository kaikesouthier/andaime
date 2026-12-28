# What breaks callers, and how to change without it

Compare with the last released version, not with the last commit. If there is no release and no user yet, change freely
and skip this file.

## Is it a break?

| Change | Break? |
|---|---|
| Public name, path or module renamed, moved or removed | yes |
| New required parameter, other order of parameters | yes |
| New optional parameter | no, but see the traps below |
| Accepts more than before | no |
| Rejects what passed before, also by a new check | yes |
| Returns a new kind of value: null, one more enum value, one more type | yes |
| New field in a returned object | no, unless callers build that type themselves or compare it as a whole |
| New required field in an object the caller passes in | yes |
| New method in an interface or trait that callers implement | yes. Give it a default body, or make a second interface |
| Another error class or code for the same case | yes. A subclass of the old class with the old code is fine |
| Other words in an error message | no, if there is a class or code to test. Otherwise callers read the text: yes |
| Other default: time limit, order, encoding, rounding | yes, although the signature is the same |
| Function becomes async, or a callback comes at another time | yes |
| New major version of a dependency whose types are in your signatures | yes |
| Higher minimum runtime or compiler | follow the project's rule. Without one: never in a patch version, always in the changelog |
| A fix that changes results | no, if the documents promised the new result. Still name it in the changelog |

Traps:

- JavaScript: `list.map(parse)` passes the index as second argument. A new optional second parameter of `parse` receives it.
- Python, C#: every parameter name is public, because callers may write `f(path=...)`. Renaming one is a break. In Python put
  `/` after those you want to keep free, `*` before the optional ones.
- Python and other languages with inheritance: a subclass that overrides your method does not know the new parameter. If
  your code passes it, the subclass fails.
- Go: `f(a)` to `f(a, opts ...Option)` keeps calls working, but the type of the function is another one. Code that stores
  it in a variable or an interface breaks.
- Rust: a new field in a struct whose fields are all public, a new variant in an enum without `#[non_exhaustive]`, and
  adding `#[non_exhaustive]` later are all breaks.
- Java, .NET, C, C++: a program may meet the new version without being built again. Then a changed return type or a new
  parameter breaks it, even an optional one in C#, and in C a new field in a struct that callers create. Add an overload
  or a new function.
- Files or messages your library writes: for a time an old and a new version read each other's. Test both directions.

## Find what changed

`git worktree add ../last v1.2.3` gives you the last release beside your tree, `git worktree remove --force ../last` takes
it away afterwards. No tag here? The registry has it: `npm pack NAME@1.2.3`, `pip download --no-deps NAME==1.2.3`.

1. **The list of names, old against new:**

| Language | How |
|---|---|
| TypeScript | `diff -r` of the `.d.ts` files in the released archive and in yours. Or in both trees, after `npm ci`: `npx tsc -p . --noEmit false --declaration --emitDeclarationOnly --declarationDir <folder>`. A folder without files is no result: delete `*.tsbuildinfo` and run it again |
| Python | `griffe check NAME -s src -a v1.2.3`, or the script below in both trees and `diff` |
| Rust | `cargo semver-checks --baseline-rev v1.2.3`. In 2026 it does not see a changed parameter or field type: read those in the diff |
| Go | `gorelease -base=v1.2.3` (below v1 it lists breaks but ends with 0), or `go doc -all <package>` for each package in both trees and `diff` |
| Java | `japicmp` with `-o old.jar -n new.jar -b` |
| .NET | `EnablePackageValidation` and `PackageValidationBaselineVersion` in the project file, then `dotnet pack` |

```python
# PYTHONPATH=src python surface.py NAME
import importlib, inspect, sys
def show(name, o):
    try: print(name, inspect.signature(o))
    except (TypeError, ValueError): print(name, type(o).__name__)
m = importlib.import_module(sys.argv[1])
for n in sorted(getattr(m, "__all__", [n for n in dir(m) if n[0] != "_"])):
    o = getattr(m, n)
    show(n, o)
    if inspect.isclass(o):
        for k in dir(o):
            if k[0] != "_": show(f"{n}.{k}", getattr(o, k))
```

2. **The old tests against the new code.** In a throwaway copy of your tree: `git checkout v1.2.3 -- tests`, then run them.
   A failing test that uses only public names is a break, whatever the new tests say. This finds changed behaviour, which
   the lists do not.
3. **By eye,** because no tool shows it: defaults, order, which case raises which error, when a callback comes.

## Change without a break

- Add a new function or a new option whose absence means the old behaviour. The old name calls the new one, so that there
  is one implementation.
- The warning names the replacement and the version in which the old name goes:

| Language | Form |
|---|---|
| JavaScript | `util.deprecate(fn, 'use b()', 'PKG001')` in Node (once for each code), and `@deprecated` in the doc comment |
| Python | `warnings.warn("...", DeprecationWarning, stacklevel=2)`. Without `stacklevel=2` it points at your file, not at the caller's |
| Rust | `#[deprecated(since = "1.4.0", note = "use b()")]` |
| Go | a paragraph in the doc comment that begins with `Deprecated: ` |
| Java, C# | `@Deprecated(since = "1.4", forRemoval = true)`, `[Obsolete("Use B")]` |

- Test: old and new name give the same result, and the old one warns.
- Your own code, examples and documents no longer use the old name. In Python `pytest -W error::DeprecationWarning` shows
  each place that still does. In normal runs Python hides this warning outside of `__main__`.
- Remove it only in a major version, after at least one minor version that warned.
- A major version comes with a list for the caller: each break with the code before and after.

## Which number

- From 1.0: a break raises the first number, an addition or a deprecation the second, a fix the third.
- Below 1.0, npm and Cargo read `^0.2.3` as `>=0.2.3 <0.3.0` and `^0.0.3` as only `0.0.3`. A break raises the second number.
- A bad version is out? The number stays used. The owner releases the next one with the old behaviour back and marks the
  bad one: `npm deprecate`, yank on PyPI, `cargo yank`, `retract` in `go.mod`. None of these deletes it.

Sources (read in December 2026): https://semver.org, https://doc.rust-lang.org/cargo/reference/semver.html,
https://go.dev/blog/module-compatibility, https://www.semver-ts.org, https://pkg.go.dev/golang.org/x/exp/cmd/gorelease,
https://mkdocstrings.github.io/griffe/latest/guide/users/checking/, https://docs.oracle.com/javase/specs/jls/se21/html/jls-13.html,
https://learn.microsoft.com/en-us/dotnet/core/compatibility/library-change-rules
