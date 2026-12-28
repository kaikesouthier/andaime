# Ledger, balance, orders and invoices

Follow the ledger that exists. This is for a new one, or for checking one. The SQL is for PostgreSQL. For SQLite change the types: `id integer primary key`, times as text. MySQL has no `on conflict` and no `returning`: insert, catch the duplicate key error (1062), then read the entry.

## Tables

```sql
create table account (
  id bigint primary key,
  currency text not null,
  balance_minor bigint not null default 0,
  unique (id, currency)
);
create table entry (
  id bigint generated always as identity primary key,
  account_id bigint not null,
  currency text not null,
  amount_minor bigint not null check (amount_minor <> 0),
  kind text not null,              -- topup, usage, refund, reversal ...
  ref text not null unique,        -- why it can happen only once
  document_id text not null,       -- invoice, payment or usage record
  corrects bigint references entry (id),
  created_at timestamptz not null default now(),
  foreign key (account_id, currency) references account (id, currency)
);
```

Money in is positive, money out negative, everywhere. The program's database user gets no right to update or delete entries; in SQLite, which has no users, triggers refuse it. Deleting a customer never deletes entries, payments or invoices: no `on delete cascade` to them. A free item makes no entry: its price of 0 stands on the invoice line or the order.

## Booking

In one transaction:

```sql
insert into entry (account_id, currency, amount_minor, kind, ref, document_id)
values (:account, :currency, :amount, :kind, :ref, :document)
on conflict (ref) do nothing returning id;
-- No row: read the entry with this ref and stop here.
--   Same account, currency, kind and amount: a replay, answer as the first time.
--   Anything else: an error, or book the difference under its own ref.

update account set balance_minor = balance_minor + :amount
where id = :account and currency = :currency
  and (:amount > 0 or balance_minor + :amount >= :lowest_allowed);
-- 0 rows: roll back, "not enough credit".
```

A second booking waits at the update and then checks the new balance (PostgreSQL in its normal mode, read committed). In SQLite start with `begin immediate`. If there is no stored balance and you add up the entries, lock the account row first with `select ... for update`; otherwise two bookings read the same sum.

Not every charge may be refused. Usage that has already happened is owed: book it and let the balance go below zero, or do what the owner decided. Dropping it because the credit is too small is the fault.

## References

| Movement | Reference |
|---|---|
| Payment in | `pay:<provider>:<payment id>` |
| Order | `order:<order id>`; the order is stored first, with a key from the client |
| Usage of a period | `usage:<resource>:<start of period in UTC>` |
| More usage found later in that period | the same plus `:2`, `:3`, for the difference only |
| Refund | `refund:<id of your own refund row>`, stored before the provider is asked; one payment can have several |
| Dispute | `dispute:<id>:taken`, `dispute:<id>:returned` |
| Correction | `reversal:<entry id>`, so it happens once |

A reference never contains a time of now, a random value made at each try, or a field the customer may leave empty.

## Charging and delivering

Both cannot be in one transaction when the delivery is outside the database. So: store the order, book, deliver, mark as delivered. If the delivery finally fails, book the reversal. If its result is unknown, look before you reverse. A job finishes or reverses orders that got stuck.

See it: stop the process between booking and delivery, start it again. The order ends as delivered and paid, or as reversed.

## Refunds

Lock the original, then check: this refund, plus earlier refunds, plus amounts lost in disputes, is not more than the original. Two half refunds and a third at the same moment must end with one refused. Credit that was given as a present is its own kind of entry; whether it can be paid out is for the owner.

## Invoices

- A draft may change. An issued invoice is a frozen copy: names, addresses, lines, prices, tax, currency. It does not look things up in today's customer or plan. See it: rename the plan and the customer, open the old invoice, nothing changed.
- A mistake is corrected with a second document that names the first one. In the EU such a document counts as an invoice itself (directive 2006/112, article 219).
- Give the number when the invoice is issued, in the same transaction, from a counter row. An invoice that has a number keeps it: issue one twice and look. The counter: `update invoice_series set last = last + 1 where series = :s returning last`. A PostgreSQL sequence leaves gaps after a rollback, and `max(number) + 1` gives two invoices the same number. The EU asks for a sequential number that is unique (article 226). Whether gaps are allowed is for the accountant.
- If the invoice is in a foreign currency, the EU wants the tax amount in the country's own currency too (article 230).
- "Paid" follows from the payments: open, partly paid, paid, paid too much. It is not a field somebody sets by hand.

## Checks to run after your change

```sql
-- balance differs from the entries: must be empty
select a.id, a.balance_minor, coalesce(sum(e.amount_minor), 0) as booked
from account a left join entry e on e.account_id = a.id
group by a.id, a.balance_minor
having a.balance_minor <> coalesce(sum(e.amount_minor), 0);
```

Write the same kind of query for: resources that run without an order or a price, orders delivered without an entry, usage records without an entry, entries whose document does not exist, refunds above their original, invoices whose lines do not add up to the total. Put the counts in your result.

## Sources

- https://www.postgresql.org/docs/current/transaction-iso.html
- https://www.postgresql.org/docs/current/functions-sequence.html
- https://www.legislation.gov.uk/eudr/2006/112/article/226 (also 219 and 230)
