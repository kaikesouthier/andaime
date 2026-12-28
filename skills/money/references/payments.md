# Payments from a provider: messages, refunds, disputes, cards

How to call other services in general is in `integrations`. This is what is special about money.

## When a message says "paid"

1. Check the signature over the raw body, with the provider's library, before anything parses it. Refuse a message of the test mode in the live system (Stripe: field `livemode`).
2. Store the message, answer 2xx, work on it afterwards. If it could not be stored, answer 5xx so that it comes again.
3. Compare with your own order: final state, amount, currency, your order id in the payment's metadata. A smaller amount or another currency is not "paid".
4. Book with `pay:<provider>:<payment id>` as the reference, see `ledger.md`. One payment can carry several ids: with Stripe Checkout the session (`cs_`), the PaymentIntent (`pi_`) and the charge (`ch_`) are the same money. Always book under the same one; in a new project take the PaymentIntent. A session for a subscription has none: book its invoices (`invoice.paid`).
5. A payment you cannot match is stored and reported. It is somebody's money, so it is never only a log line.

The page the customer returns to proves nothing: anybody can open it, and many never do. It may start the same check, or say "we are waiting for the payment".

Messages come twice, late and in the wrong order. Allow only steps forward: "pending" after "paid" changes nothing.

Stripe (2026):

| What | Value |
|---|---|
| Sends again after an error | up to 3 days live, 3 times within hours in a sandbox |
| Resent by hand | up to 30 days later |
| Same event twice | possible, same event id |
| Two events for one fact | possible, with different ids: compare the type and the id of the object inside |
| Order of events | not promised, and `created` does not tell it |
| Age of a signature | 5 minutes in the libraries; 0 switches the check off |
| Checkout is finished but not paid | with slow methods; wait for `checkout.session.async_payment_succeeded` |

## When you ask for money

- Make the key for the call once, store it with the order, then call. A repeat uses the same key and the same content.
- A timeout or a 500 means "not known". Look for the payment by your order id before you try with a new key. Stripe (API v1) may forget a key after 24 hours; the same key can then take the money a second time.
- A declined card is a finished attempt. The next attempt gets a new key and belongs to the same invoice. Limit the number of attempts.
- Before each attempt, check that the invoice is still open: it may have been paid another way.
- The bank may want the customer to confirm (3-D Secure). In Stripe that is `requires_action`, or the error `authentication_required` when the customer is not there. It is neither paid nor a bad card: send the customer a link to finish it, do not simply try again.

## Bank transfers and coins

The customer decides the amount and the moment. Handle: too little, too much, too late, twice, without a reference. All of it is booked as received; what happens then (credit, send back, wait for the rest) is for the owner.

BTCPay Server has two fields, and you need both. `Expired` with `PaidLate` or `PaidPartial` means money has come. `Settled` can have `PaidOver`. `Marked` means a person set the state by hand, which does not prove that coins came. `Processing` is seen but not safe yet: credit nothing for it.

## Refunds

- Store your refund row and book it first, then ask the provider with the row's id as the key. If the provider refuses, book the reversal; if the answer is missing, look before you do either.
- A refund that somebody makes on the provider's own site reaches you only as a message. Find your row by the provider's refund id or your id in its metadata; if there is none, make one and book it, once.
- "Accepted" is not "arrived". A refund can fail up to about 30 days later (Stripe: `refund.failed`). Then the customer has nothing: reverse the entry and tell a person.
- The provider usually keeps its fee (Stripe does). Who bears it is for the owner.
- With direct debit the customer's bank can take the money back while your refund is on its way, and the customer gets it twice. Check for a dispute first. How long to wait with such refunds is for the owner.

## Disputes

- The money is taken when the dispute opens, usually with a fee. Book both then, not when it is decided. An inquiry before a dispute takes nothing: with Stripe its status begins with `warning_`, so book on `charge.dispute.funds_withdrawn`, not on `charge.dispute.created`.
- It can come long after the payment. For cards usually within 120 days, sometimes later; other methods up to 180.
- The amount can be lower or higher than the payment, and one payment can have several disputes. Take amount and id from the dispute.
- No refund while one is open: the customer would get the money twice.
- Won: book the return. A lost one can still turn into a won one later.
- There is a deadline for the answer, usually 7 to 21 days. Send it to a person with the date. Whether the service stops is for the owner.

## Cards

The card industry's rules (PCI DSS 4.0.1) apply to whoever stores, processes or passes on card numbers.

| Data | Rule |
|---|---|
| Security code (3 or 4 digits), full track or chip data, PIN | never kept after authorisation, not even encrypted (3.3.1). The customer's permission changes nothing. |
| Full card number | use the provider's form or page, so it never reaches your server. To store it is a decision for the owner, with an expert. |
| Shown on a page | at most the first digits that name the bank (BIN) and the last four (3.4.1) |
| Fine to store | the provider's token, brand, last four, expiry |

It leaks through request logs, error reports, session recordings, support messages and screenshots of tests. See it: pay in test mode with a published test number, then search logs and database for that number and for field names such as `cvc` or `cvv`. No number and no code turns up. (Do not search for the code itself: three digits are found everywhere.)

## Cases to test

With a stand-in that signs like the provider, or the provider's test mode:

| Send | Expect |
|---|---|
| the same message twice, then two at once | one entry |
| two kinds of message for one payment | one entry |
| message and return page at the same moment | one entry |
| wrong signature, or changed body | refused, nothing stored as paid |
| right signature, smaller amount or other currency | not paid, reported |
| "pending" after "paid" | still paid |
| refund, then `failed` | entry reversed, a person told |
| dispute above the amount of the payment | booked as told, balance may go below zero |

A stand-in is chosen by configuration. No branch in the product looks at the shape of a secret or at a test flag to mark something as paid.

## Sources

- https://docs.stripe.com/webhooks, /error-low-level, /refunds, /disputes/how-disputes-work, /checkout/fulfillment, /payments/3d-secure/authentication-flow
- https://docs.btcpayserver.org/Development/ecommerce-integration-guide/ and /Users/invoices/
- https://www.pcisecuritystandards.org/faq/ (card verification codes for recurring transactions), and the PCI DSS 4.0.1 questionnaires there
