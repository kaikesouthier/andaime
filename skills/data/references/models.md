# Prediction models on tables

Names and defaults are those of scikit-learn 1.10 (2026). Sources stand at the end.

## Write down first

- Who does what with the prediction, and at which moment is it made? This moment is the cut: nothing known later may
  enter.
- What exactly is predicted, and in which time ("cancels within 60 days after the cut")?
- What does a false alarm cost, what does a missed case? This decides the measure and the threshold.

## Split

| The data | Split |
|---|---|
| Used for the future (almost always when there are dates) | train before a date, test after it; `TimeSeriesSplit` for choosing |
| Several rows per person, shop, machine | `GroupKFold` or `StratifiedGroupKFold` on that key |
| Both | by date, and report persons known and new separately |
| Independent rows, no time | by chance, `stratify=y` for a rare class |
| Only a few hundred rows | repeated cross-validation instead of one small test set; say so |

- Leave a gap: a training row whose outcome became known only after the test date gives the future away. With "within 60
  days" the last 60 days before the test date drop out of training (`gap=` counts rows, not days).
- `cv=5` in scikit-learn does not shuffle and knows nothing about persons or time. Pass the splitter yourself.
- Count the keys that stand on both sides of the split, and the doubled rows. Both must be what you intended.

## Features as of the cut

- Join only records that were known before the cut: `pd.merge_asof(cuts, history, on="time", by="customer_id",
  allow_exact_matches=False)`, both sorted by time. Take the time a record was entered, not the day it speaks of.
- Fields that are overwritten (status, balance, "last contact", number of complaints) hold today's value, not the one at
  the cut. Without a history leave them out.
- Averages of the target per category are made on the training part only. `TargetEncoder` does this inside a pipeline;
  for training rows use `fit_transform`, not `fit` and then `transform`.

Look for leaks: train with each of the strongest features alone; one that nearly solves the task is suspect. Shuffle the
target and train again: the result must fall to the level of the simple rule. If it does not, the evaluation is wrong.

## One pipeline

Everything that learns from data sits inside, so each fold learns it anew:

```python
prep = make_column_transformer(
    (make_pipeline(SimpleImputer(strategy="median", add_indicator=True), StandardScaler()), numeric),
    (OneHotEncoder(handle_unknown="ignore"), categorical))
models = {"simple rule": DummyClassifier(), "logistic": LogisticRegression(max_iter=1000)}
for name, model in models.items():
    s = cross_validate(make_pipeline(prep, model), train[numeric + categorical], train["cancelled"],
                       groups=train["customer_id"], cv=GroupKFold(5),
                       scoring=["average_precision", "neg_log_loss"])
    print(name, s["test_average_precision"].round(3), s["test_neg_log_loss"].round(3))
```

- `HistGradientBoosting…` needs neither filling nor scaling. It is a good second candidate after the linear model.
- `LogisticRegression` before 1.10 knows only `C`. From 1.10 on `C` is deprecated and `alpha` (`1/C`) takes its place.
- Stopping early, choosing features, settings and the threshold all use the training part. Each look at the test set
  that leads to a change makes it a training set.
- A gain smaller than the differences between folds, or between five seeds, is no gain. Take the simpler model.

## Which measure

| Case | Report | Trap |
|---|---|---|
| Rare class | precision and recall at the threshold in use, average precision | accuracy: "never" is right in 99 of 100 cases when 1 in 100 is positive. The average precision of guessing is the share of positives |
| Only the first k are worked on | hits among the first k, per week | a measure over all rows |
| The probability itself is used (prices, expected cost) | log loss or Brier score, and a table: predicted against real share in ten groups | a good ranking with wrong probabilities |
| An amount | mean absolute error in the unit of the target, beside "same as last time" | squared error aims at the mean, absolute error at the median; percentage errors explode near zero |

- Scorers with `neg_` give negative values; turn the sign before you report.
- Over- or undersampling and SMOTE push the probabilities too high and seldom rank better than moving the threshold.
  If you use them, then only inside the training folds; the test set keeps its natural mix.
- `predict` cuts at 0.5. Choose the threshold from the costs on the training part (`TunedThresholdClassifierCV`).
- Give an interval for the final number (draw test persons with replacement), and the numbers for the parts that matter:
  new customers, each region, each with its count.

## Hand over

- Save the whole pipeline, not only the model, with: versions of Python and scikit-learn, period and count of the
  training data, list of features with types, threshold, test result, commit.
- A saved model is only supported in the scikit-learn version that wrote it. Files of `pickle` and `joblib` run code when
  loaded: load only your own; `skops.io` lists unknown types first.
- See it: load it in a new process and predict three stored rows; the results are equal. Then a row with an unknown
  category, one with an empty field, one with a missing column: a prediction or a clear error, as intended.
- Say when it must be judged again, and which number, counted on real outcomes, tells that it has become worse.

The report: the question, the cut, the split with counts and dates, the simple rule beside the model, the test result
once, what was tried without gain, where the model fails.

## Sources

scikit-learn.org/stable (common pitfalls, cross-validation, TargetEncoder, model evaluation, classification threshold,
model persistence), pandas.pydata.org/docs (merge_asof), imbalanced-learn.org/stable (common pitfalls),
van den Goorbergh and others 2022, doi.org/10.1093/jamia/ocac093 (balancing classes harms probabilities).
