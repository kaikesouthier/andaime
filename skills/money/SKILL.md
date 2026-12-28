---
name: money
description: Prices, balances, invoices, payments, refunds, subscriptions, usage, taxes, currencies. Open it for any change that computes, books or shows money.
---
# Money

Good work here means: stored records explain every amount: who paid what, for what, at which price.

Take only what the task needs. A page that shows prices needs "Pages" and "Counting", no ledger. In a private list of own spending people may edit and delete. If a payment provider keeps the subscription and the balance, its records are the ledger: store its ids, do not build a second one.

## What comes back most

- **Given away unnoticed.** A price that is not found (unknown plan, empty column, other currency) stops the action with an error. It never becomes 0. What is really free has a stored price of 0. Check this on every way to get more: create, enlarge, add, renew, restore. See it: each of them with an unknown plan is refused, nothing is delivered, nothing booked.
- **Amount from the wrong place.** Store unit price, quantity, currency and total with each charge. A refund or an invoice reads that record, not today's price list. The client names a plan, not a price; only a top-up has an amount the customer chooses, within limits. See it: buy, change the list price, cancel. A full refund equals the booking.
- **Moved without a trace.** Each movement is one ledger entry with a unique reference and the id of its invoice, payment or usage record. If that is missing, stop and report. Entries are never changed or deleted: a second entry corrects the first. A charge that was calculated is booked, or the run fails.
- **Duplicate swallowed.** When the reference exists already, read the booked entry and compare. Report what is booked, not what was just calculated. Book a real difference under its own reference. See it: bill twice, with more usage the second time. The amount reported equals the ledger.
- **A key that two orders share.** Account plus host name is equal for two real orders: the second is delivered free. Use one key per intended order, made by the client or when the order is stored. Then look for other order types that build their key the same way.
- **One payment, two credits.** Use the provider's payment id as the reference, not the id of the message: several kinds of message can report one payment. Webhook, return page and poller call the same function.
- **Check and booking apart.** Two orders at once both see enough credit. Check and book in one conditional update or under a lock in the database, not in memory. See it: credit for one, send two at the same moment, one is refused.

## Pages

- An amount that did not load is "not available", never 0.00. In JavaScript `Intl.NumberFormat` prints `null` as 0.00. See it: stop the billing service and open the page.
- Take the currency from the same record as the amount. Change it in the test data and look for the old sign.
- An invoice is a demand, a payment is money that came. Each list holds only what its heading says.

## Counting

- Whole minor units with the currency code beside them, or the exact decimal type the project already has. No floats, and not two forms in one project. Not every currency has two decimals.
- A price per hour or per GB is finer than a cent. Keep it as a decimal and round once, on the invoice line. 4.99 a month is 0.68 cents an hour: rounded each hour, 744 hours cost 7.44. A balance that goes down each hour: see `references/periods.md`.
- Parts add up to the total. With tax inside the price: round the net amount, then tax = gross - net.
- A period runs from its start up to, not including, its end. Its limits come from one named time zone.
- Bill from records, for every period not billed yet, not from what runs now. What was made and destroyed between two runs is owed too.

## Refunds and cards

- A refund plus earlier refunds plus what disputes took never exceeds the payment, also when two come at once.
- Card numbers go into the provider's form, never through your server or logs. Security code and PIN are never stored, not even encrypted. In tests use only the test numbers the provider publishes.

## What you do not decide

Follow the task and what the project already does. If both are silent, choose what charges nobody more than the page promised and deletes nothing, keep it in one named setting, and report the question with both results in figures. Never guess a tax rate.

- Owner: refund of used time, started hours, what happens at zero credit, trials, late payers, disputes.
- Accountant: tax rates and who pays them, rounding per line or per invoice, invoice numbers, corrections, how long records are kept.

## Before you finish

On an empty test database run the steps your change touches: pay in, create, enlarge, bill, bill again with more usage, refund, destroy; then an unknown plan and too little credit. Put the ledger rows into your result: every charge has a price and a document, and the balance equals the sum. Use the provider's test mode or a stand-in, never a real payment.

## More

- `references/amounts.md`: when you store, round, split, convert or format amounts, or work out tax.
- `references/ledger.md`: when you add or change bookings, balances, orders or invoices.
- `references/payments.md`: when a provider, webhook, refund, dispute or card is involved.
- `references/periods.md`: when you bill by hour, month or subscription, or a plan changes in mid-period.
