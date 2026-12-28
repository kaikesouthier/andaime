# A package for PyPI

## pyproject.toml

```toml
[build-system]
requires = ["setuptools>=77.0.3"]
build-backend = "setuptools.build_meta"

[project]
name = "NAME"
version = "0.1.0"
description = "One line"
readme = "README.md"
requires-python = ">=3.11"
license = "MIT"
license-files = ["LICEN[CS]E*"]
dependencies = ["httpx>=0.27"]

[project.optional-dependencies]
pdf = ["pypdf>=5"]

[tool.setuptools.package-data]
"*" = ["py.typed", "*.json"]
```

- `license` is an SPDX expression as plain text. The old table `license = {text = "MIT"}` is deprecated, and setuptools
  gives it until February 2027. A classifier `License :: ...` beside the expression is an error in setuptools. Lowest
  versions for this form: setuptools 77.0.3, hatchling 1.27, poetry-core 2.2, flit-core 3.12.
- `requires-python`: the lowest version your tests ran on, without an upper limit. An installer on an older Python then
  takes your last version that fits, so raising it leaves nobody with a broken package.
- `dependencies`: a lower limit you tested. Other than in npm and Cargo only one version can be installed, so set an upper
  limit only where you know that the next version fails. An `==` here often makes your package impossible to install beside
  another one. To test the lower limits: `uv pip install --resolution lowest-direct ".[test]"`.
- The version stands in one place. If the code needs it: `importlib.metadata.version("NAME")`, with the name used for
  installing. That one and the import name may differ.
- Put the code into `src/NAME/`. With the package in the root, Python imports the folder beside it instead of what is
  installed, and a file missing in the package is not noticed.

## The surface

- `__all__` in `__init__.py` names what is public. Modules for the inside begin with `_`. Without `__all__` everything
  imported at the top, such as `os`, looks like a part of your package.
- Parameter names are public. `def read(path, /, *, encoding="utf-8")`: `path` may be renamed later, `encoding` can only be
  given by name.
- One base class for all your errors. An error that replaces a built-in one inherits from both, and old `except` lines go on
  working: `class BadInput(PkgError, ValueError)`.
- `raise BadInput(...) from error` keeps the cause.
- Types: an empty file `py.typed` beside `__init__.py`. Without it type checkers ignore your annotations.
- Logging: `log = logging.getLogger(__name__)`, and on the top logger of the package only a `NullHandler`. No `basicConfig`,
  no level, no other handler: these belong to the program.
- Never `asyncio.run()` inside a function of the library. It fails when the caller already runs a loop. Offer an `async`
  function, and a plain one beside it if it is needed.
- Optional package: import it inside the function that uses it. If it is missing, raise an error that says
  `pip install "NAME[pdf]"`.
- Data files: `importlib.resources.files("NAME").joinpath("data.json").read_text(encoding="utf-8")`, never a path from the
  current folder.

## Examples that run

`python -m doctest README.md` runs lines that begin with `>>>`. Three traps:

- The closing fence of a code block right after the expected output counts as output, and the example fails. Leave one
  empty line before the fence.
- A block without `>>>` is not run at all.
- With zero examples the result is still green. Look at the count: `python -m doctest -v README.md | tail -3`.

Output that changes (addresses, times, order of a set): print something fixed instead, such as `sorted(...)` or a length.

## Try the wheel

```sh
NAME=mypkg; T=$(mktemp -d)
python -m build --outdir "$T/dist"
python -m twine check --strict "$T"/dist/*
tar tzf "$T"/dist/*.tar.gz
python -m zipfile -l "$T"/dist/*.whl
python -m venv "$T/v" && "$T/v/bin/pip" install "$T"/dist/*.whl
cp README.md "$T" && cd "$T"
v/bin/python -c "import $NAME; print($NAME.__file__, $NAME.__all__)"
v/bin/python -m doctest -v README.md | tail -3
```

- `python -m build` makes the source archive first and the wheel from it, so a file missing in the archive shows up here.
  `--wheel` alone skips that.
- The printed path lies in `v/`, not in your source tree. Otherwise you tested the wrong code.
- In the wheel: `py.typed`, data files, the licence under `*.dist-info/licenses/`. Not in it: a top folder `tests` or
  `docs`. It would be installed for everybody under that name.
- `python -X importtime -c "import NAME"` in the same environment shows which import makes loading slow.
- No way to get `build`, but the backend is there? `pip wheel . --no-deps --no-build-isolation -w "$T/dist"`, and say in the
  report that the source archive is not tried.

PyPI never takes a file name twice, not even after deletion. A wrong upload needs a new version.

Sources (read in December 2026): https://packaging.python.org/en/latest/guides/writing-pyproject-toml/,
https://peps.python.org/pep-0639/, https://typing.python.org/en/latest/spec/distributing.html,
https://docs.python.org/3/howto/logging.html, https://docs.python.org/3/library/doctest.html
