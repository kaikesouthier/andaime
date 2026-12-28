# Mail

"The server took it" (SMTP 250, API 202) is not "it arrived". Show it as "sent"; "delivered" or "came back" follows
later from a bounce or an event of the mail service.

## Records that let mail arrive

| Record | Form | Trap |
|---|---|---|
| SPF, TXT at the sending domain | `v=spf1 include:_spf.example.net ~all` | One record only: two give an error for both. At most 10 terms that ask DNS, those inside each `include` count too. A subdomain does not inherit it. |
| DKIM, TXT or CNAME at `<selector>._domainkey` | `v=DKIM1; k=rsa; p=…` | RSA with 2048 bits; below 1024 it is not valid. One TXT string holds 255 bytes: split a long key into several strings of one record. |
| DMARC, TXT at `_dmarc` | `v=DMARC1; p=none; rua=mailto:…` | It passes only if SPF or DKIM passes **for the domain in From**. |

- A mail service often sends with its own return address. Then SPF passes for its domain, not for yours. So sign with
  DKIM for your own domain (`d=` is your domain or its parent).
- DMARC in steps: `p=none` for a month at least while reading the reports, then `quarantine`, then `reject`. RFC 9989
  (May 2026) replaced RFC 7489: the `pct` tag is gone, `t=y` marks a test. Check older guides against it.
  It says that a domain whose people write to mailing lists should not go to `reject`.
- `-all` lets some servers refuse a forwarded mail before they look at DKIM (RFC 9989), so `~all` where you send. For
  domains that send nothing: `v=spf1 -all` and `p=reject`.
- Your own mail server: its address needs a reverse DNS name that points back to it, and TLS.
- Bulk senders need SPF, DKIM and DMARC together (2026: Gmail and Outlook.com from 5,000 a day, Yahoo names no number).
  Complaints at Gmail stay under 0.1 % and never reach 0.3 %.

Look: `dig +short TXT _dmarc.example.com`, or without `dig`
`curl 'https://dns.google/resolve?name=_dmarc.example.com&type=TXT'`. The proof is a mail in a real mailbox whose
`Authentication-Results` says `spf=pass`, `dkim=pass`, `dmarc=pass`. If you cannot send one, say so in the report.

## Sending

- Handing over to a mail service or relay is a call like any other: time limit, few tries, from a job when nobody waits.
  Further tries towards the recipient are its work. If your program talks to the recipients' servers itself: SMTP 4xx,
  try again after 30 minutes or more for up to 4 or 5 days; 5xx, stop. A login code is given up when it ends.
- A refused hand-over (535, 401, sender not allowed) is a fault of your settings, not of the recipient: alarm, and block
  no address.
- One mail per event: a key such as `invoice-42-paid` in the database, or the retry sends it twice. Keep the
  `Message-ID` the same in every try.
- HTML and plain text, absolute links, an address that somebody reads.
- **Programs open links before people do.** A GET must not use up a login link, confirm or unsubscribe. It shows a page
  with a button; the POST does it.
- Marketing and newsletters need one-click unsubscribing, password mails do not:
  `List-Unsubscribe: <https://example.com/u/TOKEN>` and `List-Unsubscribe-Post: List-Unsubscribe=One-Click`, both signed
  by DKIM. The address takes a POST without cookie, login or CSRF token and answers without a redirect. Do it within 2
  days, better at once.

## What comes back

| Sign | Meaning | Do |
|---|---|---|
| 5.1.1, 5.1.10 | no such address | block the address at once, show it to the user in the product |
| 4.x.x, 5.2.2 | full or for now | count; block after several over some days |
| 5.7.x, 4.7.x | they refuse **you**: records, reputation, content | do not block the address, alarm the operator |
| complaint | marked as spam | no more marketing to it |

- A bounce goes to the return address (envelope), not to From, often hours later. Give each mail its own,
  `bounce+<id>@…`, or use the service's events (open `references/webhooks.md`) to know which mail it was.
- Look at the block list before each sending, and let a person lift an entry.

## Reading mail

- From is only text, anyone can write it. Decide nothing by it alone. Trust `Authentication-Results` only with your own
  server's name in it; a sender can add such a line too. For replies put a random token into the reply address.
- Do not answer when `Auto-Submitted` is there with anything but `no`, when there is a `List-Id`, or when the return
  path is `<>`. Your own automatic answers carry `Auto-Submitted: auto-replied` and go out with `<>` as return path.
  Otherwise two programs write to each other all night.
- Python: `email.message_from_bytes(raw, policy=email.policy.default)`. Without the policy you get the old class: no
  `get_body()`, and subjects that are not decoded.
- The same mail can come twice, and `Message-ID` can be missing. Limit size and number of attachments.

## Test

- A stand-in that takes SMTP and shows what came: Mailpit (SMTP on 1025, web and API on 8025) or the Python package
  `aiosmtpd`; `smtpd` left Python with 3.12. Check envelope recipient, From, subject, both bodies, and open the link.
- Let it refuse too: 450 at first and then 250, 550 5.1.1, 550 5.7.1.
- Addresses in tests end in `example.com` or `.test`. Invented ones at real domains reach strangers or bounce.

Sources: rfc-editor.org/rfc/ rfc7208, rfc8301, rfc9989, rfc8058, rfc3463, rfc3834, rfc5321;
support.google.com/a/answer/81126 and /14229414; senders.yahooinc.com/best-practices
