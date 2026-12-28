# Amounts: storing, rounding, currencies, tax

## Types

| Where | Use | What goes wrong |
|---|---|---|
| PostgreSQL | `bigint` for minor units, `numeric` for unit prices | The type `money` takes its number of decimals from the server setting `lc_monetary`. `round()` on `numeric` sends a half away from zero, on `double precision` mostly to the even neighbour. |
| SQLite | `integer` for minor units, unit prices as text or as whole millionths | There is no decimal type. A column `numeric(10,2)` stores 0.1 as a float, and `sum()` of 0.1, 0.2 and 0.125 is not 0.425. |
| JavaScript | `BigInt`, or whole numbers below 2^53; a decimal library for unit prices | `Math.trunc(19.99 * 100)` is 1998. `(1.005).toFixed(2)` is 1.00. The driver node-postgres returns `bigint` as a string, so `"1000" + 500` is `"1000500"`. |
| Python | `int`, and `Decimal` made from a string | `Decimal(1.1)` keeps the float error. `round()` and `quantize()` send a half to the even digit: 0.125 becomes 0.12. Pass `ROUND_HALF_UP` if that is the rule. |
| JSON | `amount_minor` as a whole number plus `currency`; unit prices as strings | A field called `amount` without a unit is read as euros by one side and as cents by the other. |

An old project that keeps exact decimals stays with them. If it keeps floats, compute in decimals inside your change, round when you store, and report the columns. Changing them all is a task of its own.

Look for faults with `grep -rnE 'parseFloat|toFixed|float\(|[*/] ?100\b'` in the folders that handle money. Each hit on an amount needs a reason. A float is fine for a chart or a rough estimate that nobody pays.

## Decimals of a currency

ISO 4217, list of 2026-09-17:

- 0: BIF CLP DJF GNF ISK JPY KMF KRW PYG RWF UGX UYI VND VUV XAF XOF XPF
- 3: BHD IQD JOD KWD LYD OMR TND
- 4: CLF UYW
- all other money: 2

Traps:

- One function converts between minor units and text, with this table. `/ 100` anywhere else is a fault as soon as a second currency comes.
- Do not take the number of decimals from `Intl.NumberFormat`. Node 24 with ICU 78 (tried in December 2026) says 0 for HUF, IDR, COP, PKR and IQD, among others, and prints 1000.50 HUF as 1001. For amounts that are owed, set `minimumFractionDigits` and `maximumFractionDigits` from your own table.
- A provider can count in its own way. Stripe wants ISK and UGX times 100, with 00 at the end, and its payouts in HUF and TWD must be divisible by 100. Read the currency page of the provider you use.
- Providers have a smallest payment: with Stripe 0.50 EUR, 50 JPY, 175 HUF (2026). Decide before the payment is made what happens to less than that.
- Sums are always `group by currency`. Two currencies are never added.

Exchange: store both amounts, the rate, its source and its time. Old entries keep their rate. A refund goes back in the currency that was taken.

## Rounding

- Name the rule for a half in the code and test it with a real half, positive and negative: 0.125 and -0.125.
- A full refund equals the charge to the cent. Take the booked amount with the opposite sign, do not calculate it again.
- Keep the exact quantity and unit price next to the rounded amount, so that somebody can calculate it again.

Splitting a total (a discount over lines, a payment over invoices): rounding each part gives 33 + 33 + 33 for 100. Give the missing units to the parts with the largest rest:

```python
def split(total, weights):              # whole minor units
    if total < 0:                       # same parts as the charge
        return [-p for p in split(-total, weights)]
    whole = sum(weights)
    parts = [total * w // whole for w in weights]
    by_rest = sorted(range(len(parts)),
                     key=lambda i: (-(total * weights[i] % whole), i))
    for i in by_rest[: total - sum(parts)]:
        parts[i] += 1
    return parts
# split(100, [1, 1, 1]) == [34, 33, 33]
# split(1000, [1, 2, 4]) == [143, 286, 571]
```

It fails when all weights are 0: decide that case before the call.

## Tax

The accountant gives rates and rules. The code has to get these right:

- Every price says whether tax is inside or not, as a stored field and on the page.
- Tax inside: `net = round(gross / (1 + rate))`, `tax = gross - net`. Example 10.00 at 21%: net 8.26, tax 1.74. Working out 21% of 8.26 gives 1.73, and the invoice says 9.99 for a payment of 10.00.
- Rounding per line and per invoice differ. Three lines of 0.99 at 21%: 0.63 per line, 0.62 on the total. Both are in use. Ask which one holds, then use one function for basket, invoice and report.
- With two rates on one invoice, split a discount over the lines first, then work out tax per rate.
- The rate used is stored on the invoice line. A new rate gets a start date and does not change old lines.
- No tax needs a stored reason (exempt, other country, not registered). An empty rate is an error, like an empty price.

## Test values

0, 1 minor unit, the largest allowed amount, a negative amount where none is allowed, a half, a currency without decimals, one with three, a split that does not divide evenly.

## Sources

- https://www.six-group.com/dam/download/financial-information/data-center/iso-currrency/lists/list-one.xml
- https://www.postgresql.org/docs/current/datatype-money.html and datatype-numeric.html
- https://docs.stripe.com/currencies and https://docs.stripe.com/tax/calculating
- https://github.com/brianc/node-pg-types
