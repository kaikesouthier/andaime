# Webhooks

## Receiving

In this order:

1. Read the **raw bytes** of the body. Parsing and writing JSON again changes them and the signature fails. Express:
   `express.raw({type: 'application/json'})` on this route, before `express.json()`. Flask: `request.get_data()`.
   Django: `request.body`. FastAPI: `await request.body()`. Next.js route: `Buffer.from(await req.arrayBuffer())`.
2. Check the signature with the maker's library, or yourself with a comparison in constant time. Refuse a timestamp more
   than 5 minutes away if the maker signs one. Wrong or missing: 400 or 401, one log line without the body. No secret in
   the settings: answer 503 and log it, so that the event is sent again. Never skip the check.
3. Store the event with a unique key on (service, event id). Already there: answer 200 and stop.
4. Answer 2xx only after it is stored. If storing fails, answer 500 so that it is sent again.
5. A worker does the work and marks the event as done afterwards, not at receipt. What fails stays visible and is tried
   again. If the whole work is a quick change in the same database, you need no worker: do it in the transaction that
   stores the event.

Rules that are often missed:

- **Order is not promised.** "Paid" can come before "created". Fetch the current state from the service, or drop an
  event that is older than what you have by the object's own version. Do not sort by a time in whole seconds.
- **An unknown event type gets 2xx** and a log line. An error makes the maker repeat it and in the end switch you off.
- **Events get lost.** Where a lost one costs money or data, a job asks the service at intervals for what changed since
  the last run. It uses the same code as the worker, so that nothing is booked twice.
- The route has no login and no CSRF check, and it must not redirect: a 301 for a missing slash counts as failed.
- Test and live have different secrets, and so has each address you register. During a change of secret accept both.
- No signature at all: take the event only as a hint and fetch the object from the service before you act.

| Maker (as of 2026) | Header and form | What is signed | Event id | Answer within | Repeats |
|---|---|---|---|---|---|
| Stripe | `Stripe-Signature: t=…,v1=<hex>`, several `v1` possible, ignore other parts | `t.body` | `id` in body | "quickly" | up to 3 days in live mode |
| GitHub | `X-Hub-Signature-256: sha256=<hex>` | body | `X-GitHub-Delivery` | 10 s | none by itself, fetch failed ones by its API |
| Slack | `X-Slack-Signature: v0=<hex>`, time in `X-Slack-Request-Timestamp` | `v0:time:body` | `event_id` in body | 3 s | 3, the last after 5 min |
| Shopify | `X-Shopify-Hmac-Sha256: <base64>` | body | `X-Shopify-Webhook-Id` | 5 s | 8 in 4 h, then the subscription can be deleted. Its newer "Events" send these headers without `X-` |
| Standard Webhooks (used by many) | `webhook-signature: v1,<base64>`, several split by spaces | `id.time.body` | `webhook-id` | 15 to 30 s | up to the sender |

All five use HMAC-SHA256. In Standard Webhooks the key is the part after `whsec_`, decoded from base64; Stripe uses its
`whsec_…` text as it is. Twilio signs the full public address plus sorted form fields: behind a proxy build that address
from your settings, and use its validator.

## Sending

- Write the event in the same transaction as the change it reports. A worker sends it. Otherwise a crash between the two
  loses it, or reports something that was rolled back.
- Use the Standard Webhooks form above unless the product has one. The id stays the same in every try, the time and the
  signature are new. Sign exactly the bytes that you send.
- Time limit 15 to 30 s. Success is 2xx only. 3xx is a failure and is not followed. 410 switches the address off. On 429
  and 503 wait `Retry-After`.
- Repeat over days, not minutes: for example after 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, then daily, each with some
  random time added. After the last try mark it as failed and tell the owner of the address.
- One dead receiver must not hold up the others: limit the open calls per address.
- The address comes from a user, so it can point into your own network. Open `security`.
- The owner sees each try with time, status and the start of the answer, can send it again, and can send a test event.
- Say in the documentation that repeats happen and order is not promised, and put a version or a time of change into
  the body.

## See that it works

- Test the check with an example the maker published, not only with a signature your own code made: the same mistake on
  both sides passes. GitHub's: secret `It's a Secret to Everybody`, body `Hello, World!`, digest
  `757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17`.
- Send to the running program, from outside: a good event; the same again; two at the same moment; one byte changed; an
  old timestamp; an unknown type; "paid" before "created". Then count the rows and the effects.
- Stop the worker, send three, start it: all three are done once.
- For sending: a local server that answers 500 twice and then 200. Three tries, one id, each signature valid.

Sources: docs.stripe.com/webhooks, docs.github.com/en/webhooks, docs.slack.dev/apis/events-api,
shopify.dev/docs/apps/build/webhooks, github.com/standard-webhooks/standard-webhooks,
www.twilio.com/docs/usage/webhooks/webhooks-security
