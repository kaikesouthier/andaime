# Comparing groups or periods, and charts

Library names and defaults are those of 2026. Sources stand at the end.

## Is the comparison fair?

- **Periods:** same length, same number of weekends, both finished. This month up to the 12th stands against last month
  up to the 12th. New customers of last week cannot have the buying history of last year's.
- **Mix:** a total can fall while every group rises, because the groups changed in size. Show the total and the groups.
- **The worst improve by themselves.** Whoever was picked for a bad month is mostly better in the next, without any help.
  Compare with others just as bad who got no help.
- **Who is missing?** Customers who left, orders without a record, people who did not answer. Name them beside the result.
- **What happened is not a sample.** For "how many orders in May", with all orders at hand, give the number without an
  interval or test. You need one when you conclude something about the future, a cause or people you did not ask.

## Which method

| Question | Take | Trap |
|---|---|---|
| Averages of two separate groups | `scipy.stats.ttest_ind(a, b, equal_var=False)`, then `.confidence_interval()` | the default takes equal spread for granted; one NaN makes the result NaN (`nan_policy="omit"`, and count them) |
| The same units before and after | `ttest_rel`, or an interval of the difference per unit | treating them as two groups |
| A share, such as 12 of 340 | statsmodels `proportion_confint(12, 340, method="wilson")` | the default `normal` fails for small counts: 0 of 40 gives an interval of width 0 |
| 0 events in n cases | the upper limit at 95% is about 3 / n | writing "never happens" |
| Median, a rate, money with a few very large values | bootstrap over the units, below | an average carried by three customers: show the median too |
| Many comparisons at once | `scipy.stats.false_discovery_control(p_values)` | 20 tests without any effect give at least one "hit" in 64 of 100 cases |

Rows are not cases. Ten visits of one person, or all pupils of one class, hang together: bring them to one value per
person or class first, or draw whole persons in the bootstrap:

```python
from scipy.stats import bootstrap

u = visits.groupby("user_id").agg(orders=("ordered", "sum"), visits=("ordered", "size"))
o, v = u["orders"].to_numpy(), u["visits"].to_numpy()

def rate(o, v, axis=-1):
    return o.sum(axis=axis) / v.sum(axis=axis)

r = bootstrap((o, v), rate, paired=True, rng=0)
print(len(u), "users", rate(o, v), r.confidence_interval)
```

Beyond some thousand units this fills the memory (number of draws times number of units): add
`method="percentile", batch=100`. With a handful of units show every single value instead.

## What the sentence may say

- First the size of the difference in the unit of the thing, then its interval, then the number of cases. A p-value alone
  says nothing about size. With a million rows every trifle is "significant": say whether it matters.
- "No significant difference" is not "no difference". Give the interval: "between 2% less and 5% more".
- Two intervals may overlap although the difference is clear. Work out the interval of the difference itself.
- A p-value is not the probability that the idea is true or false.

## A/B test

1. Fix before the start: one main measure, the smallest difference that matters, the number of cases, the end date.
2. First compare how many cases each side got with the planned split: `scipy.stats.chisquare([n_a, n_b])` for half and
   half, otherwise with `f_exp`. A p-value below 0.001 means that the assignment or the logging is broken. Then look for
   that fault and do not read the result.
3. Count everyone who was assigned, not only those who used the new thing.
4. Do not look each day and stop at the first good value: that finds effects where there are none. Stopping early for
   harm (errors, lost payments) is always right.

## Which chart

| To show | Form |
|---|---|
| Amounts of categories | bars from zero, sorted by size; horizontal when names are long |
| Categories with an order (age, weekday, month) | bars in that order; text sorts April before January |
| Course over time | line, up to about four; more: small charts side by side with the same axes |
| Differences too small for bars from zero | points with intervals; the axis may then start elsewhere |
| Spread | histogram or box plot; with few cases every point |
| Two measures of the same cases | scatter plot; transparent points or a density when there are thousands |
| Two measures with different units over time | two charts one above the other with the same time axis, not a second y axis |
| Values from 1 to a million | points on a log axis, named as such; no bars, and zeros need a word because they disappear |

- **Missing months:** a line runs straight over a month that has no row. Fill the calendar first (`s.asfreq("MS")` when
  the index is the first of each month): for counts the gap is a zero if the source was running, for averages it stays
  a gap.
- **Maps and totals per region** mostly show where people live. Divide by the number of people or cases.
- **The unfinished last period** looks like a collapse. Leave it out or draw it apart and say so.
- Write names beside the lines where there is room, not into a legend. Do not let colour alone carry a meaning; for a
  chart on a page open `accessibility`.
- The title says what is measured, with unit and period. Source and number of cases stand below. If a headline makes a
  claim, the chart must show exactly that claim.

Check: save in the size in which it will be read, open the picture, and look for cut or overlapping text, an axis that
starts by chance, too many digits. Read one point from the picture and find it again in the table.

## Sources

docs.scipy.org (ttest_ind, bootstrap, false_discovery_control, chisquare), statsmodels.org (proportion_confint),
American Statistical Association, statement on p-values, doi.org/10.1080/00031305.2016.1154108,
analysisfunction.civilservice.gov.uk (data visualisation: charts), clauswilke.com/dataviz (proportional ink).
