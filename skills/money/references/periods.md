# Usage, subscriptions and the end of the month

Keep four steps apart: measure, usage record, price, booking. The usage record stays, so a wrong price can be corrected later.

## Usage by time

- One row for each stretch: resource, plan, unit price, start, end. A change of size ends one row and starts the next at the same instant. See it: for each resource the end of a row equals the start of the next, and the rows together are as long as its life.
- Each row covers its start and not its end. Query with `>= start and < next_start`. `between` and `<= 23:59:59` count a moment twice or lose one.
- Count hours in UTC. In 2026 March has 743 hours in Amsterdam and October 745; New York has 743 in March and 721 in November. In Python, subtracting two times with the same `tzinfo` ignores this: convert both to UTC first.
- Bill from the rows, not from the list of what runs now. Otherwise what was made and deleted between two runs is free.
- The job starts at the last period that was billed and goes on to the last complete one. Each period is booked for itself, with its own reference. See it: leave out three periods, run the job twice. Three entries come, once.

### Small prices

4.99 a month at 730 hours is 0.6836 cents an hour. If the balance must go down each hour, do not round each hour. Book the rounded total so far minus what is booked already:

| Hour | Total so far | Rounded | Booked now |
|---|---|---|---|
| 1 | 0.68 | 1 | 1 |
| 2 | 1.37 | 1 | nothing |
| 3 | 2.05 | 2 | 1 |
| 744 | 508.57 | 509 | sum is 509 |

The table also shows a question for the owner: 744 hours cost 5.09, but the page says 4.99 a month. Is there an upper limit per month, or does the hour price depend on the month?

### Counters

A counter of bytes or requests starts again at 0 after a restart. If the new value is lower than the last one, count the new value, not the negative difference and not nothing. Store the reading together with the usage record, or the next run counts it twice.

Usage that arrives after the invoice was issued goes on the next invoice as its own line, with its real period. Providers have limits here. Stripe takes meter events up to 35 days old, but one that comes after the invoice is final may stand on no invoice at all, not even the next (2026). Bill such usage yourself.

## Subscriptions

- Store the day it began and work out each date from there: start + n months, on the last day if the month is too short. From 31 January: 28 February, 31 March. Adding one month to the last date stays on the 28th.
- Adding a month overflows in some tools: `setUTCMonth` in JavaScript and `date('2026-01-31', '+1 month')` in SQLite both give 3 March.
- A plan change in mid-period is two lines: credit for the unused time at the price that was paid, charge for the rest at the new price. Example with 30 days, changed after 10 days from 9.00 to 18.00: credit 6.00, charge 12.00, due 6.00. See it: change up and back at the same instant, the sum is 0.
- The credit reads the stored charge. With a discount on it, the credit is smaller too.
- Changing the plan price does not touch running subscriptions until the owner says so. A price has a start date and a new row, the old row stays.
- A trial or a discount of 100% has a stored price and a stored discount. It is not a missing price. If there is an invoice, it shows both and a total of 0.
- Cancelled is not ended. What is paid for stays usable until the end of the period, unless the task says otherwise.
- A failed renewal keeps one invoice with several attempts, not a new invoice each time.
- Two runs of the renewal job at once must give one invoice: unique on subscription and start of period.

## Which month

22:30 UTC on 31 March is 1 April in Amsterdam and still 31 March in São Paulo. So a report, an invoice date and a tax period need a named time zone. Store times in UTC, store the zone's name once in the settings, and work out both limits of the month in that zone. For tax it is the accountant's answer, normally not the zone of the reader's browser. Every page, report and job uses the same function for the limits.

An issued invoice shows its period as dates in that zone. If the end is not included, write the last day that is: "1 to 31 March", not "1 March to 1 April".

## Questions to put to the owner

With both results in figures:

- Is a started hour a whole hour? Two starts within one hour: one or two?
- Does the clock start at the order or when the thing works? Does it end when the customer deletes it or when it is really gone? If deleting fails on our side, who pays?
- Does something that is switched off cost anything?
- Is a free amount per account or per resource, and is it smaller in a first half month?
- Zero credit: stop at once, or after how long, and when is data deleted?
- Smaller plan: at once with credit, or from the next period?

## Dates to test

Pass the time in as a value, do not read the clock inside the calculation. Then try: start on 31 January; 29 February 2028; the days the clocks change; 23:30 UTC on 31 December; a period of zero length; a resource made and deleted within the same hour; the job run twice, and after a break. With Stripe use its test clocks for renewals.

## Sources

- https://docs.stripe.com/billing/subscriptions/billing-cycle
- https://docs.stripe.com/billing/subscriptions/usage-based/recording-usage-api
- https://docs.python.org/3/library/datetime.html (subtracting aware times)
