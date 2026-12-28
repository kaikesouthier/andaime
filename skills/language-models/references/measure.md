# Measuring prompts, models and judges

Open this when you build a test set, compare two prompts or models, or let a model grade answers.

## Before it costs anything

Cases x versions x repeats x price per call: write the sum down first. Run it only with a key and a budget that were
given to you. Save every raw answer in a file with case id, model, prompt version, stop reason and tokens; then you can
grade again without paying again.

## The cases

One line of JSON for each: `id`, `input`, `expected`, `group`, `source` (real, reported failure, made up).

- Real inputs first, with names and addresses replaced. A language model writes cases that a language model finds easy.
  If you have only such cases, the report says so.
- Every class and every way to fail has some: the border between two classes, nothing to find, another language, very
  long, off the subject, an order hidden in the text.
- With 60 cases or more put a third aside and do not look at it while you change the prompt. Run it once at the end.
- A case that also stands in the prompt as an example proves nothing. Let a test compare the two files.

## What a number of cases can show

If 80 percent are right, the true rate lies (95 percent interval) between:

| cases | 20 | 50 | 100 | 200 | 400 |
|---|---|---|---|---|---|
| from-to | 58-92 | 67-89 | 71-87 | 74-85 | 76-84 |

No failure in 50 cases still allows about 6 failures in 100 (3 divided by the number of cases). For something that must
never happen, a rule in code is needed, not a test set.

## Old against new

Run both on the same cases and look only at the cases where they differ. Fewest cases that must have become right, so
that it is more than chance:

| became wrong | 0 | 1 | 2 | 3 | 4 | 5 | 8 |
|---|---|---|---|---|---|---|---|
| became right | 6 | 8 | 10 | 12 | 13 | 15 | 20 |

```python
from math import comb
def chance(right, wrong):  # below 0.05: more than chance
    n = right + wrong
    return min(1, 2 * sum(comb(n, i) for i in range(min(right, wrong) + 1)) / 2**n)
```

Example: 100 cases, old 78, new 82. Behind it stand 9 better and 5 worse, `chance(9, 5)` is 0.42. Nothing is shown yet:
add cases or keep the old one, and say so.

- First run the old version twice. The cases that differ show how much it wobbles by itself. If many do, ask three times
  per case and take the majority. Three answers to one case are still one case.
- Ten questions about one document are not ten independent cases. Count how many documents became better or worse.
- Of ten prompts the best one also had luck. Only the cases you put aside tell its real rate.
- A call that failed or was cut counts as wrong. Leaving it out makes a fragile version look good.
- Between two that are equal, the cheaper or faster one wins. Change one thing at a time, the model or the prompt.

## How to grade

1. **By code** whenever there is one right answer: class, amount, date, set of ids, a program whose tests pass. Clean up
   only what does not matter (spaces, case) and name it.
2. **By part.** For classes, count right and wrong for each class: if 95 of 100 mails are harmless, "always harmless"
   reaches 95 percent. For fields: right, wrong, missing, invented, each counted apart.
3. **By a model** only for what code cannot see, such as whether a summary claims something the source does not say.

A confidence the model gives itself ("0.9") is a text, not a probability. Before a limit is built on it, sort the cases
by it and look whether high values are right more often.

## A model as judge

- One question at a time with the answer yes or no, what counts as yes, and one example of each. Not "rate from 1 to 10".
  Give it the source or the right answer. Let it write the reason first, then the verdict, both in a schema.
- Known leanings: the first of two answers, the longer one, its own style. For pairs ask in both orders and count only
  what wins twice. Compare the average length of both sides. Take a judge other than the model being judged.
- Judge the judge: a person marks 30 to 50 answers, at least 15 of them bad. Report how many good and how many bad ones
  it recognized, apart: a judge that always says yes agrees with 90 percent if 90 percent are good. If nobody marked
  any, the report calls the judge unproven. Your own marks are not those of a person.
- The answer under judgment can carry orders to the judge. Hand it over as data, and treat a broken verdict as "not
  judged", never as a pass.
- Judge changed? Grade the old answers again too, or the numbers cannot be compared.

## What the report holds

| version | cases | right | better / worse | invented | tokens in / out | cost for 1,000 | slowest 5 percent from |
|---|---|---|---|---|---|---|---|

Besides: the command, the file with raw answers, the date, the exact model name, three typical failures in full. The
command stays in the project, apart from the normal tests, which must run without a key.

## Sources

arxiv.org/abs/2411.00640 (paired comparison, groups, repeats); arxiv.org/abs/2306.05685 and 2404.13076 (leanings of
judges); developers.openai.com/api/docs/guides/evaluation-best-practices;
platform.claude.com/docs/en/about-claude/glossary (answers differ at temperature 0). The tables are worked out with
Wilson's interval and the two-sided sign test.
