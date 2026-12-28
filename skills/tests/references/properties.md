# Properties and fuzzing

A property says what holds for every input; the machine makes the inputs. It pays where the forms are too many to list:
parsers and writers, splitting and rounding money, dates and ranges, merging, sorting and paging, permissions over all
roles and actions, text from strangers. It does not pay for code that only passes values on, or for a page. Keep the
examples written by hand beside it: they show the reader what is meant.

## Which property

| Kind | Example |
|---|---|
| There and back | `parse(write(x)) == x` |
| Nothing lost, nothing made | the parts add up to the whole; a merged list has all entries of both |
| Same as the slow way | the fast search finds what a plain loop finds; the new version answers like the old one |
| Twice is like once | cleaning a cleaned text changes nothing |
| Changed input, known change | the same filter with one more condition never gives more rows |
| Only the promised refusal | any text gives a value or `ParseError`, never another exception, within 1 second |
| Rules after any steps | after any order of add, move and delete the stock is never below 0 |

A property that repeats the formula of the code finds nothing. A property that `return []` or "refuse everything" also
fulfils is too weak: count how many inputs were accepted, and put an exact example beside it.

## Without a library

Use the project's library if it has one. Adding one is a decision of the task, not of the test. A loop does it too:

```python
class SplitTest(unittest.TestCase):
    def test_nothing_lost(self):
        seed = int(os.environ.get("SEED", random.randrange(2**32)))
        rnd = random.Random(seed)
        for _ in range(2000):
            cents = rnd.choice([0, 1, 99, 100, rnd.randrange(10**9)])       # edges on purpose, then chance
            parts = rnd.choice([1, 2, 3, 7, rnd.randrange(1, 1000)])
            where = f"SEED={seed} cents={cents} parts={parts}"              # a failure names its input
            got = split(cents, parts)
            self.assertEqual(sum(got), cents, where)
            self.assertEqual(len(got), parts, where)
            self.assertLessEqual(max(got) - min(got), 1, where)

    def test_known(self):
        self.assertEqual(split(100, 3), [34, 33, 33])
```

It stops at the first failure; `subTest` in such a loop would print a thousand. Then break `split` (drop the rest of the
division) and see it go red within one run.

## With a library

- **Hypothesis (Python).** 100 inputs for each test by default, 200 ms allowed for each; a slow first call breaks that
  limit, so set `deadline=None` where the code touches a disk or a database. With the variable `CI` set it makes the
  same inputs in every run and stores no failures: running it again there finds nothing new. Fixtures of pytest are made
  once for the whole test, not for each input: make fresh state inside the test. Sequences of steps:
  `RuleBasedStateMachine`.
- **fast-check (JavaScript, TypeScript).** 100 runs by default. A failure prints `seed` and `path`;
  `fc.assert(prop, { seed, path })` plays it again.
- **proptest (Rust).** Failing inputs land in `proptest-regressions/`. Commit that folder.
- Build valid input directly (`map`, or a composed generator) instead of throwing most of it away with a filter.
- Look at what is generated. Print ten inputs once: are there empty ones, very long ones, letters outside ASCII, both
  sides of each limit in the code?

A found fault becomes an ordinary test with the exact input (`@example(...)` in Hypothesis, `examples: [[...]]` in
fast-check), then you mend it. The random run alone may not meet it again.

## Fuzzing bytes and text

For code that reads what strangers send: file formats, protocols, uploads, decoders. Always with a limit of time; most
fuzzers run for ever by default.

| Language | Run | A crash is kept in |
|---|---|---|
| Go | `go test -run='^$' -fuzz='^FuzzParse$' -fuzztime=60s ./pkg` (one target at a time) | `testdata/fuzz/FuzzParse/`; commit it, plain `go test` then runs it each time |
| Rust | `cargo +nightly fuzz run parse -- -max_total_time=60` | `fuzz/artifacts/parse/` |
| C, C++ | `clang -g -O1 -fsanitize=fuzzer,address f.c -o f && ./f -max_total_time=60 corpus/` | `crash-<hash>` here; run it again with `./f crash-<hash>` |
| Python | Atheris, `python fuzz.py -max_total_time=60` (Linux, macOS; Python 3.11 to 3.14) | `crash-<hash>` here |

- Start from real, valid samples. From nothing the fuzzer rarely gets past the first check of the format.
- The target keeps no state between calls and uses no clock, network or chance, or the crash cannot be repeated.
- In Go, Python or Rust there is seldom a memory fault to find. Let the target check something: only the promised error,
  there and back, the same result as another reader.
- The long run is a job of its own. The ordinary test set only plays the kept inputs again, in seconds.

An HTTP API with an OpenAPI file, against your own local copy only:
`schemathesis run ./openapi.yaml --url http://127.0.0.1:PORT --checks not_a_server_error,response_schema_conformance`.
It finds answers of 500 and answers that differ from the file. These two checks do not judge who may see what: write
those tests by hand.

## How much

In the ordinary set 100 to 2,000 inputs, below about 2 seconds for a property. A fault that needs one exact value out of
billions is not found by chance: read the limits in the code and write those inputs by hand.

Sources: hypothesis.readthedocs.io (reference/api, stateful), fast-check.dev/docs/api/interfaces/Parameters,
proptest-rs.github.io (failure-persistence), go.dev/doc/security/fuzz, rust-fuzz.github.io/book,
llvm.org/docs/LibFuzzer.html, github.com/google/atheris, schemathesis.readthedocs.io (quick-start, reference/cli).
