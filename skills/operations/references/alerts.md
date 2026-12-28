# Alert rules, their tests, and a watcher of your own

## Which alerts

Start with these. Add another one only with an answer to "what does the woken person do?".

| Alert | Rule in words | Wakes |
| --- | --- | --- |
| Users get errors | share of failed requests over a long and a short time (below) | yes |
| Nobody gets through | a request from outside, over the real address, fails 3 times in a row | yes |
| Requests vanished | far fewer than at the same hour a week ago | yes, if there is steady traffic |
| Job is overdue | no success for two runs and the length of one | if users feel it the same day |
| Work piles up | age of the oldest waiting item, not the number of items | if users wait for it |
| Disk will be full | the trend reaches 0 within 4 days | no, but today. Yes when hours are left |
| Certificate | less than a quarter of its lifetime left | no, but this week |
| The watcher is silent | an outside receiver misses a message that always comes | yes |

## Traps of Prometheus rules

- A missing series fires nothing. `x > 5` on a program that is gone gives an empty result, not an alert. Add
  `or absent(x{job="web"})`. `absent` notices only when all series are gone. For one of three copies use
  `count(up{job="web"} == 1) < 3`, and `absent` beside it, because `count` of nothing is empty as well.
- No traffic makes the error share 0/0. That is no number and never fires, so "requests vanished" is an alert of its own.
- A share is `sum(rate(failed[5m])) / sum(rate(all[5m]))`. The mean of the shares of each copy is wrong.
- A counter that appears with its first error at 1 shows no increase. Create it at 0 with each label value at the start.
- `for: 10m` starts again after each gap. For something that flickers take a longer range in the expression instead.
- A percentile cannot be averaged over copies. Add up the buckets first:
  `histogram_quantile(0.99, sum by (le) (rate(request_duration_seconds_bucket[5m])))`.
- Free disk space: `node_filesystem_avail_bytes`. The `free` one includes blocks only root can use.
- Python with several worker processes: set `PROMETHEUS_MULTIPROC_DIR` in the start script and empty that folder there,
  before the program starts. Gauges then need a mode, or there is one series for each process.
- Resolved messages are off by default for e-mail and Slack in Alertmanager (`send_resolved`), on for webhooks. An open
  alert is repeated every 4 hours by default.

## Error share against a goal

For a goal of 99.9 % good requests in 30 days, both times must be over the limit. The short one ends the alert soon after
the repair.

| Long and short | Limit for the error share | Do |
| --- | --- | --- |
| 1 h and 5 min | 14.4 × 0.001 | wake |
| 6 h and 30 min | 6 × 0.001 | wake |
| 3 days and 6 h | 1 × 0.001 | ticket |

With few requests one failure is over the limit: at 10 an hour it is 10 %. There, ask for a smallest number of failures as
well, or send a test request each minute and judge that.

## A rule and its test

```yaml
# alerts.yml
groups:
  - name: backup
    rules:
      - alert: BackupOverdue
        expr: >
          time() - backup_last_success_timestamp_seconds{job="nightly"} > 50 * 3600
          or absent(backup_last_success_timestamp_seconds{job="nightly"})
        for: 10m
        labels: {severity: page}
        annotations:
          summary: No good backup of the main database for two days
          runbook: docs/runbooks/backup-overdue.md
```

```yaml
# alerts_test.yml, run with: promtool test rules alerts_test.yml
rule_files: [alerts.yml]
tests:
  - interval: 1m            # longer than 5m would look like gaps, and absent() fires
    input_series:
      - series: 'backup_last_success_timestamp_seconds{job="nightly"}'
        values: '0+0x3100'  # last success at time 0, reported for 3100 minutes
    alert_rule_test:
      - {eval_time: 49h, alertname: BackupOverdue, exp_alerts: []}
      - eval_time: 51h
        alertname: BackupOverdue
        exp_alerts:
          - exp_labels: {job: nightly, severity: page}
            exp_annotations:
              summary: No good backup of the main database for two days
              runbook: docs/runbooks/backup-overdue.md
```

50 hours are two nights and two hours for the job itself: with 48 it rings while the second run is still at work.

Write three cases for each rule: just under the limit, over it, and no data at all. No `promtool` in the sandbox: say so
in the report, do not call the rule tested.

A job hands over its time through a file for the node exporter: write `backup.prom.tmp`, then `mv` it to `backup.prom`.
The exporter then never reads half a file.

## A watcher of your own

Small products often send their own messages. What comes back:

- **A message every round.** Send when the state changes, and a reminder after hours. Keep the state in the database:
  otherwise every restart sends everything again, or forgets that something was down.
- **One failed try is "down".** Take three in a row for down and two for up, and store the time of the first failure
  as the beginning.
- **The message is lost.** Mark it as sent only after the receiver said yes. Try again with growing waits.
- **One slow target holds up all.** Each try has a limit of a few seconds, and they run side by side.
- **The watcher stops and all stays green.** Store the time of each finished round. The page shows "unknown" when it is
  older than three rounds, and something outside asks for that time.
- **Its own network is gone and everything is "down".** When all targets fail in one round, report one fault of the
  watcher.

See it: a small local server that you switch from 200 to 500 to silent, and a receiver that writes down what it gets.
Expected: one message for down with the right beginning, one for up, none after a restart in between.

## Sources (read in December 2026)

- https://prometheus.io/docs/practices/alerting/, `practices/instrumentation/`, `practices/rules/`
- https://prometheus.io/docs/prometheus/latest/configuration/unit_testing_rules/, `querying/basics/` (staleness)
- https://prometheus.io/docs/alerting/latest/configuration/
- https://prometheus.github.io/client_python/multiprocess/
- https://sre.google/workbook/alerting-on-slos/
